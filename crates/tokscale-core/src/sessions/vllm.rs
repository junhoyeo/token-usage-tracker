//! Usage-only receipts from a self-hosted vLLM Chat Completions endpoint.

use super::utils::for_each_json_line;
use super::UnifiedMessage;
use crate::TokenBreakdown;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;

#[derive(Deserialize)]
struct Receipt {
    id: String,
    model: String,
    created: i64,
    usage: Usage,
}

#[derive(Deserialize)]
struct Usage {
    prompt_tokens: i64,
    completion_tokens: i64,
    total_tokens: i64,
    prompt_tokens_details: Option<PromptDetails>,
    completion_tokens_details: Option<CompletionDetails>,
}

#[derive(Deserialize)]
struct PromptDetails {
    cached_tokens: Option<i64>,
    created_cache_tokens: Option<i64>,
}

#[derive(Deserialize)]
struct CompletionDetails {
    reasoning_tokens: Option<i64>,
}

// vLLM defaults the public model name to --model, which may be a filesystem
// path. Keep recognizable Hugging Face IDs, but discard directories otherwise.
fn public_model_id(raw: &str) -> Option<&str> {
    let model = raw.trim();
    let has_drive = matches!(model.as_bytes(), [b'a'..=b'z' | b'A'..=b'Z', b':', ..]);
    let model = if has_drive { &model[2..] } else { model };
    let repo_part = |part: &str| {
        part.starts_with(|c: char| c.is_ascii_alphanumeric())
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    if !has_drive
        && model
            .split_once('/')
            .is_some_and(|(owner, name)| repo_part(owner) && repo_part(name))
    {
        return Some(model);
    }

    let name = model
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()?
        .trim();
    let path_like = has_drive || model.contains(['/', '\\']);
    if matches!(name, "" | "." | "..") || (path_like && name.chars().nth(1).is_none()) {
        return None;
    }
    Some(name)
}

impl Receipt {
    fn into_message(self) -> Option<UnifiedMessage> {
        let id = self.id.trim();
        let model = public_model_id(&self.model)?;
        // Require the original API identity, timestamp, and internally
        // consistent counters. Never infer historical dates from file times.
        let timestamp = chrono::DateTime::from_timestamp(self.created, 0)?.timestamp_millis();
        let usage = self.usage;
        let prompt = usage.prompt_tokens;
        let completion = usage.completion_tokens;
        if id.is_empty()
            || timestamp <= 0
            || prompt < 0
            || completion < 0
            || usage.total_tokens <= 0
            || prompt.checked_add(completion)? != usage.total_tokens
        {
            return None;
        }

        let (cache_read, cache_write) = usage.prompt_tokens_details.map_or((0, 0), |details| {
            (
                details.cached_tokens.unwrap_or(0),
                details.created_cache_tokens.unwrap_or(0),
            )
        });
        let reasoning = usage
            .completion_tokens_details
            .and_then(|d| d.reasoning_tokens)
            .unwrap_or(0);
        let cached = cache_read.checked_add(cache_write)?;
        if cache_read < 0
            || cache_write < 0
            || cached > prompt
            || !(0..=completion).contains(&reasoning)
        {
            return None;
        }

        let mut message = UnifiedMessage::new_with_dedup(
            "vllm",
            model,
            "vllm",
            id,
            timestamp,
            TokenBreakdown {
                input: prompt - cached,
                output: completion - reasoning,
                cache_read,
                cache_write,
                reasoning,
                ..Default::default()
            },
            0.0,
            Some(format!("vllm:{id}")),
        );
        // Self-hosted API calls have no per-token provider fee. This is
        // not an estimate of electricity, hardware, or cloud-hosting costs.
        message.mark_provider_reported_cost();
        message.is_turn_start = true;
        Some(message)
    }
}

pub fn parse_vllm_file(path: &Path) -> Vec<UnifiedMessage> {
    let mut messages = Vec::new();
    for_each_json_line(path, &mut |_, line| {
        if let Some(message) = serde_json::from_str::<Receipt>(line)
            .ok()
            .and_then(Receipt::into_message)
        {
            messages.push(message);
        }
    });
    messages
}

/// Keep one copy of an equal receipt and none of a conflicting response ID.
/// Run across the whole ledger after loading every file (including warm cache
/// hits), so a later exact copy cannot resurrect an ID already in conflict.
pub(crate) fn dedup_receipts(mut messages: Vec<UnifiedMessage>) -> Vec<UnifiedMessage> {
    let mut first_by_id = HashMap::new();
    for (index, message) in messages.iter().enumerate() {
        first_by_id
            .entry(message.session_id.clone())
            .and_modify(|first: &mut Option<usize>| {
                if first.is_some_and(|previous| {
                    let previous = &messages[previous];
                    previous.model_id != message.model_id
                        || previous.timestamp != message.timestamp
                        || previous.tokens != message.tokens
                }) {
                    *first = None;
                }
            })
            .or_insert(Some(index));
    }

    let mut index = 0;
    messages.retain(|message| {
        let keep = first_by_id[&message.session_id] == Some(index);
        index += 1;
        keep
    });
    messages
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(model: &str, reads: i64, writes: i64) -> Option<UnifiedMessage> {
        let row = serde_json::json!({
            "id": "chatcmpl-a",
            "model": model,
            "created": 1783591200,
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "total_tokens": 120,
                "prompt_tokens_details": {
                    "cached_tokens": reads,
                    "created_cache_tokens": writes,
                },
            },
        });
        serde_json::from_value::<Receipt>(row)
            .unwrap()
            .into_message()
    }

    #[test]
    fn vllm_model_identity_does_not_retain_local_paths() {
        for (raw, expected) in [
            (" /Users/example/private/ExampleModel/ ", "ExampleModel"),
            (r"C:\Users\example\private\ExampleModel", "ExampleModel"),
            ("C:/Users/example/private/ExampleModel", "ExampleModel"),
            (r"\\example\models\ExampleModel", "ExampleModel"),
            ("~/private/ExampleModel", "ExampleModel"),
            ("./private/ExampleModel", "ExampleModel"),
            ("private/models/ExampleModel", "ExampleModel"),
            ("Org/ExampleModel", "Org/ExampleModel"),
            ("Org/x", "Org/x"),
            ("x", "x"),
        ] {
            let row = message(raw, 0, 0).unwrap();
            assert_eq!(row.model_id.as_ref(), expected, "{raw}");
            assert_eq!(
                crate::canonical_model_id(&row.model_id),
                expected.to_lowercase(),
                "{raw}"
            );
        }
    }

    #[test]
    fn vllm_rejects_paths_without_a_model_name() {
        for raw in ["/", r"C:\", "/models/..", "/models/ /", "/models/x", " "] {
            assert!(message(raw, 0, 0).is_none(), "{raw}");
        }
    }

    #[test]
    fn vllm_rejects_invalid_cache_splits() {
        for (reads, writes) in [(30, 71), (0, -1), (1, i64::MAX), (101, 0)] {
            assert!(
                message("model", reads, writes).is_none(),
                "{reads}/{writes}"
            );
        }
    }
}
