//! Authentication providers for the Anthropic `count_tokens` API
//!
//! Accurate mode needs credentials for `POST /v1/messages/count_tokens`. They
//! come from a chain of [`AuthProvider`]s, tried in order:
//!
//! 1. [`ApiKeyProvider`]: the `ANTHROPIC_API_KEY` environment variable, sent
//!    as `x-api-key`.
//! 2. [`ClaudeCodeProvider`]: the OAuth login of a local Claude Code install,
//!    sent as `Authorization: Bearer` with the `oauth-2025-04-20` beta.
//!
//! # Where Claude Code keeps its login
//!
//! Credentials are read from the places the Claude Code CLI writes to:
//!
//! 1. `CLAUDE_CODE_OAUTH_TOKEN`: a long-lived token from `claude setup-token`.
//! 2. macOS only: the login Keychain generic password with service
//!    `Claude Code-credentials`. When `CLAUDE_CONFIG_DIR` is set, the CLI adds
//!    `-` and the first 8 hex characters of the SHA-256 of the raw configured
//!    value.
//! 3. `${CLAUDE_CONFIG_DIR:-~/.claude}/.credentials.json`: the store on Linux
//!    and Windows, and the fallback on macOS.
//!
//! Stores 2 and 3 hold
//! `{"claudeAiOauth": {"accessToken", "refreshToken", "expiresAt", ...}}`,
//! where `expiresAt` is in epoch milliseconds.
//!
//! These credentials are only ever read. token-count never refreshes a token:
//! a refresh replaces the refresh token, and Claude Code, which still holds the
//! old one, would be logged out. When the stored access token has expired, the
//! user is told to run `claude`, which refreshes it.

use crate::error::TokenError;
use sha2::{Digest, Sha256};
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Beta flag that enables OAuth bearer tokens on the Messages API
pub const OAUTH_BETA: &str = "oauth-2025-04-20";

/// Environment variable holding an Anthropic Console API key
pub const API_KEY_ENV: &str = "ANTHROPIC_API_KEY";

/// Environment variable holding a long-lived Claude Code token (`claude setup-token`)
pub const CLAUDE_CODE_OAUTH_TOKEN_ENV: &str = "CLAUDE_CODE_OAUTH_TOKEN";

/// Environment variable Claude Code uses to move its config directory
pub const CLAUDE_CONFIG_DIR_ENV: &str = "CLAUDE_CONFIG_DIR";

/// Keychain service name Claude Code uses for the default config directory
const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";

/// Name of the credentials file inside the Claude Code config directory
const CREDENTIALS_FILENAME: &str = ".credentials.json";

/// Exit status of `security find-generic-password` when no entry matches
const SECURITY_ENTRY_NOT_FOUND: i32 = 44;

/// Longest time to wait for the Keychain (it can block on a GUI prompt)
const KEYCHAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// A token that expires within this margin counts as already expired
const EXPIRY_MARGIN_MS: u64 = 60_000;

/// A credential for the Anthropic API
#[derive(Clone, PartialEq, Eq)]
pub enum ClaudeCredential {
    /// Anthropic Console API key, sent as `x-api-key`
    ApiKey(String),

    /// Claude Code OAuth access token, sent as `Authorization: Bearer`
    OAuthToken(String),
}

impl ClaudeCredential {
    /// Add this credential's authentication headers to a request
    pub(crate) fn apply(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self {
            Self::ApiKey(key) => request.header("x-api-key", key),
            Self::OAuthToken(token) => {
                request.bearer_auth(token).header("anthropic-beta", OAUTH_BETA)
            }
        }
    }

    /// Whether this is a Claude Code OAuth token
    pub fn is_oauth(&self) -> bool {
        matches!(self, Self::OAuthToken(_))
    }
}

/// Never prints the secret itself, so a credential cannot leak through `{:?}`.
impl fmt::Debug for ClaudeCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApiKey(_) => f.write_str("ApiKey(<redacted>)"),
            Self::OAuthToken(_) => f.write_str("OAuthToken(<redacted>)"),
        }
    }
}

