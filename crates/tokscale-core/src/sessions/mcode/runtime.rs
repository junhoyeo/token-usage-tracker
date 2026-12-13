//! The v2 runtime stores a session across several files. Only the active
//! history's parent links define membership. Directory listings and the SQLite
//! projection can contain both stale and incomplete generations.

use crate::sessions::{BillingIdentityOrigin, UnifiedMessage};
use crate::TokenBreakdown;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use walkdir::WalkDir;

const MAX_ROW: u64 = 32 * 1024 * 1024;
const MAX_GENERATION: u64 = 1024;
const KEY: &str = "mcode:";

pub(crate) fn is_manifest(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == "manifest.json")
}

pub(crate) fn manifests(root: &Path) -> Vec<PathBuf> {
    // YYYY/MM/DD/<time>-session_<id>/manifest.json. Do not descend into
    // session workspaces or follow links into unrelated stores.
    let mut paths: Vec<_> = WalkDir::new(root)
        .follow_root_links(false)
        .max_depth(5)
        .into_iter()
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            match entry.depth() {
                0 => true,
                1..=3 => {
                    name.len() == if entry.depth() == 1 { 4 } else { 2 }
                        && name.bytes().all(|b| b.is_ascii_digit())
                }
                4 => name.contains("-session_"),
                _ => is_manifest(entry.path()),
            }
        })
        .filter_map(Result::ok)
        .filter(|entry| entry.depth() == 5 && entry.file_type().is_file())
        .map(|entry| entry.into_path())
        .collect();
    paths.sort();
    paths
}

fn stamp(path: &Path) -> Option<(u64, SystemTime)> {
    let meta = path.symlink_metadata().ok()?;
    meta.is_file()
        .then_some((meta.len(), meta.modified().ok()?))
}

