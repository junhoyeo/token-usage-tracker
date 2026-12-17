//! Attribute Codex and OMP response-scoped usage to the model reported by Magpie.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::BufReader;
use std::path::PathBuf;

use serde::Deserialize;

use super::opencodex::{read_bounded_line, BoundedLine};
use super::{CostSource, SharedStr, UnifiedMessage};

#[derive(Deserialize)]
struct LedgerRow {
    agent: Option<String>,
    response_id: Option<String>,
    provider: Option<String>,
    served: Option<String>,
    req: Option<String>,
    #[serde(rename = "in")]
    input: Option<i64>,
    out: Option<i64>,
    cache_read: Option<i64>,
    cache_write: Option<i64>,
    reasoning: Option<i64>,
    status: Option<i32>,
    err: Option<String>,
    source: Option<String>,
    computer: Option<String>,
    via: Option<String>,
    rejected: Option<bool>,
    handed_on: Option<bool>,
    tier_served: Option<String>,
}

fn codex_response_id(message: &UnifiedMessage) -> Option<&str> {
    if message.client != "codex"
        || message.message_count != 1
        || message.model_attribution_conflicted
    {
        return None;
    }
    if let Some(id) = message.codex_response_id.as_deref() {
        return Some(id);
    }
    let key = message
        .dedup_key
        .as_deref()?
        .strip_prefix("codex:usage-record:")?;
    let (scope, id) = key.split_once(':')?;
    (!scope.is_empty() && !id.is_empty() && !id.contains(':')).then_some(id)
}

fn omp_response_id(message: &UnifiedMessage) -> Option<&str> {
    if message.client != "omp" || message.message_count != 1 || message.model_attribution_conflicted
    {
        return None;
    }
    let key = message
        .dedup_key
        .as_deref()?
        .strip_prefix("omp:response:")?;
    let trimmed = key.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn ledger_path(home: &str, use_env_roots: bool) -> PathBuf {
    if use_env_roots {
        if let Some(root) = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
            if root.is_absolute() {
                return root.join("magpie/usage.jsonl");
            }
        }
    }
    PathBuf::from(home).join(".config/magpie/usage.jsonl")
}