/// Where a credential was found
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    /// The `ANTHROPIC_API_KEY` environment variable
    ApiKeyEnv,

    /// The `CLAUDE_CODE_OAUTH_TOKEN` environment variable
    ClaudeCodeTokenEnv,

    /// A macOS Keychain entry written by Claude Code
    MacosKeychain {
        /// Keychain service name
        service: String,
    },

    /// A `.credentials.json` file written by Claude Code
    CredentialsFile {
        /// Path of the file
        path: PathBuf,
    },
}

impl fmt::Display for CredentialSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApiKeyEnv => write!(f, "{} environment variable", API_KEY_ENV),
            Self::ClaudeCodeTokenEnv => {
                write!(f, "{} environment variable", CLAUDE_CODE_OAUTH_TOKEN_ENV)
            }
            Self::MacosKeychain { service } => write!(f, "macOS Keychain entry '{}'", service),
            Self::CredentialsFile { path } => write!(f, "{}", path.display()),
        }
    }
}

/// A credential and the place it was found
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCredential {
    /// The credential to authenticate with
    pub credential: ClaudeCredential,

    /// Where it was found
    pub source: CredentialSource,
}

/// A source of Anthropic API credentials
pub trait AuthProvider {
    /// Short provider name for messages
    fn name(&self) -> &'static str;

    /// Look up a credential
    ///
    /// # Returns
    /// * `Ok(Some(_))` - A usable credential was found
    /// * `Ok(None)` - This provider has no credential configured
    /// * `Err(_)` - A credential exists but cannot be used (expired, malformed, unreadable)
    fn load(&self) -> Result<Option<ResolvedCredential>, TokenError>;
}

/// Try `providers` in order and return the first usable credential
///
/// A provider that fails does not stop the search. If no provider yields a
/// credential, the first failure is returned, so the user learns why a
/// credential that exists was not used. `Ok(None)` means no provider has
/// anything configured.
pub fn resolve_credential(
    providers: &[&dyn AuthProvider],
) -> Result<Option<ResolvedCredential>, TokenError> {
    let mut first_error = None;

    for provider in providers {
        match provider.load() {
            Ok(Some(resolved)) => return Ok(Some(resolved)),
            Ok(None) => {}
            Err(e) => {
                first_error.get_or_insert(e);
            }
        }
    }

    match first_error {
        Some(e) => Err(e),
        None => Ok(None),
    }
}

/// Default provider chain: `ANTHROPIC_API_KEY`, then the Claude Code login
pub fn resolve_default_credential() -> Result<Option<ResolvedCredential>, TokenError> {
    resolve_credential(&[&ApiKeyProvider::from_env(), &ClaudeCodeProvider::from_env()])
}

/// Read an environment variable, treating empty values as unset
fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// Credentials from the `ANTHROPIC_API_KEY` environment variable
#[derive(Debug, Clone, Default)]
pub struct ApiKeyProvider {
    api_key: Option<String>,
}

impl ApiKeyProvider {
    /// Read `ANTHROPIC_API_KEY` from the environment
    pub fn from_env() -> Self {
        Self { api_key: non_empty_env(API_KEY_ENV) }
    }
}

impl AuthProvider for ApiKeyProvider {
    fn name(&self) -> &'static str {
        "Anthropic API key"
    }

    fn load(&self) -> Result<Option<ResolvedCredential>, TokenError> {
        Ok(self.api_key.as_ref().map(|key| ResolvedCredential {
            credential: ClaudeCredential::ApiKey(key.clone()),
            source: CredentialSource::ApiKeyEnv,
        }))
    }
}

/// Outcome of reading one Keychain service
#[derive(Debug, Clone, PartialEq, Eq)]
enum KeychainLookup {
    /// The entry's secret
    Found(String),

    /// No entry with that service
    NotFound,

    /// The lookup itself failed (access denied, timeout, missing `security`)
    Failed(String),
}

