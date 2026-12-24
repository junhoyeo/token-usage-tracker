//! Synthetic.new detection and Octofriend session parser
//!
//! Detects synthetic.new API usage across existing agent sessions by model/provider patterns,
//! and parses Octofriend's SQLite database when token data is available.

use super::utils::{open_readonly_sqlite_opt, sqlite_for_each_row_on};
use super::{SharedStr, UnifiedMessage};
use crate::TokenBreakdown;
use std::path::Path;

// =============================================================================
// Detection Functions (Strategy 1: detect synthetic.new usage in other sources)
// =============================================================================

/// Check if a model ID indicates synthetic.new API usage.
///
/// synthetic.new uses `hf:` prefixed model IDs in requests and may return
/// provider-prefixed model IDs like `accounts/fireworks/models/...` in responses.
pub fn is_synthetic_model(model_id: &str) -> bool {
    let lower = model_id.to_lowercase();

    // HuggingFace-style model IDs used by synthetic.new
    if lower.starts_with("hf:") {
        return true;
    }

    // Fireworks provider-prefixed responses
    if lower.starts_with("accounts/fireworks/") {
        return true;
    }

    // Together AI provider-prefixed responses
    if lower.starts_with("accounts/together/") {
        return true;
    }

    false
}

/// Check if a provider ID indicates synthetic.new API usage.
pub fn is_synthetic_provider(provider_id: &str) -> bool {
    let lower = provider_id.to_lowercase();
    matches!(
        lower.as_str(),
        "synthetic" | "glhf" | "synthetic.new" | "octofriend"
    )
}

/// Check if a message appears to have been routed through Synthetic's gateway.
pub fn is_synthetic_gateway(model_id: &str, provider_id: &str) -> bool {
    // Self-hosted vLLM names are server aliases, not evidence of gateway routing.
    !provider_id.eq_ignore_ascii_case("vllm")
        && (is_synthetic_model(model_id) || is_synthetic_provider(provider_id))
}

// =============================================================================
// Model name normalization (strip synthetic.new prefixes for pricing lookup)
// =============================================================================

/// Normalize a synthetic.new model ID to a standard form for pricing lookup.
/// e.g. "hf:deepseek-ai/DeepSeek-V3-0324" -> "deepseek-v3-0324"
/// e.g. "accounts/fireworks/models/deepseek-v3-0324" -> "deepseek-v3-0324"
pub fn normalize_synthetic_model(model_id: &str) -> String {
    let lower = model_id.to_lowercase();

    // Strip "hf:" prefix and org name
    if let Some(rest) = lower.strip_prefix("hf:") {
        // "hf:deepseek-ai/DeepSeek-V3-0324" -> "deepseek-v3-0324"
        if let Some((_org, model)) = rest.split_once('/') {
            return model.to_string();
        }
        return rest.to_string();
    }

    // Strip "accounts/<provider>/models/" prefix
    if let Some(rest) = lower.strip_prefix("accounts/") {
        // "accounts/fireworks/models/deepseek-v3-0324" -> "deepseek-v3-0324"
        if let Some(models_rest) = rest.split_once("/models/") {
            return models_rest.1.to_string();
        }
    }

    lower
}

/// Pricing-ready identity for a row routed through Synthetic's gateway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntheticGatewayFields {
    /// Model ID with gateway prefixes stripped.
    pub model_id: String,
    /// Replacement provider, set only when the row named none.
    pub provider_id: Option<&'static str>,
}

/// Normalized fields for a Synthetic gateway row, or `None` when the row did
/// not go through the gateway. Borrows its inputs, so callers holding shared
/// handles can check and normalize in one pass without copying first.
pub fn synthetic_gateway_fields(
    model_id: &str,
    provider_id: &str,
) -> Option<SyntheticGatewayFields> {
    if !is_synthetic_gateway(model_id, provider_id) {
        return None;
    }
    let provider_id = (provider_id.is_empty() || provider_id.eq_ignore_ascii_case("unknown"))
        .then_some("synthetic");
    Some(SyntheticGatewayFields {
        model_id: normalize_synthetic_model(model_id),
        provider_id,
    })
}