fn attribute_client_responses<F>(
    home: &str,
    use_env_roots: bool,
    messages: &mut [UnifiedMessage],
    already_attributed: &HashSet<usize>,
    agent: &str,
    extract_response_id: F,
) -> usize
where
    F: Fn(&UnifiedMessage) -> Option<&str>,
{
    let mut wanted = HashMap::new();
    for (index, message) in messages.iter().enumerate() {
        // A claimed row still makes a second use of the same ID ambiguous.
        if let Some(id) = extract_response_id(message) {
            wanted
                .entry(id.to_string())
                .and_modify(|slot| *slot = None)
                .or_insert_with(|| (!already_attributed.contains(&index)).then_some(index));
        }
    }
    if wanted.values().all(Option::is_none) {
        return 0;
    }

    let Ok(file) = File::open(ledger_path(home, use_env_roots)) else {
        return 0;
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut rows: HashMap<String, Option<LedgerRow>> = HashMap::new();
    loop {
        match read_bounded_line(&mut reader, &mut line) {
            Ok(BoundedLine::Eof) => break,
            Ok(BoundedLine::Oversized) => continue,
            Ok(BoundedLine::Line) => {}
            Err(_) => return 0,
        }
        let Ok(row) = simd_json::serde::from_slice::<LedgerRow>(&mut line) else {
            continue;
        };
        let Some(id) = row
            .response_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !wanted.contains_key(id) {
            continue;
        }
        rows.entry(id.to_string())
            .and_modify(|existing| *existing = None)
            .or_insert(Some(row));
    }

    let mut attributed = 0;
    for (id, index) in wanted {
        let (Some(index), Some(Some(row))) = (index, rows.remove(&id)) else {
            continue;
        };
        let message = &mut messages[index];
        let (Some(provider), Some(served), Some(input), Some(output)) = (
            row.provider.as_deref(),
            row.served.as_deref(),
            row.input,
            row.out,
        ) else {
            continue;
        };
        let served = served.trim();
        let lower = served.to_ascii_lowercase();
        let gateway_input = input
            .checked_add(row.cache_read.unwrap_or(0))
            .and_then(|n| n.checked_add(row.cache_write.unwrap_or(0)));
        let recorded_input = message
            .tokens
            .input
            .checked_add(message.tokens.cache_read)
            .and_then(|n| n.checked_add(message.tokens.cache_write));
        let recorded_output = message.tokens.output.checked_add(message.tokens.reasoning);
        if row.agent.as_deref() != Some(agent)
            || (message.codex_response_id.is_some()
                && row.req.as_deref().is_none_or(|req| req.trim().is_empty()))
            || !row
                .status
                .is_some_and(|status| (200..300).contains(&status))
            || row.err.as_deref().is_some_and(|err| !err.is_empty())
            || row.source.as_deref() == Some("reported")
            || row
                .computer
                .as_deref()
                .is_some_and(|computer| !computer.is_empty())
            || row.via.as_deref().is_some_and(|via| !via.is_empty())
            || row.rejected == Some(true)
            || row.handed_on == Some(true)
            || provider.trim().is_empty()
            || served.is_empty()
            || lower == "auto"
            || lower == "agent_review"
            || crate::pricing::lookup::is_routing_label(served)
            || lower.starts_with("group/")
            || lower.contains("/group/")
            || lower.ends_with("/auto")
            || row
                .req
                .as_deref()
                .is_some_and(|req| req.eq_ignore_ascii_case(served))
            || row.req.as_deref().is_some_and(|req| {
                !req.trim().is_empty() && !req.trim().eq_ignore_ascii_case(message.model_id.trim())
            })
            || input < 0
            || output < 0
            || row.cache_read.unwrap_or(0) < 0
            || row.cache_write.unwrap_or(0) < 0
            || row.reasoning.unwrap_or(0) < 0
            || row
                .cache_read
                .is_some_and(|tokens| tokens != message.tokens.cache_read)
            || row
                .cache_write
                .is_some_and(|tokens| tokens != message.tokens.cache_write)
            || (agent == "codex"
                && row
                    .reasoning
                    .is_some_and(|tokens| tokens != message.tokens.reasoning))
            || (agent == "omp"
                && (row.reasoning.is_some_and(|r| r > output)
                    || (message.tokens.reasoning > 0
                        && row
                            .reasoning
                            .is_some_and(|tokens| tokens != message.tokens.reasoning))))
            || gateway_input.is_none()
            || gateway_input != recorded_input
            || Some(output) != recorded_output
        {
            continue;
        }
        let changed_model = message.model_id != served;
        let changed_tier = row
            .tier_served
            .as_ref()
            .is_some_and(|tier| message.service_tier.as_deref() != Some(tier.as_str()));
        if !changed_model && message.provider_id == provider && !changed_tier {
            continue;
        }
        message.model_id = served.into();
        message.provider_id = provider.into();
        message.pricing_model_id = None;
        if changed_model || row.tier_served.is_some() {
            message.service_tier = row.tier_served.map(SharedStr::from);
        }
        if !message.has_authoritative_cost() {
            message.cost = 0.0;
            message.cost_source = CostSource::Unknown;
        }
        attributed += 1;
    }
    attributed
}

/// Use a unique, completed local gateway response only when its counters agree
/// with the Codex response record. The ledger never supplies additional usage.
pub(crate) fn attribute_codex_responses(
    home: &str,
    use_env_roots: bool,
    messages: &mut [UnifiedMessage],
    already_attributed: &HashSet<usize>,
) -> usize {
    attribute_client_responses(
        home,
        use_env_roots,
        messages,
        already_attributed,
        "codex",
        codex_response_id,
    )
}

/// Use a unique, completed local gateway response only when its counters agree
/// with the confirmed OMP response record. The ledger never supplies additional usage.
pub(crate) fn attribute_omp_responses(
    home: &str,
    use_env_roots: bool,
    messages: &mut [UnifiedMessage],
) -> usize {
    let already_attributed = HashSet::new();
    attribute_client_responses(
        home,
        use_env_roots,
        messages,
        &already_attributed,
        "omp",
        omp_response_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TokenBreakdown;

    #[test]
    fn fallback_usage_key_does_not_supply_a_response_id() {
        let mut message = UnifiedMessage::new(
            "codex",
            "group/auto",
            "openai",
            "session",
            1,
            TokenBreakdown::default(),
            0.0,
        );
        message.dedup_key = Some("codex:usage-record:session:123:500:40:200:10".into());
        assert_eq!(codex_response_id(&message), None);
        message.dedup_key = Some("codex:usage-record:session:resp-123".into());
        assert_eq!(codex_response_id(&message), Some("resp-123"));
    }

    #[test]
    fn codex_duplicate_response_stays_ambiguous_when_opencodex_claims_one_copy() {
        let home = tempfile::tempdir().unwrap();
        let path = ledger_path(home.path().to_str().unwrap(), false);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, r#"{"agent":"codex","response_id":"id","provider":"openai","req":"group/auto","served":"gpt-fixture","in":100,"out":20,"status":200}"#).unwrap();
        let mut row = UnifiedMessage::new(
            "codex",
            "group/auto",
            "openai",
            "session",
            1,
            TokenBreakdown {
                input: 100,
                output: 20,
                ..Default::default()
            },
            0.0,
        );
        row.codex_response_id = Some("id".into());
        for claims in [HashSet::new(), HashSet::from([0]), HashSet::from([1])] {
            let mut rows = vec![row.clone(), row.clone()];
            assert_eq!(
                attribute_codex_responses(home.path().to_str().unwrap(), false, &mut rows, &claims),
                0
            );
            assert!(rows.iter().all(|row| row.model_id == "group/auto"));
        }
    }

    #[test]
    fn omp_response_id_extraction() {
        let mut message = UnifiedMessage::new(
            "omp",
            "auto",
            "omp",
            "session",
            1,
            TokenBreakdown::default(),
            0.0,
        );
        message.dedup_key = Some("omp:response:resp-omp-42".into());
        assert_eq!(omp_response_id(&message), Some("resp-omp-42"));

        message.dedup_key = Some("omp:message:b2:12345:omp:auto:10:20:0:0".into());
        assert_eq!(omp_response_id(&message), None);

        message.client = "codex".into();
        message.dedup_key = Some("omp:response:resp-omp-42".into());
        assert_eq!(omp_response_id(&message), None);

        message.client = "omp".into();
        message.model_attribution_conflicted = true;
        assert_eq!(omp_response_id(&message), None);
    }

    #[test]
    fn duplicate_omp_client_candidates_are_rejected() {
        let temp_home = tempfile::TempDir::new().unwrap();
        let ledger_dir = temp_home.path().join(".config/magpie");
        std::fs::create_dir_all(&ledger_dir).unwrap();
        std::fs::write(
            ledger_dir.join("usage.jsonl"),
            r#"{"agent":"omp","response_id":"dup-resp","provider":"anthropic","served":"claude-sonnet-4-5","req":"group/auto","in":100,"out":50,"status":200}"#
        ).unwrap();

        let mut msg1 = UnifiedMessage::new(
            "omp",
            "group/auto",
            "omp",
            "session-1",
            1,
            TokenBreakdown {
                input: 100,
                output: 50,
                ..Default::default()
            },
            0.0,
        );
        msg1.dedup_key = Some("omp:response:dup-resp".into());

        let mut msg2 = UnifiedMessage::new(
            "omp",
            "group/auto",
            "omp",
            "session-2",
            1,
            TokenBreakdown {
                input: 100,
                output: 50,
                ..Default::default()
            },
            0.0,
        );
        msg2.dedup_key = Some("omp:response:dup-resp".into());

        let mut messages = vec![msg1, msg2];
        let count =
            attribute_omp_responses(temp_home.path().to_str().unwrap(), false, &mut messages);
        assert_eq!(
            count, 0,
            "duplicate client candidates must not be attributed"
        );
        assert_eq!(messages[0].model_id, "group/auto");
        assert_eq!(messages[1].model_id, "group/auto");
    }
}