fn read_json(path: &Path, limit: u64) -> Option<Value> {
    if stamp(path)?.0 > limit {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > limit {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn text<'a>(row: &'a Value, field: &str) -> Option<&'a str> {
    row.get(field)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

struct Parent {
    generation: u64,
    file: String,
    revision: String,
}

// An absent marker is valid only for generation zero. An invalid marker must
// never be mistaken for a fresh, uncompacted session.
fn parent(row: &Value, expected: Option<u64>) -> Option<Option<Parent>> {
    let marker = if let Some(marker) = row.get("history_artifact") {
        if marker["schemaVersion"] != 1
            || !matches!(
                marker["producedBy"].as_str(),
                Some("llm_checkpoint" | "tool_archive" | "tool_trim")
            )
        {
            return None;
        }
        marker
    } else if let Some(marker) = row["message"].get("archonCompaction") {
        if row["message"]["role"] != "user" {
            return None;
        }
        if marker["schemaVersion"] == 1 && marker["summary"].is_string() {
            return (expected.unwrap_or(0) == 0).then_some(None);
        }
        if marker["schemaVersion"] != 2 {
            return None;
        }
        marker
    } else {
        return (expected.unwrap_or(0) == 0).then_some(None);
    };
    let current = marker["generation"].as_u64()?;
    let link = &marker["parentSnapshot"];
    let generation = link["generation"].as_u64()?;
    let id = link["compactionId"].as_str()?;
    let revision = text(link, "revision")?;
    if current > MAX_GENERATION
        || current.checked_sub(1)? != generation
        || expected.is_some_and(|n| n != current)
        || !id.as_bytes().first()?.is_ascii_alphanumeric()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        || revision.len() != 71
        || !revision
            .strip_prefix("sha256:")?
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    Some(Some(Parent {
        generation,
        file: format!("g{generation:012}--{id}.jsonl"),
        revision: revision.to_owned(),
    }))
}

enum HistoryRow {
    Record(Value),
    Oversized,
    End,
}

fn row(reader: &mut impl BufRead, bytes: &mut Vec<u8>, limit: u64) -> Option<HistoryRow> {
    loop {
        bytes.clear();
        let n = reader
            .by_ref()
            .take(limit + 1)
            .read_until(b'\n', bytes)
            .ok()?;
        if n == 0 {
            return Some(HistoryRow::End);
        }
        if n as u64 > limit {
            // The extra byte can be the newline itself. In that case the
            // next unread byte already belongs to the following record.
            if bytes.last() != Some(&b'\n') {
                reader.skip_until(b'\n').ok()?;
            }
            return Some(HistoryRow::Oversized);
        }
        if !bytes.iter().all(u8::is_ascii_whitespace) {
            return serde_json::from_slice(bytes).ok().map(HistoryRow::Record);
        }
    }
}

// The same chain traversal feeds the cache and the parser. Warm lookups read
// only the first row of each artifact. On a full read, validate parent revisions
// over the canonical record array, independent of JSONL spacing and key order.
fn history(
    manifest: &Path,
    mut output: Option<&mut Vec<UnifiedMessage>>,
) -> Option<Vec<(String, PathBuf)>> {
    let root = manifest.parent()?;
    let initial = stamp(manifest)?;
    let meta = read_json(manifest, 1024 * 1024)?;
    if meta["schemaVersion"] != 1
        || meta["source"] != "local-runtime"
        || meta["layout"] != "v2-final-dated-session"
    {
        return None;
    }
    let session = text(&meta, "sessionId")?;
    let active = root.join("messages.jsonl");
    if let Err(err) = active.symlink_metadata() {
        if err.kind() != std::io::ErrorKind::NotFound {
            return None;
        }
        let legacy = root.join("snapshot.json");
        let before = stamp(&legacy)?;
        if let Some(out) = output {
            parse_legacy(&legacy, session, out)?;
            if stamp(&legacy)? != before
                || !matches!(active.symlink_metadata(), Err(e) if e.kind()==std::io::ErrorKind::NotFound)
                || stamp(manifest)? != initial
            {
                return None;
            }
        }
        return Some(vec![("snapshot.json".into(), legacy)]);
    }
    let mut chain = Vec::new();
    let mut path = active;
    let mut expected: Option<Parent> = None;
    let mut stamps = Vec::new();
    let mut bytes = Vec::new();
    loop {
        stamps.push(stamp(&path)?);
        let mut reader = BufReader::new(File::open(&path).ok()?);
        let mut record = row(&mut reader, &mut bytes, MAX_ROW)?;
        // Only the first record can link a parent. If it is unreadable,
        // neither the cache nor the parser can assume generation zero.
        let HistoryRow::Record(first_row) = &record else {
            return None;
        };
        let next = parent(first_row, expected.as_ref().map(|p| p.generation))?;
        if let Some(out) = output.as_deref_mut() {
            let mut digest = Sha256::new();
            digest.update(b"[");
            let mut first = true;
            loop {
                let mut item = match record {
                    HistoryRow::Record(item) => item,
                    HistoryRow::End => break,
                    HistoryRow::Oversized if expected.is_none() => {
                        record = row(&mut reader, &mut bytes, MAX_ROW)?;
                        continue;
                    }
                    // Snapshot revisions cover every record, including
                    // oversized rows. Never verify a partial snapshot.
                    HistoryRow::Oversized => return None,
                };
                if expected.is_some() {
                    if !first {
                        digest.update(b",");
                    }
                    item.sort_all_objects();
                    serde_json::to_writer(&mut digest, &item).ok()?;
                }
                let id = text(&item, "message_id")?;
                if !(id.starts_with("msg-") && id.len() > 4
                    || id.bytes().all(|b| b.is_ascii_digit()))
                {
                    return None;
                }
                let turn = text(&item, "turn_id")?;
                if let Some(call) = usage(session, turn, id, &item["message"]) {
                    out.push(call);
                }
                first = false;
                record = row(&mut reader, &mut bytes, MAX_ROW)?;
            }
            if let Some(link) = &expected {
                digest.update(b"]");
                if format!("sha256:{:x}", digest.finalize()) != link.revision {
                    return None;
                }
            }
        }
        chain.push((path.file_name()?.to_str()?.to_owned(), path));
        let Some(link) = next else { break };
        let dir = root.join("snapshots");
        if !dir.symlink_metadata().ok()?.is_dir() {
            return None;
        }
        path = dir.join(&link.file);
        expected = Some(link);
    }
    if output.is_some()
        && (stamp(manifest)? != initial
            || chain
                .iter()
                .zip(stamps)
                .any(|((_, p), s)| stamp(p) != Some(s)))
    {
        return None;
    }
    Some(chain)
}

pub(crate) fn related_files(manifest: &Path) -> Option<Vec<(String, PathBuf)>> {
    history(manifest, None)
}

pub(crate) fn parse_session(manifest: &Path) -> Option<Vec<UnifiedMessage>> {
    let mut messages = Vec::new();
    history(manifest, Some(&mut messages))?;
    Some(messages)
}

fn parse_legacy(path: &Path, session: &str, out: &mut Vec<UnifiedMessage>) -> Option<()> {
    let snapshot = read_json(path, MAX_ROW)?;
    if snapshot["schemaVersion"] != 1
        || snapshot["sessionId"] != session
        || snapshot["deleted"] != false
        || snapshot["watermark"]["sessionId"] != session
    {
        return None;
    }
    for (index, message) in snapshot["piHistory"].as_array()?.iter().enumerate() {
        let turn = text(message, "turn_id")
            .or_else(|| text(message, "turnId"))
            .unwrap_or_default();
        let fallback = format!("legacy-{index}");
        let id = ["msg_id", "id", "messageId", "responseId"]
            .into_iter()
            .find_map(|k| text(message, k))
            .unwrap_or(&fallback);
        if let Some(call) = usage(session, turn, id, message) {
            out.push(call);
        }
    }
    Some(())
}

fn usage(session: &str, turn: &str, id: &str, message: &Value) -> Option<UnifiedMessage> {
    if message["role"] != "assistant" {
        return None;
    }
    let model = text(message, "model")?;
    let provider = text(message, "provider")?;
    let timestamp = message["timestamp"].as_i64()?;
    if timestamp <= 0 || chrono::DateTime::from_timestamp_millis(timestamp).is_none() {
        return None;
    }
    let raw = message.get("usage")?;
    let count = |key: &str| match raw.get(key) {
        None => Some(0),
        Some(n) => n.as_i64().filter(|v| *v >= 0),
    };
    let tokens = TokenBreakdown {
        input: count("input")?,
        output: count("output")?,
        cache_read: count("cacheRead")?,
        cache_write: count("cacheWrite")?,
        ..Default::default()
    };
    if tokens.total() == 0 {
        return None;
    }
    // Keep identity across warm cache hits. A JSON tuple admits opaque IDs
    // containing separators and keeps numeric IDs scoped to their session.
    let identity = key(session, turn, Identity::Call(id.to_owned()));
    Some(
        UnifiedMessage::new_with_dedup(
            "mcode",
            model,
            provider,
            session,
            timestamp,
            tokens,
            0.0,
            Some(identity),
        )
        .with_billing(Some(provider), BillingIdentityOrigin::ExplicitRecord),
    )
}

// Both variants are cached before reconciliation. The capture index and four
// buckets preserve the existing copy-deduplication policy for legacy streams.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) enum Identity {
    Capture(usize, [i64; 4]),
    Call(String),
}

pub(super) fn key(session: &str, turn: &str, id: Identity) -> String {
    // This tuple contains only strings and integers.
    format!(
        "{KEY}{}",
        serde_json::to_string(&(session, turn, id)).expect("serializable mcode identity")
    )
}

#[derive(Default)]
struct Turn {
    captures: Vec<UnifiedMessage>,
    calls: Vec<(String, UnifiedMessage)>,
}

fn total<'a>(messages: impl Iterator<Item = &'a UnifiedMessage>) -> TokenBreakdown {
    messages.fold(TokenBreakdown::default(), |mut total, message| {
        total += &message.tokens;
        total
    })
}