/// Reads a Keychain secret by service name (replaceable in tests)
type KeychainReader = fn(&str) -> KeychainLookup;

/// Credentials from a local Claude Code login
///
/// See the [module documentation](self) for where they are looked up.
pub struct ClaudeCodeProvider {
    /// Value of `CLAUDE_CODE_OAUTH_TOKEN`
    oauth_token_env: Option<String>,

    /// Raw value of `CLAUDE_CONFIG_DIR`, not normalized: the Keychain service
    /// name hashes the exact string
    configured_dir: Option<String>,

    /// The user's home directory
    home_dir: Option<PathBuf>,

    /// Keychain reader, `None` where there is no macOS Keychain
    keychain: Option<KeychainReader>,

    /// Current time in epoch milliseconds
    now_ms: fn() -> u64,
}

impl ClaudeCodeProvider {
    /// Configure from the environment of the current process
    pub fn from_env() -> Self {
        Self {
            oauth_token_env: non_empty_env(CLAUDE_CODE_OAUTH_TOKEN_ENV),
            configured_dir: non_empty_env(CLAUDE_CONFIG_DIR_ENV),
            home_dir: home_dir(),
            keychain: if cfg!(target_os = "macos") {
                Some(read_macos_keychain as KeychainReader)
            } else {
                None
            },
            now_ms: system_now_ms,
        }
    }

    /// Claude Code config directory: `CLAUDE_CONFIG_DIR`, else `~/.claude`
    fn config_dir(&self) -> Option<PathBuf> {
        match &self.configured_dir {
            Some(dir) => Some(PathBuf::from(dir)),
            None => self.home_dir.as_ref().map(|home| home.join(".claude")),
        }
    }

    /// Keychain service name Claude Code uses for the current config directory
    pub fn keychain_service(&self) -> String {
        keychain_service_for(self.configured_dir.as_deref())
    }

    /// Read the macOS Keychain entry
    fn read_keychain_store(&self) -> Result<Option<(StoredOAuth, CredentialSource)>, String> {
        let Some(read) = self.keychain else {
            return Ok(None);
        };
        let service = self.keychain_service();
        let source = CredentialSource::MacosKeychain { service: service.clone() };

        match read(&service) {
            KeychainLookup::NotFound => Ok(None),
            KeychainLookup::Failed(reason) => {
                Err(format!("could not read the {}: {}", source, reason))
            }
            KeychainLookup::Found(secret) => parse_stored_oauth(&secret)
                .map(|oauth| Some((oauth, source.clone())))
                .map_err(|reason| format!("the {} is malformed: {}", source, reason)),
        }
    }

    /// Read `<config dir>/.credentials.json`
    fn read_file_store(&self) -> Result<Option<(StoredOAuth, CredentialSource)>, String> {
        let Some(dir) = self.config_dir() else {
            return Ok(None);
        };
        let path = dir.join(CREDENTIALS_FILENAME);
        match read_credentials_file(&path)? {
            None => Ok(None),
            Some(oauth) => Ok(Some((oauth, CredentialSource::CredentialsFile { path }))),
        }
    }

    /// Whether a stored token has expired, or will within the safety margin
    fn is_expired(&self, oauth: &StoredOAuth) -> bool {
        oauth.expires_at.is_some_and(|expires_at| {
            (self.now_ms)().saturating_add(EXPIRY_MARGIN_MS) >= expires_at
        })
    }
}

