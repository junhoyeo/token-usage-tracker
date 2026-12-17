use super::{
    finish_turns, transcript_turn, TranscriptTurn, MAX_TRANSCRIPT_BYTES, MAX_TURNS_PER_SESSION,
    SAMPLE_WINDOW_BYTES,
};
use serde_json::Value;
use std::fs::File;
use std::io::{self, BufRead, Read, Seek, SeekFrom};
use std::path::Path;

const SAMPLE_WINDOWS: u64 = 8;
const MAX_RECORD_BYTES: u64 = SAMPLE_WINDOW_BYTES * SAMPLE_WINDOWS;
const UTF8_BOM: &[u8] = "\u{feff}".as_bytes();

pub(super) struct RecordRead {
    pub len: u64,
    pub delimited: bool,
}

/// Consume a whole physical line; discard bytes past the record cap but
/// continue to its real delimiter. An empty buffer with nonzero length is
/// an oversized record, not EOF.
pub(super) fn read_transcript_record(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
) -> io::Result<RecordRead> {
    line.clear();
    let mut len = 0;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(RecordRead {
                len,
                delimited: false,
            });
        }
        let newline = available.iter().position(|&byte| byte == b'\n');
        let take = newline.map_or(available.len(), |i| i + 1);
        len += take as u64;
        if len <= MAX_RECORD_BYTES {
            let needed = len as usize;
            if line.capacity() < needed {
                line.reserve_exact(needed.next_power_of_two() - line.len());
            }
            line.extend_from_slice(&available[..take]);
        } else {
            line.clear();
        }
        reader.consume(take);
        if newline.is_some() {
            return Ok(RecordRead {
                len,
                delimited: true,
            });
        }
    }
}

/// Read a bounded amount from the head, middle and tail of the requested
/// range. A cold oversized snapshot estimates the split across its observed
/// complete replies. Replies between windows or larger than a window may be
/// missed. Sampled calls get equal read weights because context cannot be
/// reconstructed across gaps. Output weights still follow reply size.
pub(super) fn sample_transcript_turns(
    jsonl: &Path,
    start: u64,
    end: u64,
) -> Option<(Vec<TranscriptTurn>, u64)> {
    let length = end.saturating_sub(start);
    if length == 0 {
        return Some((Vec::new(), start));
    }
    let mut file = File::open(jsonl).ok()?;
    let (windows, window_len) = if length <= MAX_RECORD_BYTES {
        (1, length)
    } else {
        (SAMPLE_WINDOWS, SAMPLE_WINDOW_BYTES)
    };
    let mut bytes = vec![0; window_len as usize + 1];
    let mut turns = Vec::new();
    let mut complete_offset = start;

    for window in 0..windows {
        let span = (length - window_len) as u128;
        let offset = start + (span * window as u128 / (windows - 1).max(1) as u128) as u64;
        let preceding = usize::from(offset > 0);
        let sample = &mut bytes[..window_len as usize + preceding];
        file.seek(SeekFrom::Start(offset - preceding as u64)).ok()?;
        file.read_exact(sample).ok()?;
        let mut lines = sample[preceding..].split_inclusive(|&byte| byte == b'\n');
        let mut line_start = offset;
        if preceding == 1 && sample[0] != b'\n' {
            // A window can start mid-record, or just after an already paid
            // EOF record whose newline arrived later. Neither is a new reply.
            if let Some(fragment) = lines.next() {
                line_start += fragment.len() as u64;
                if fragment.ends_with(b"\n") {
                    complete_offset = line_start;
                }
            }
        }
        for line in lines {
            let line_end = line_start + line.len() as u64;
            let delimited = line.ends_with(b"\n");
            if !delimited && line_end != end {
                break;
            }
            let raw = String::from_utf8_lossy(line.strip_prefix(UTF8_BOM).unwrap_or(line));
            let line = raw.trim();
            let record = if !delimited {
                serde_json::from_str::<Value>(&raw).ok()
            } else if line.starts_with('{') {
                serde_json::from_str::<Value>(line).ok()
            } else {
                None
            };
            // An unterminated line counts only at the snapshot EOF, and only
            // when its entire JSON value is present. Never commit a window edge.
            if delimited || record.is_some() {
                complete_offset = line_end;
            }
            line_start = line_end;
            if let Some(record) = record {
                if record
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.starts_with("repl-tool-call:"))
                {
                    continue;
                }
                turns.extend(transcript_turn(&record, 1, line.len() as u128));
            }
        }
    }
    Some((finish_turns(turns, MAX_TURNS_PER_SESSION), complete_offset))
}

