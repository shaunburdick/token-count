//! Integration tests for Claude API mode
//!
//! Tests the --accurate flag behavior including error handling, consent requirements,
//! and fallback to estimation when API is unavailable.
//!
//! Note: These tests use a mutex to serialize access to environment variables,
//! preventing race conditions when tests run in parallel.

use assert_cmd::Command;
use predicates::prelude::*;
use std::path::Path;
use std::sync::Mutex;
use tempfile::TempDir;

// Global mutex to serialize tests that manipulate environment variables
static ENV_MUTEX: Mutex<()> = Mutex::new(());

/// Hide every credential source from the command: no API key, no Claude Code
/// token, and a Claude Code config dir (`claude_dir`) of the test's choosing.
///
/// Setting `CLAUDE_CONFIG_DIR` also moves the macOS Keychain lookup to a
/// service derived from that path, so the developer's real login is not used.
fn without_credentials<'a>(cmd: &'a mut Command, claude_dir: &TempDir) -> &'a mut Command {
    cmd.env_remove("ANTHROPIC_API_KEY")
        .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
        .env("CLAUDE_CONFIG_DIR", claude_dir.path())
}

/// Write a Claude Code `.credentials.json` with the given token and expiry (epoch ms)
fn write_claude_credentials(dir: &Path, token: &str, expires_at_ms: u64) {
    let json = format!(
        r#"{{"claudeAiOauth":{{"accessToken":"{}","refreshToken":"r","expiresAt":{},"scopes":["user:inference"]}}}}"#,
        token, expires_at_ms
    );
    std::fs::write(dir.join(".credentials.json"), json).unwrap();
}

#[test]
fn test_api_mode_with_invalid_key() {
    let _lock = ENV_MUTEX.lock().unwrap();

    let mut cmd = Command::cargo_bin("token-count").unwrap();
    cmd.env("ANTHROPIC_API_KEY", "invalid-key-123")
        .arg("--model")
        .arg("claude")
        .arg("--accurate")
        .arg("-y")
        .write_stdin("test");

    // With invalid key, API call will fail and fall back to estimation
    // Should succeed with estimation and show warning in stderr
    let output = cmd.output().unwrap();

    // Should output token count (estimation fallback)
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.trim().is_empty(), "Should output token count");

    // Should have warning about API failure and fallback
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("falling back to estimation"),
        "Expected fallback warning, got: {}",
        stderr
    );
}

#[test]
fn test_api_mode_missing_key_verbose_error() {
    let _lock = ENV_MUTEX.lock().unwrap();

    let claude_dir = TempDir::new().unwrap();
    let mut cmd = Command::cargo_bin("token-count").unwrap();
    without_credentials(&mut cmd, &claude_dir)
        .arg("--model")
        .arg("claude")
        .arg("--accurate")
        .arg("-y")
        .write_stdin("test");

    // Error should include setup instructions for both credential options
    cmd.assert()
        .failure()
        .stderr(predicate::str::contains("export ANTHROPIC_API_KEY="))
        .stderr(predicate::str::contains("claude /login"))
        .stderr(predicate::str::contains("omit --accurate flag"));
}

#[test]
fn test_api_mode_non_interactive_without_yes() {
    let _lock = ENV_MUTEX.lock().unwrap();

    let mut cmd = Command::cargo_bin("token-count").unwrap();
    cmd.env_remove("ANTHROPIC_API_KEY")
        .arg("--model")
        .arg("claude")
        .arg("--accurate")
        .write_stdin("test");

    // Should fail in non-interactive mode without -y flag
    cmd.assert()
        .failure()
        .stderr(predicate::str::contains("non-interactive"))
        .stderr(predicate::str::contains("-y"));
}

#[test]
fn test_api_mode_only_applies_to_claude() {
    // OpenAI models should work with --accurate without needing consent or API key
    let mut cmd = Command::cargo_bin("token-count").unwrap();
    cmd.arg("--model").arg("gpt-4").arg("--accurate").write_stdin("test");

    // Should succeed (tiktoken is offline)
    cmd.assert().success();
}

#[test]
fn test_accurate_flag_without_yes_non_interactive() {
    let _lock = ENV_MUTEX.lock().unwrap();

    let mut cmd = Command::cargo_bin("token-count").unwrap();
    cmd.env("ANTHROPIC_API_KEY", "sk-test-key")
        .arg("--model")
        .arg("claude")
        .arg("--accurate")
        .write_stdin("test");

    // Non-interactive without -y should fail with clear message
    cmd.assert()
        .failure()
        .stderr(predicate::str::contains("consent"))
        .stderr(predicate::str::contains("non-interactive"));
}