impl AuthProvider for ClaudeCodeProvider {
    fn name(&self) -> &'static str {
        "Claude Code"
    }

    fn load(&self) -> Result<Option<ResolvedCredential>, TokenError> {
        if let Some(token) = &self.oauth_token_env {
            return Ok(Some(ResolvedCredential {
                credential: ClaudeCredential::OAuthToken(token.clone()),
                source: CredentialSource::ClaudeCodeTokenEnv,
            }));
        }

        // Keychain first, as Claude Code itself prefers it on macOS. A store
        // that fails or holds an expired token does not hide the other one:
        // Claude Code may have left a stale copy behind in either place.
        let mut problems = Vec::new();
        for lookup in [self.read_keychain_store(), self.read_file_store()] {
            match lookup {
                Ok(None) => {}
                Ok(Some((oauth, source))) if self.is_expired(&oauth) => {
                    problems.push(format!("the access token in the {} has expired", source));
                }
                Ok(Some((oauth, source))) => {
                    return Ok(Some(ResolvedCredential {
                        credential: ClaudeCredential::OAuthToken(oauth.access_token),
                        source,
                    }));
                }
                Err(problem) => problems.push(problem),
            }
        }

        if problems.is_empty() {
            Ok(None)
        } else {
            Err(TokenError::ClaudeCodeCredentials(problems.join("; ")))
        }
    }
}

/// The fields token-count uses from Claude Code's `claudeAiOauth` object
#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredOAuth {
    access_token: String,

    /// Expiry in epoch milliseconds, if recorded
    expires_at: Option<u64>,
}

/// Parse the JSON Claude Code stores in the Keychain and in `.credentials.json`
fn parse_stored_oauth(raw: &str) -> Result<StoredOAuth, String> {
    let value: serde_json::Value =
        serde_json::from_str(raw.trim()).map_err(|e| format!("invalid JSON ({})", e))?;

    let oauth = value
        .get("claudeAiOauth")
        .filter(|oauth| oauth.is_object())
        .ok_or_else(|| "missing `claudeAiOauth` object".to_string())?;

    let access_token = oauth
        .get("accessToken")
        .and_then(|token| token.as_str())
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "missing `claudeAiOauth.accessToken`".to_string())?;

    let expires_at = oauth.get("expiresAt").and_then(|expiry| {
        expiry.as_u64().or_else(|| expiry.as_f64().filter(|ms| ms.is_finite()).map(|ms| ms as u64))
    });

    Ok(StoredOAuth { access_token: access_token.to_string(), expires_at })
}

/// Read a `.credentials.json` file; a missing file is `Ok(None)`
fn read_credentials_file(path: &Path) -> Result<Option<StoredOAuth>, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("could not read {}: {}", path.display(), e)),
    };

    parse_stored_oauth(&raw)
        .map(Some)
        .map_err(|reason| format!("{} is malformed: {}", path.display(), reason))
}

/// Keychain service name for a `CLAUDE_CONFIG_DIR` value (`None` when unset)
fn keychain_service_for(configured_dir: Option<&str>) -> String {
    match configured_dir {
        None => KEYCHAIN_SERVICE.to_string(),
        Some(dir) => {
            let digest = Sha256::digest(dir.as_bytes());
            let suffix: String =
                digest.iter().take(4).map(|byte| format!("{:02x}", byte)).collect();
            format!("{}-{}", KEYCHAIN_SERVICE, suffix)
        }
    }
}

/// The user's home directory from `HOME`, or `USERPROFILE` on Windows
fn home_dir() -> Option<PathBuf> {
    non_empty_env("HOME").or_else(|| non_empty_env("USERPROFILE")).map(PathBuf::from)
}

