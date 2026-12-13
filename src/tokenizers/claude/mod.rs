//! Tokenizer implementation for Anthropic Claude models
//!
//! This module provides tokenization for Claude models using a hybrid approach:
//! - **Default**: Adaptive estimation based on content type (code vs. prose)
//! - **Optional**: Exact counting via Anthropic API (requires --accurate flag and either
//!   `ANTHROPIC_API_KEY` or a local Claude Code login; see [`auth`])

mod api_client;
pub mod auth;
mod estimation;
mod models;

pub use api_client::ClaudeApiClient;
pub use estimation::{detect_content_type, estimate_tokens, ContentType};
pub use models::claude_models;

use crate::error::TokenError;
use crate::tokenizers::registry::ModelConfig;
use crate::tokenizers::{ModelInfo, TokenDetail, Tokenizer};

/// Tokenizer for Anthropic Claude models
pub struct ClaudeTokenizer {
    /// Model configuration (name, context window, etc.)
    config: ModelConfig,

    /// Optional API client (only if --accurate flag set and credentials available)
    api_client: Option<ClaudeApiClient>,

    /// Where the API credentials came from (only if `api_client` is set)
    credential_source: Option<auth::CredentialSource>,
}

impl ClaudeTokenizer {
    /// Create a new Claude tokenizer
    ///
    /// # Arguments
    /// * `config` - Model configuration (name, context window, etc.)
    /// * `use_accurate` - Whether to use API for exact counts (--accurate flag)
    ///
    /// # Returns
    /// * `Ok(Self)` - Successfully created tokenizer
    /// * `Err(TokenError::MissingApiKey)` - Credentials required but none found
    /// * `Err(TokenError::ClaudeCodeCredentials)` - A Claude Code login was found
    ///   but cannot be used (for example, it has expired)
    ///
    /// In accurate mode, credentials come from [`auth::resolve_default_credential`]:
    /// `ANTHROPIC_API_KEY` first, then the local Claude Code login.
    pub fn new(config: ModelConfig, use_accurate: bool) -> Result<Self, TokenError> {
        if !use_accurate {
            return Ok(Self { config, api_client: None, credential_source: None });
        }

        let Some(resolved) = auth::resolve_default_credential()? else {
            return Err(TokenError::MissingApiKey { model: config.name.clone() });
        };

        Ok(Self {
            config,
            api_client: Some(ClaudeApiClient::with_credential(resolved.credential)?),
            credential_source: Some(resolved.source),
        })
    }

    /// Count tokens using estimation or API (async helper)
    ///
    /// This method handles the hybrid approach:
    /// - If API client available, try API call with graceful fallback to estimation
    /// - Otherwise, use estimation
    async fn count_tokens_async(&self, text: &str) -> anyhow::Result<usize> {
        if let Some(client) = &self.api_client {
            // Try API, fall back to estimation on error
            match client.count_tokens(&self.config.name, text).await {
                Ok(count) => Ok(count),
                Err(e) => {
                    let source = self
                        .credential_source
                        .as_ref()
                        .map(|source| format!(" with credentials from {}", source))
                        .unwrap_or_default();
                    eprintln!(
                        "Warning: API call{} failed ({}), falling back to estimation",
                        source, e
                    );
                    Ok(estimate_tokens(text))
                }
            }
        } else {
            // Estimation mode
            Ok(estimate_tokens(text))
        }
    }
}

impl Tokenizer for ClaudeTokenizer {
    fn count_tokens(&self, text: &str) -> anyhow::Result<usize> {
        // Create a simple tokio runtime for the async API call
        // This is necessary because the Tokenizer trait is sync
        if self.api_client.is_some() {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            runtime.block_on(self.count_tokens_async(text))
        } else {
            // Pure estimation (no async needed)
            Ok(estimate_tokens(text))
        }
    }

    fn get_model_info(&self) -> ModelInfo {
        ModelInfo {
            name: self.config.name.clone(),
            encoding: "anthropic-claude".to_string(),
            context_window: self.config.context_window,
            description: self.config.description.clone(),
        }
    }

    fn encode_with_details(&self, _text: &str) -> anyhow::Result<Option<Vec<TokenDetail>>> {
        // Claude uses estimation-based tokenization, so we cannot provide actual token IDs
        Ok(None)
    }
}