#[test]
fn test_yes_flag_requires_accurate() {
    // -y flag should work but not change behavior without --accurate
    let mut cmd = Command::cargo_bin("token-count").unwrap();
    cmd.arg("--model").arg("claude").arg("-y").write_stdin("test");

    // Should succeed with estimation (no API call)
    cmd.assert().success();
}

#[test]
fn test_estimation_fallback_message() {
    let _lock = ENV_MUTEX.lock().unwrap();

    let mut cmd = Command::cargo_bin("token-count").unwrap();
    cmd.env("ANTHROPIC_API_KEY", "sk-invalid")
        .arg("--model")
        .arg("claude")
        .arg("--accurate")
        .arg("-y")
        .write_stdin("test");

    let output = cmd.output().unwrap();

    // Should produce output (estimation fallback)
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.trim().is_empty(), "Should output token count");

    // May have warning in stderr
    let stderr = String::from_utf8(output.stderr).unwrap();
    if !stderr.is_empty() {
        assert!(
            stderr.contains("Falling back") || stderr.contains("API"),
            "Unexpected stderr: {}",
            stderr
        );
    }
}

#[test]
fn test_all_claude_models_require_consent() {
    let models = vec!["claude-opus-4-6", "claude-sonnet-4-6", "claude-haiku-4-5"];

    for model in models {
        let mut cmd = Command::cargo_bin("token-count").unwrap();
        cmd.arg("--model").arg(model).arg("--accurate").write_stdin("test");

        // All Claude models in accurate mode require consent
        cmd.assert().failure().stderr(predicate::str::contains("non-interactive"));
    }
}

#[test]
fn test_api_mode_uses_claude_code_credentials_file() {
    let _lock = ENV_MUTEX.lock().unwrap();

    let claude_dir = TempDir::new().unwrap();
    // Far-future expiry; the token itself is fake, so the API rejects it
    write_claude_credentials(claude_dir.path(), "sk-ant-oat01-invalid", 32_503_680_000_000);

    let mut cmd = Command::cargo_bin("token-count").unwrap();
    without_credentials(&mut cmd, &claude_dir)
        .arg("--model")
        .arg("claude")
        .arg("--accurate")
        .arg("-y")
        .write_stdin("test");

    let output = cmd.output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();

    // The rejected call falls back to estimation and names the credential source
    assert!(output.status.success(), "Expected success, got: {}", stderr);
    assert!(!stdout.trim().is_empty(), "Should output token count");
    assert!(stderr.contains("falling back to estimation"), "Unexpected stderr: {}", stderr);
    assert!(stderr.contains(".credentials.json"), "Expected credential source, got: {}", stderr);
    assert!(!stderr.contains("sk-ant-oat01-invalid"), "Token must not be printed: {}", stderr);
}

#[test]
fn test_api_mode_expired_claude_code_credentials() {
    let _lock = ENV_MUTEX.lock().unwrap();

    let claude_dir = TempDir::new().unwrap();
    write_claude_credentials(claude_dir.path(), "sk-ant-oat01-expired", 1_000);

    let mut cmd = Command::cargo_bin("token-count").unwrap();
    without_credentials(&mut cmd, &claude_dir)
        .arg("--model")
        .arg("claude")
        .arg("--accurate")
        .arg("-y")
        .write_stdin("test");

    cmd.assert()
        .failure()
        .stderr(predicate::str::contains("expired"))
        .stderr(predicate::str::contains("Run `claude`"))
        .stderr(predicate::str::contains("sk-ant-oat01-expired").not());
}

#[test]
fn test_api_key_takes_precedence_over_claude_code() {
    let _lock = ENV_MUTEX.lock().unwrap();

    let claude_dir = TempDir::new().unwrap();
    // An expired Claude Code login would be an error if it were consulted
    write_claude_credentials(claude_dir.path(), "sk-ant-oat01-expired", 1_000);

    let mut cmd = Command::cargo_bin("token-count").unwrap();
    without_credentials(&mut cmd, &claude_dir)
        .env("ANTHROPIC_API_KEY", "sk-invalid")
        .arg("--model")
        .arg("claude")
        .arg("--accurate")
        .arg("-y")
        .write_stdin("test");

    cmd.assert()
        .success()
        .stderr(predicate::str::contains("ANTHROPIC_API_KEY environment variable"))
        .stderr(predicate::str::contains("expired").not());
}
