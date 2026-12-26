//! Pi Roam session store parser
//!
//! Pi Roam is Pi's multi-agent app. It writes no JSONL transcripts: each session
//! has its own SQLite database at `<data dir>/pis/<pi>/workers/<session>/store.sqlite`.
//! Its entries hold messages in the shape of Pi's own, so this lane shares
//! [`PiMessage`] with `sessions::pi` and reports under the same `pi` client.
//!
//! One store holds the session's main conversation (ID 1) and one more per
//! subagent. A forked conversation refers to its parent's entries instead of
//! copying them, so reading every entry once counts every reply once.
//!
//! Compactions, prompt cache refreshes, and tools called from inside another
//! tool leave no usage on an entry. Pi Roam adds them only to per-conversation
//! totals without request times, so they are not counted here.
//!
//! `<pi>/server/store.sqlite` holds session names and folders, but also
//! credentials. Tokscale never opens it, so rows carry no title or workspace.

use super::pi::{is_generated_id, PiMessage, PI_TOOLS_SUMMARIES_MODEL};
use super::utils::{open_readonly_sqlite_opt, sqlite_for_each_row_on};
use super::{BillingIdentityOrigin, SharedStr, UnifiedMessage};
use crate::provider_identity::inferred_provider_from_model;
use serde::Deserialize;
use std::path::Path;
use tracing::warn;

const CLIENT_ID: &str = "pi";

pub const PI_ROAM_STORE_FILENAME: &str = "store.sqlite";

/// Version Pi Roam stamps on the rows and records this parser reads.
const SUPPORTED_VERSION: i64 = 1;

/// The conversation every session starts with.
const MAIN_CONVERSATION: i64 = 1;

#[derive(Debug, Deserialize)]
struct PiRoamEntry {
    #[serde(default)]
    model: Vec<PiMessage>,
}

/// Whether a path in the Pi scan is a Pi Roam store rather than a JSONL transcript.
pub(crate) fn is_pi_roam_store(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == PI_ROAM_STORE_FILENAME)
}

/// Parse one Pi Roam session store.
pub fn parse_pi_roam_store(path: &Path) -> Vec<UnifiedMessage> {
    let Some(store_id) = path
        .parent()
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy())
    else {
        return Vec::new();
    };
    let Some(conn) = open_readonly_sqlite_opt(path) else {
        return Vec::new();
    };

    let mut messages = Vec::new();
    let mut unsupported = 0usize;
    // Pi Roam creates each table with the first write to it, so a new store may
    // lack them. That is an empty session, not a fault worth logging.
    sqlite_for_each_row_on(
        &conn,
        path,
        r#"
        SELECT e.id, e.conversation_id, c.owner_conversation_id, e.record,
               MAX(e."$v", e."record$v", c."$v")
        FROM "pi.harness.durable:entries" e
        JOIN "pi.harness.durable:conversations" c ON c.id = e.conversation_id
        ORDER BY e.id
        "#,
        None,
        &mut |row| {
            let entry_id: i64 = row.get(0)?;
            let conversation: i64 = row.get(1)?;
            let owner: i64 = row.get(2)?;
            let version: i64 = row.get(4)?;
            if version != SUPPORTED_VERSION {
                unsupported += 1;
                return Ok(());
            }
            // Borrowed: a record can carry megabytes of inline images.
            let Ok(entry) = serde_json::from_str::<PiRoamEntry>(row.get_ref(3)?.as_str()?) else {
                return Ok(());
            };
            for (index, message) in entry.model.iter().enumerate() {
                let Some(mut unified) =
                    unified_message(message, session_id(&store_id, conversation))
                else {
                    continue;
                };
                if owner != 0 {
                    unified.parent_session_id = Some(SharedStr::from(session_id(&store_id, owner)));
                }
                // Entry IDs start over in every store. The timestamp keeps the
                // new entries of a Pi restored from a backup apart from the
                // original's, while the entries both hold collapse.
                unified.dedup_key = Some(format!(
                    "pi-roam:{store_id}:{entry_id}:{index}:{}",
                    unified.timestamp
                ));
                messages.push(unified);
            }
            Ok(())
        },
    );
    if unsupported > 0 {
        warn!(
            db_path = %path.display(),
            unsupported,
            "Skipped Pi Roam entries of an unsupported version"
        );
    }
    messages
}

fn session_id(store_id: &str, conversation: i64) -> String {
    if conversation == MAIN_CONVERSATION {
        store_id.to_string()
    } else {
        format!("{store_id}-{conversation}")
    }
}

/// The usage one message bills: an assistant reply, or a tool result that
/// reports the usage of the call behind it, as in `sessions::pi`.
fn unified_message(message: &PiMessage, session_id: String) -> Option<UnifiedMessage> {
    let usage = message.usage.as_ref()?;
    // The start of the request. Without it the row has no day to count toward.
    let timestamp = message
        .timestamp
        .as_ref()
        .and_then(serde_json::Value::as_i64)
        .filter(|timestamp| *timestamp > 0)?;
    // Pi Roam names a provider a person configured by an opaque ID, which
    // identifies neither the vendor nor a price.
    let provider = message
        .provider
        .as_deref()
        .filter(|provider| !provider.trim().is_empty() && !is_generated_id(provider));
    let (model, provider_id) = match message.role.as_deref() {
        Some("assistant") => {
            let model = message.model.as_deref()?;
            let provider_id = provider
                .or_else(|| inferred_provider_from_model(model))
                .unwrap_or(CLIENT_ID);
            (model, provider_id)
        }
        Some("toolResult") => (PI_TOOLS_SUMMARIES_MODEL, CLIENT_ID),
        _ => return None,
    };

    let tokens = usage.to_operation_breakdown();
    // Pi Roam prices a reply with the rates of the provider that served it. A
    // zero for billed tokens usually means it had no rate, so estimate those.
    let reported_cost = usage
        .reported_cost()
        .filter(|cost| *cost > 0.0 || tokens.total() == 0);
    let mut unified = UnifiedMessage::new(
        CLIENT_ID,
        model,
        provider_id,
        session_id,
        timestamp,
        tokens,
        reported_cost.unwrap_or(0.0),
    )
    .with_billing(provider, BillingIdentityOrigin::ExplicitRecord);
    if reported_cost.is_some() {
        unified.mark_provider_reported_cost();
    }
    unified.duration_ms = message
        .duration_ms
        .as_ref()
        .and_then(serde_json::Value::as_i64)
        .filter(|duration| *duration > 0);
    Some(unified)
}