impl Turn {
    fn matches_captures(&self) -> bool {
        let native = total(self.calls.iter().map(|(_, m)| m));
        if total(self.captures.iter()) == native {
            return true;
        }
        // A flat capture can coexist with the envelope for the same turn.
        // Accept that pair only if the aggregate and the remaining per-call
        // records independently account for all four native buckets.
        let Some(aggregate) = self
            .captures
            .iter()
            .position(|m| m.is_turn_start && m.tokens == native)
        else {
            return false;
        };
        let other = self
            .captures
            .iter()
            .enumerate()
            .filter_map(|(index, m)| (index != aggregate).then_some(m));
        other.clone().filter(|m| m.is_turn_start).count() == 1 && total(other) == native
    }
}

pub(crate) fn reconcile(messages: Vec<UnifiedMessage>) -> Vec<UnifiedMessage> {
    if messages
        .iter()
        .all(|m| m.agent.as_deref() == Some("headless"))
    {
        return messages;
    }

    let mut turns = HashMap::<(String, String), Turn>::new();
    let mut captured_sessions = HashSet::new();
    for message in messages {
        let Some((session, turn, id)) = message
            .dedup_key
            .as_deref()
            .and_then(|k| k.strip_prefix(KEY))
            .and_then(|k| serde_json::from_str::<(String, String, Identity)>(k).ok())
            .filter(|(session, _, _)| session == message.session_id.as_str())
        else {
            continue;
        };
        match id {
            Identity::Capture(..) => {
                captured_sessions.insert(session.clone());
                turns
                    .entry((session, turn))
                    .or_default()
                    .captures
                    .push(message);
            }
            Identity::Call(id) => turns
                .entry((session, turn))
                .or_default()
                .calls
                .push((id, message)),
        }
    }

    // A fork can contain copies of the original calls. Give a proven wrapped
    // turn first claim, then choose a stable owner independent of scan order.
    let mut groups: Vec<_> = turns.into_iter().collect();
    groups.sort_by(|(a, x), (b, y)| {
        x.captures
            .is_empty()
            .cmp(&y.captures.is_empty())
            .then_with(|| a.cmp(b))
    });
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for ((session, turn), mut group) in groups {
        // Legacy histories sometimes lack turn IDs. A capture anywhere in
        // that session makes it unsafe to add the unjoinable legacy rows.
        if turn.is_empty() && captured_sessions.contains(&session) {
            continue;
        }
        group.calls.retain(|(id, m)| {
            // Numeric message IDs are local counters, unlike msg-* IDs.
            let scope = (!id.starts_with("msg-")).then(|| session.clone());
            seen.insert((scope, id.clone(), m.timestamp))
        });
        let wrapped = !group.captures.is_empty();
        if wrapped && !group.matches_captures() {
            // A partial history or mismatched counters must not inflate a
            // complete capture. Never compare just the combined token count.
            result.extend(group.captures);
            continue;
        }
        group.calls.sort_by_key(|(_, m)| m.timestamp);
        for (index, (_, mut message)) in group.calls.into_iter().enumerate() {
            message.is_turn_start = index == 0 && !turn.is_empty();
            if wrapped {
                message.agent = Some("headless".into());
            }
            result.push(message);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcode_oversized_row_drains_exactly_one_record() {
        for oversized in ["1234\n", "1234567890\n", "1234567890\r\n", "1234567890"] {
            let input = if oversized.ends_with('\n') {
                format!("{oversized}42\n")
            } else {
                oversized.to_owned()
            };
            let mut reader = BufReader::with_capacity(2, input.as_bytes());
            let mut buf = Vec::new();
            assert!(matches!(
                row(&mut reader, &mut buf, 4),
                Some(HistoryRow::Oversized)
            ));
            assert_eq!(buf.len(), 5);
            if oversized.ends_with('\n') {
                assert!(matches!(
                    row(&mut reader, &mut buf, 4),
                    Some(HistoryRow::Record(n)) if n == 42
                ));
            }
            assert!(matches!(
                row(&mut reader, &mut buf, 4),
                Some(HistoryRow::End)
            ));
        }
    }
}