/// Current time in epoch milliseconds
fn system_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Read a generic password from the macOS login Keychain with `security`
///
/// Gives up after [`KEYCHAIN_TIMEOUT`], because `security` can wait on a
/// Keychain access dialog nobody answers.
fn read_macos_keychain(service: &str) -> KeychainLookup {
    let mut child = match Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-w"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => return KeychainLookup::Failed(format!("could not run `security`: {}", e)),
    };

    // The secret is a few KB at most, well under the pipe buffer, so waiting
    // for exit before reading stdout cannot deadlock.
    let deadline = Instant::now() + KEYCHAIN_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return KeychainLookup::Failed("timed out waiting for the Keychain".to_string());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return KeychainLookup::Failed(format!("`security` failed: {}", e)),
        }
    };

    if status.code() == Some(SECURITY_ENTRY_NOT_FOUND) {
        return KeychainLookup::NotFound;
    }
    if !status.success() {
        return KeychainLookup::Failed(format!("`security` exited with {}", status));
    }

    let mut secret = String::new();
    match child.stdout.take() {
        Some(mut stdout) => match stdout.read_to_string(&mut secret) {
            Ok(_) => KeychainLookup::Found(secret),
            Err(e) => KeychainLookup::Failed(format!("could not read `security` output: {}", e)),
        },
        None => KeychainLookup::Failed("`security` produced no output".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// Fixed clock for expiry tests
    const NOW_MS: u64 = 1_700_000_000_000;

    fn fixed_now() -> u64 {
        NOW_MS
    }

    fn credentials_json(token: &str, expires_at: u64) -> String {
        format!(
            r#"{{"claudeAiOauth":{{"accessToken":"{}","refreshToken":"sk-ant-ort01-x","expiresAt":{},"scopes":["user:inference"],"subscriptionType":"max"}}}}"#,
            token, expires_at
        )
    }

    /// Provider rooted at `config_dir`, with no Keychain and no env token
    fn file_provider(config_dir: &Path) -> ClaudeCodeProvider {
        ClaudeCodeProvider {
            oauth_token_env: None,
            configured_dir: Some(config_dir.to_string_lossy().into_owned()),
            home_dir: None,
            keychain: None,
            now_ms: fixed_now,
        }
    }

    fn write_credentials(dir: &Path, contents: &str) {
        fs::write(dir.join(CREDENTIALS_FILENAME), contents).unwrap();
    }

    fn token_of(resolved: Option<ResolvedCredential>) -> ClaudeCredential {
        resolved.expect("expected a credential").credential
    }

    #[test]
    fn default_keychain_service_has_no_suffix() {
        assert_eq!(keychain_service_for(None), "Claude Code-credentials");
    }

    #[test]
    fn configured_dir_keychain_service_hashes_raw_value() {
        let digest = Sha256::digest(b"/tmp/claude");
        let expected = format!(
            "Claude Code-credentials-{:02x}{:02x}{:02x}{:02x}",
            digest[0], digest[1], digest[2], digest[3]
        );
        assert_eq!(keychain_service_for(Some("/tmp/claude")), expected);
        assert_eq!(expected.len(), "Claude Code-credentials-".len() + 8);

        // No normalization: a trailing slash yields a different service
        assert_ne!(keychain_service_for(Some("/tmp/claude/")), expected);
    }

    #[test]
    fn keychain_service_matches_known_vector() {
        // sha256("abc") starts with ba7816bf
        assert_eq!(keychain_service_for(Some("abc")), "Claude Code-credentials-ba7816bf");
    }

    #[test]
    fn parses_stored_oauth() {
        let oauth = parse_stored_oauth(&credentials_json("sk-ant-oat01-abc", 42)).unwrap();
        assert_eq!(oauth.access_token, "sk-ant-oat01-abc");
        assert_eq!(oauth.expires_at, Some(42));
    }

    #[test]
    fn parses_stored_oauth_without_expiry() {
        let oauth = parse_stored_oauth(r#"{"claudeAiOauth":{"accessToken":"t"}}"#).unwrap();
        assert_eq!(oauth.expires_at, None);
    }

    #[test]
    fn rejects_malformed_stored_oauth() {
        assert!(parse_stored_oauth("not json").is_err());
        assert!(parse_stored_oauth(r#"{"mcpOAuth":{}}"#).is_err());
        assert!(parse_stored_oauth(r#"{"claudeAiOauth":{"accessToken":""}}"#).is_err());
        assert!(parse_stored_oauth(r#"{"claudeAiOauth":"x"}"#).is_err());
    }

    #[test]
    fn env_token_wins() {
        let dir = TempDir::new().unwrap();
        write_credentials(dir.path(), &credentials_json("from-file", NOW_MS * 2));
        let provider = ClaudeCodeProvider {
            oauth_token_env: Some("from-env".to_string()),
            ..file_provider(dir.path())
        };

        let resolved = provider.load().unwrap().unwrap();
        assert_eq!(resolved.credential, ClaudeCredential::OAuthToken("from-env".to_string()));
        assert_eq!(resolved.source, CredentialSource::ClaudeCodeTokenEnv);
    }

    #[test]
    fn reads_credentials_file_from_config_dir() {
        let dir = TempDir::new().unwrap();
        write_credentials(dir.path(), &credentials_json("sk-ant-oat01-file", NOW_MS * 2));

        let resolved = file_provider(dir.path()).load().unwrap().unwrap();
        assert_eq!(
            resolved.credential,
            ClaudeCredential::OAuthToken("sk-ant-oat01-file".to_string())
        );
        assert_eq!(
            resolved.source,
            CredentialSource::CredentialsFile { path: dir.path().join(CREDENTIALS_FILENAME) }
        );
    }

    #[test]
    fn defaults_to_dot_claude_in_home() {
        let home = TempDir::new().unwrap();
        fs::create_dir(home.path().join(".claude")).unwrap();
        write_credentials(&home.path().join(".claude"), &credentials_json("home", NOW_MS * 2));
        let provider = ClaudeCodeProvider {
            configured_dir: None,
            home_dir: Some(home.path().to_path_buf()),
            ..file_provider(home.path())
        };

        assert_eq!(
            token_of(provider.load().unwrap()),
            ClaudeCredential::OAuthToken("home".to_string())
        );
    }

    #[test]
    fn nothing_configured_is_none() {
        let dir = TempDir::new().unwrap();
        assert_eq!(file_provider(dir.path()).load().unwrap(), None);
    }

    #[test]
    fn expired_token_is_an_error() {
        let dir = TempDir::new().unwrap();
        write_credentials(dir.path(), &credentials_json("old", NOW_MS - 1));

        let err = file_provider(dir.path()).load().unwrap_err();
        assert!(matches!(err, TokenError::ClaudeCodeCredentials(_)));
        assert!(err.to_string().contains("expired"));
    }

    #[test]
    fn token_inside_expiry_margin_counts_as_expired() {
        let dir = TempDir::new().unwrap();
        write_credentials(dir.path(), &credentials_json("soon", NOW_MS + 1_000));
        assert!(file_provider(dir.path()).load().is_err());
    }

    #[test]
    fn malformed_file_is_an_error() {
        let dir = TempDir::new().unwrap();
        write_credentials(dir.path(), "{");

        let err = file_provider(dir.path()).load().unwrap_err();
        assert!(err.to_string().contains("malformed"));
    }

    fn keychain_valid(_: &str) -> KeychainLookup {
        KeychainLookup::Found(credentials_json("from-keychain", NOW_MS * 2))
    }

    fn keychain_expired(_: &str) -> KeychainLookup {
        KeychainLookup::Found(credentials_json("stale-keychain", NOW_MS - 1))
    }

    fn keychain_missing(_: &str) -> KeychainLookup {
        KeychainLookup::NotFound
    }

    fn keychain_denied(_: &str) -> KeychainLookup {
        KeychainLookup::Failed("denied".to_string())
    }

    /// Fails unless asked for the default service name
    fn keychain_default_service_only(service: &str) -> KeychainLookup {
        if service == KEYCHAIN_SERVICE {
            keychain_valid(service)
        } else {
            KeychainLookup::NotFound
        }
    }

    #[test]
    fn keychain_preferred_over_file() {
        let dir = TempDir::new().unwrap();
        write_credentials(dir.path(), &credentials_json("from-file", NOW_MS * 2));
        let provider =
            ClaudeCodeProvider { keychain: Some(keychain_valid), ..file_provider(dir.path()) };

        let resolved = provider.load().unwrap().unwrap();
        assert_eq!(resolved.credential, ClaudeCredential::OAuthToken("from-keychain".to_string()));
        assert!(matches!(resolved.source, CredentialSource::MacosKeychain { .. }));
    }

    #[test]
    fn file_used_when_keychain_entry_missing_expired_or_denied() {
        let dir = TempDir::new().unwrap();
        write_credentials(dir.path(), &credentials_json("from-file", NOW_MS * 2));

        for reader in [keychain_missing as KeychainReader, keychain_expired, keychain_denied] {
            let provider =
                ClaudeCodeProvider { keychain: Some(reader), ..file_provider(dir.path()) };
            assert_eq!(
                token_of(provider.load().unwrap()),
                ClaudeCredential::OAuthToken("from-file".to_string())
            );
        }
    }

    #[test]
    fn keychain_lookup_uses_configured_dir_service() {
        let home = TempDir::new().unwrap();
        let default_dir = ClaudeCodeProvider {
            configured_dir: None,
            home_dir: Some(home.path().to_path_buf()),
            keychain: Some(keychain_default_service_only),
            ..file_provider(home.path())
        };
        assert!(default_dir.load().unwrap().is_some());

        // With CLAUDE_CONFIG_DIR set, the default entry belongs to another profile
        let custom_dir = ClaudeCodeProvider {
            keychain: Some(keychain_default_service_only),
            ..file_provider(home.path())
        };
        assert_eq!(custom_dir.load().unwrap(), None);
    }

    #[test]
    fn keychain_failure_without_file_is_an_error() {
        let dir = TempDir::new().unwrap();
        let provider =
            ClaudeCodeProvider { keychain: Some(keychain_denied), ..file_provider(dir.path()) };

        let err = provider.load().unwrap_err();
        assert!(err.to_string().contains("denied"));
    }

    struct Fixed(Result<Option<ResolvedCredential>, &'static str>);

    impl AuthProvider for Fixed {
        fn name(&self) -> &'static str {
            "fixed"
        }

        fn load(&self) -> Result<Option<ResolvedCredential>, TokenError> {
            self.0.clone().map_err(|e| TokenError::ClaudeCodeCredentials(e.to_string()))
        }
    }

    fn api_key(key: &str) -> ResolvedCredential {
        ResolvedCredential {
            credential: ClaudeCredential::ApiKey(key.to_string()),
            source: CredentialSource::ApiKeyEnv,
        }
    }

    #[test]
    fn chain_returns_first_credential() {
        let first = Fixed(Ok(Some(api_key("a"))));
        let second = Fixed(Ok(Some(api_key("b"))));
        assert_eq!(resolve_credential(&[&first, &second]).unwrap(), Some(api_key("a")));
    }

    #[test]
    fn chain_skips_empty_and_failing_providers() {
        let empty = Fixed(Ok(None));
        let failing = Fixed(Err("broken"));
        let working = Fixed(Ok(Some(api_key("b"))));
        assert_eq!(resolve_credential(&[&empty, &failing, &working]).unwrap(), Some(api_key("b")));
    }

    #[test]
    fn chain_reports_first_error_when_nothing_works() {
        let empty = Fixed(Ok(None));
        let failing = Fixed(Err("broken"));
        let err = resolve_credential(&[&empty, &failing]).unwrap_err();
        assert!(err.to_string().contains("broken"));
    }

    #[test]
    fn chain_with_nothing_configured_is_none() {
        let empty = Fixed(Ok(None));
        assert_eq!(resolve_credential(&[&empty]).unwrap(), None);
    }

    #[test]
    fn api_key_provider() {
        assert_eq!(ApiKeyProvider { api_key: None }.load().unwrap(), None);
        assert_eq!(
            ApiKeyProvider { api_key: Some("k".to_string()) }.load().unwrap(),
            Some(api_key("k"))
        );
    }

    #[test]
    fn debug_output_redacts_secrets() {
        let debug = format!(
            "{:?} {:?}",
            ClaudeCredential::ApiKey("sk-ant-api03-secret".to_string()),
            ClaudeCredential::OAuthToken("sk-ant-oat01-secret".to_string())
        );
        assert!(!debug.contains("secret"));
    }
}