/// Rewrite a Synthetic gateway row's identity in place for pricing, keeping
/// the raw model as the pricing model when none is set. Returns `false` for
/// rows that did not go through the gateway. Fields that do not change keep
/// their shared handles, and the gateway check runs once.
pub fn normalize_synthetic_gateway_identity(
    model_id: &mut SharedStr,
    provider_id: &mut SharedStr,
    pricing_model_id: &mut Option<SharedStr>,
) -> bool {
    let Some(fields) = synthetic_gateway_fields(model_id, provider_id) else {
        return false;
    };
    if fields.model_id != model_id.as_str() {
        let raw = std::mem::replace(model_id, SharedStr::from(fields.model_id));
        pricing_model_id.get_or_insert(raw);
    }
    if let Some(provider) = fields.provider_id {
        *provider_id = SharedStr::from(provider);
    }
    true
}

/// Normalize synthetic gateway fields without changing the originating client.
pub fn normalize_synthetic_gateway_fields(model_id: &mut String, provider_id: &mut String) -> bool {
    let Some(fields) = synthetic_gateway_fields(model_id, provider_id) else {
        return false;
    };
    *model_id = fields.model_id;
    if let Some(provider) = fields.provider_id {
        *provider_id = provider.to_string();
    }
    true
}

/// Compatibility matcher for `--synthetic` / synthetic source selection.
pub fn matches_synthetic_filter(client: &str, model_id: &str, provider_id: &str) -> bool {
    client.eq_ignore_ascii_case("synthetic") || is_synthetic_gateway(model_id, provider_id)
}

// =============================================================================
// Octofriend SQLite Parser (Strategy 2: parse Octofriend sessions)
// =============================================================================