/// Recover the boundary of a v10 full-read snapshot at its old EOF, not the
/// live EOF. In particular, a newline appended afterward cannot make the
/// old partial line look paid. Search backward in chunks without treating a
/// window edge as a record boundary; the old snapshot was at most 128 MiB.
pub(super) fn last_record_boundary(jsonl: &Path, size: u64) -> Option<u64> {
    if size > MAX_TRANSCRIPT_BYTES {
        return None;
    }
    if size == 0 {
        return Some(0);
    }
    let mut file = File::open(jsonl).ok()?;
    file.seek(SeekFrom::Start(size - 1)).ok()?;
    let mut last = [0];
    file.read_exact(&mut last).ok()?;
    if last[0] == b'\n' {
        return Some(size);
    }

    let mut end = size;
    let mut bytes = Vec::new();
    loop {
        let start = end.saturating_sub(SAMPLE_WINDOW_BYTES);
        bytes.resize((end - start) as usize, 0);
        file.seek(SeekFrom::Start(start)).ok()?;
        file.read_exact(&mut bytes).ok()?;
        let newline = bytes.iter().rposition(|&byte| byte == b'\n');
        if newline.is_some() || start == 0 {
            let tail_start = newline.map_or(0, |index| index + 1);
            let boundary = start + tail_start as u64;
            if size - boundary > MAX_RECORD_BYTES {
                return Some(boundary);
            }
            let tail = if end == size {
                &bytes[tail_start..]
            } else {
                bytes.resize((size - boundary) as usize, 0);
                file.seek(SeekFrom::Start(boundary)).ok()?;
                file.read_exact(&mut bytes).ok()?;
                &bytes
            };
            let valid = serde_json::from_str::<Value>(&String::from_utf8_lossy(if boundary == 0 {
                tail.strip_prefix(UTF8_BOM).unwrap_or(tail)
            } else {
                tail
            }))
            .is_ok();
            return Some(if valid { size } else { boundary });
        }
        end = start;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn droid_large_record_does_not_advance_at_unvalidated_eof() {
        let mut transcript = tempfile::NamedTempFile::new().unwrap();
        writeln!(transcript, "{{}}").unwrap();
        let previous_end = transcript.as_file().metadata().unwrap().len();
        write!(transcript, r#"{{"content":""#).unwrap();
        transcript
            .write_all(&vec![b'x'; (SAMPLE_WINDOW_BYTES * SAMPLE_WINDOWS) as usize])
            .unwrap();
        write!(transcript, r#""}}"#).unwrap();
        let unvalidated_eof = transcript.as_file().metadata().unwrap().len();
        writeln!(transcript).unwrap();
        let delimited_end = transcript.as_file().metadata().unwrap().len();

        for (size, expected) in [
            (unvalidated_eof, previous_end),
            (delimited_end, delimited_end),
        ] {
            assert_eq!(
                last_record_boundary(transcript.path(), size),
                Some(expected)
            );
            let (_, actual) = super::super::transcript_turns_bounded(
                transcript.path(),
                MAX_TRANSCRIPT_BYTES,
                MAX_TURNS_PER_SESSION,
                Some(size),
            )
            .unwrap();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn long_unterminated_record_never_sets_a_guessed_checkpoint() {
        let mut transcript = tempfile::NamedTempFile::new().unwrap();
        writeln!(transcript, r#"{{"type":"session_start"}}"#).unwrap();
        let previous_end = transcript.as_file().metadata().unwrap().len();
        write!(transcript, r#"{{"type":"message","message":{{"content":""#).unwrap();
        transcript
            .write_all(&vec![b'x'; SAMPLE_WINDOW_BYTES as usize])
            .unwrap();
        let partial_end = transcript.as_file().metadata().unwrap().len();
        write!(transcript, r#""}}}}"#).unwrap();
        let complete_end = transcript.as_file().metadata().unwrap().len();
        writeln!(transcript).unwrap();

        // Later bytes (including a newline) must not leak into the old snapshot.
        for (end, expected_end) in [(partial_end, previous_end), (complete_end, complete_end)] {
            assert_eq!(
                last_record_boundary(transcript.path(), end),
                Some(expected_end)
            );
            let (_, boundary) = super::super::transcript_turns_bounded(
                transcript.path(),
                MAX_TRANSCRIPT_BYTES,
                MAX_TURNS_PER_SESSION,
                Some(end),
            )
            .unwrap();
            assert_eq!(boundary, expected_end);
        }
    }
}