/// Parse Octofriend's SQLite database for token usage data.
///
/// Currently Octofriend only stores input_history (no token data).
/// This function checks for token-related tables and parses them when available,
/// making it future-proof for when Octofriend adds token persistence.
pub fn parse_octofriend_sqlite(db_path: &Path) -> Vec<UnifiedMessage> {
    let Some(conn) = open_readonly_sqlite_opt(db_path) else {
        return Vec::new();
    };

    // Check if a token-tracking table exists (future-proofing)
    // Octofriend may add tables like 'messages', 'sessions', or 'token_usage'
    let has_messages_table: bool = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN ('messages', 'sessions', 'token_usage')",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count > 0)
        .unwrap_or(false);

    if !has_messages_table {
        return Vec::new();
    }

    // If messages table exists, attempt to parse it
    // This follows the OpenCode SQLite pattern:
    // SELECT id, session_id, data FROM messages WHERE role = 'assistant' AND tokens IS NOT NULL
    let mut messages = Vec::new();

    // Quiet scans: Octofriend may have any one of these tables, so a missing
    // one is the expected case rather than a fault worth logging.

    // Try 'messages' table first (most likely schema)
    sqlite_for_each_row_on(
        &conn,
        db_path,
        "SELECT id, model, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, cost, timestamp, session_id, provider FROM messages WHERE input_tokens IS NOT NULL OR output_tokens IS NOT NULL",
        None,
        &mut |row| {
            let id: String = row.get(0)?;
            let model_id: String = row.get::<_, String>(1).unwrap_or_default();
            let input: i64 = row.get::<_, i64>(2).unwrap_or(0);
            let output: i64 = row.get::<_, i64>(3).unwrap_or(0);
            let cache_read: i64 = row.get::<_, i64>(4).unwrap_or(0);
            let cache_write: i64 = row.get::<_, i64>(5).unwrap_or(0);
            let reasoning: i64 = row.get::<_, i64>(6).unwrap_or(0);
            let cost: f64 = row.get::<_, f64>(7).unwrap_or(0.0);
            let timestamp: f64 = row.get::<_, f64>(8).unwrap_or(0.0);
            let session_id: String = row.get::<_, String>(9).unwrap_or_else(|_| "unknown".to_string());
            let provider: String = row.get::<_, String>(10).unwrap_or_else(|_| "synthetic".to_string());

            let total = input + output + cache_read + cache_write + reasoning;
            if total == 0 {
                return Ok(());
            }

            let ts_ms = if timestamp > 1e12 {
                timestamp as i64
            } else {
                (timestamp * 1000.0) as i64
            };

            let mut msg = UnifiedMessage::new(
                "synthetic",
                normalize_synthetic_model(&model_id),
                provider,
                session_id,
                ts_ms,
                TokenBreakdown {
                    input: input.max(0),
                    output: output.max(0),
                    cache_read: cache_read.max(0),
                    cache_write: cache_write.max(0),
                    cache_write_1h: 0,
                    reasoning: reasoning.max(0),
                },
                cost.max(0.0),
            );
            msg.dedup_key = Some(id);
            messages.push(msg);
            Ok(())
        },
    );

    // Try 'token_usage' table as alternative schema
    if messages.is_empty() {
        sqlite_for_each_row_on(
            &conn,
            db_path,
            "SELECT id, model, input_tokens, output_tokens, timestamp, session_id FROM token_usage WHERE input_tokens > 0 OR output_tokens > 0",
            None,
            &mut |row| {
                let id: String = row.get(0)?;
                let model_id: String = row.get::<_, String>(1).unwrap_or_default();
                let input: i64 = row.get::<_, i64>(2).unwrap_or(0);
                let output: i64 = row.get::<_, i64>(3).unwrap_or(0);
                let timestamp: f64 = row.get::<_, f64>(4).unwrap_or(0.0);
                let session_id: String = row.get::<_, String>(5).unwrap_or_else(|_| "unknown".to_string());

                let ts_ms = if timestamp > 1e12 {
                    timestamp as i64
                } else {
                    (timestamp * 1000.0) as i64
                };

                let mut msg = UnifiedMessage::new(
                    "synthetic",
                    normalize_synthetic_model(&model_id),
                    "synthetic",
                    session_id,
                    ts_ms,
                    TokenBreakdown {
                        input: input.max(0),
                        output: output.max(0),
                        cache_read: 0,
                        cache_write: 0,
                        cache_write_1h: 0,
                        reasoning: 0,
                    },
                    0.0,
                );
                msg.dedup_key = Some(id);
                messages.push(msg);
                Ok(())
            },
        );
    }

    messages
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gateway_message(model: &str, provider: &str) -> UnifiedMessage {
        UnifiedMessage::new(
            "opencode",
            model,
            provider,
            "s1",
            0,
            TokenBreakdown::default(),
            0.0,
        )
    }

    #[test]
    fn normalize_synthetic_gateway_rewrites_model_and_blank_provider() {
        let mut msg = gateway_message("hf:deepseek-ai/DeepSeek-V3-0324", "unknown");
        assert!(msg.normalize_synthetic_gateway());
        assert_eq!(msg.model_id.as_str(), "deepseek-v3-0324");
        assert_eq!(msg.provider_id.as_str(), "synthetic");
        assert_eq!(
            msg.pricing_model_id.as_deref(),
            Some("hf:deepseek-ai/DeepSeek-V3-0324")
        );
    }

    #[test]
    fn normalize_synthetic_gateway_keeps_named_provider_and_existing_pricing_model() {
        let mut msg = gateway_message("hf:zai-org/GLM-4.7", "glhf");
        msg.pricing_model_id = Some("explicit".into());
        assert!(msg.normalize_synthetic_gateway());
        assert_eq!(msg.model_id.as_str(), "glm-4.7");
        assert_eq!(msg.provider_id.as_str(), "glhf");
        assert_eq!(msg.pricing_model_id.as_deref(), Some("explicit"));
    }

    #[test]
    fn normalize_synthetic_gateway_ignores_other_rows() {
        let mut msg = gateway_message("claude-sonnet-4", "anthropic");
        assert!(!msg.normalize_synthetic_gateway());
        assert_eq!(msg.model_id.as_str(), "claude-sonnet-4");
        assert!(msg.pricing_model_id.is_none());
    }

    #[test]
    fn test_is_synthetic_model_hf_prefix() {
        assert!(is_synthetic_model("hf:deepseek-ai/DeepSeek-V3-0324"));
        assert!(is_synthetic_model("hf:zai-org/GLM-4.7"));
        assert!(is_synthetic_model("hf:moonshotai/Kimi-K2.5"));
        assert!(is_synthetic_model("hf:MiniMaxAI/MiniMax-M2.1"));
    }

    #[test]
    fn test_is_synthetic_model_fireworks_prefix() {
        assert!(is_synthetic_model(
            "accounts/fireworks/models/deepseek-v3-0324"
        ));
        assert!(is_synthetic_model("accounts/fireworks/models/glm-4.7"));
    }

    #[test]
    fn test_is_synthetic_model_together_prefix() {
        assert!(is_synthetic_model("accounts/together/models/qwen3-235b"));
    }

    #[test]
    fn test_is_synthetic_model_negative() {
        assert!(!is_synthetic_model("claude-sonnet-4-5"));
        assert!(!is_synthetic_model("gpt-5.2-codex"));
        assert!(!is_synthetic_model("deepseek-v3"));
        assert!(!is_synthetic_model("gemini-2.5-pro"));
    }

    #[test]
    fn test_is_synthetic_provider() {
        assert!(is_synthetic_provider("synthetic"));
        assert!(is_synthetic_provider("glhf"));
        assert!(is_synthetic_provider("Synthetic"));
        assert!(is_synthetic_provider("GLHF"));
        assert!(is_synthetic_provider("synthetic.new"));
        assert!(is_synthetic_provider("octofriend"));
    }

    #[test]
    fn test_is_synthetic_provider_negative() {
        assert!(!is_synthetic_provider("anthropic"));
        assert!(!is_synthetic_provider("openai"));
        assert!(!is_synthetic_provider("moonshot"));
        assert!(!is_synthetic_provider("fireworks"));
    }

    #[test]
    fn test_normalize_synthetic_model_hf() {
        assert_eq!(
            normalize_synthetic_model("hf:deepseek-ai/DeepSeek-V3-0324"),
            "deepseek-v3-0324"
        );
        assert_eq!(normalize_synthetic_model("hf:zai-org/GLM-4.7"), "glm-4.7");
        assert_eq!(
            normalize_synthetic_model("hf:moonshotai/Kimi-K2.5"),
            "kimi-k2.5"
        );
    }

    #[test]
    fn test_normalize_synthetic_model_fireworks() {
        assert_eq!(
            normalize_synthetic_model("accounts/fireworks/models/deepseek-v3-0324"),
            "deepseek-v3-0324"
        );
    }

    #[test]
    fn test_normalize_synthetic_model_passthrough() {
        assert_eq!(
            normalize_synthetic_model("claude-sonnet-4-5"),
            "claude-sonnet-4-5"
        );
        assert_eq!(normalize_synthetic_model("gpt-4o"), "gpt-4o");
    }

    #[test]
    fn test_normalize_synthetic_gateway_fields_sets_provider_when_unknown() {
        let mut model_id = "hf:deepseek-ai/DeepSeek-V3-0324".to_string();
        let mut provider_id = "unknown".to_string();

        let matched = normalize_synthetic_gateway_fields(&mut model_id, &mut provider_id);

        assert!(matched);
        assert_eq!(model_id, "deepseek-v3-0324");
        assert_eq!(provider_id, "synthetic");
    }

    #[test]
    fn test_normalize_synthetic_gateway_fields_preserves_existing_provider() {
        let mut model_id = "accounts/fireworks/models/deepseek-v3-0324".to_string();
        let mut provider_id = "fireworks".to_string();

        let matched = normalize_synthetic_gateway_fields(&mut model_id, &mut provider_id);

        assert!(matched);
        assert_eq!(model_id, "deepseek-v3-0324");
        assert_eq!(provider_id, "fireworks");
    }

    #[test]
    fn test_matches_synthetic_filter_accepts_gateway_traffic_without_rewriting_client() {
        assert!(matches_synthetic_filter(
            "opencode",
            "hf:deepseek-ai/DeepSeek-V3-0324",
            "unknown"
        ));
        assert!(matches_synthetic_filter(
            "claude",
            "claude-sonnet-4-5",
            "glhf"
        ));
        assert!(!matches_synthetic_filter("opencode", "gpt-4o", "anthropic"));
    }

    #[test]
    fn test_parse_octofriend_sqlite_nonexistent() {
        let result = parse_octofriend_sqlite(Path::new("/nonexistent/path/sqlite.db"));
        assert!(result.is_empty());
    }
}
