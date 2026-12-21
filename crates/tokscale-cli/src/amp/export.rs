use anyhow::{Context, Result};
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use std::cell::Cell;
use std::fmt;
use std::io::{self, Cursor, Read};
use tokio::process::ChildStdout;
use tokio::sync::mpsc;
use tokscale_core::sessions::amp::{AmpMessage, AmpThread, AmpUsageEvent, AmpUsageLedger};

// Bound the fields deserialized into memory, not the discarded conversation.
const MAX_PROJECTED_INPUT_BYTES: usize = 16 * 1024 * 1024;
// Compact JSON records can grow much larger when decoded to structs.
const MAX_RETAINED_RECORDS: usize = 50_000;
// serde_json's IgnoredAny does not apply its normal recursion limit.
const MAX_JSON_DEPTH: usize = 128;

pub(super) async fn drain_export(
    mut stdout: ChildStdout,
    expected_id: String,
) -> io::Result<Result<Vec<u8>>> {
    use tokio::io::AsyncReadExt;

    let (tx, rx) = mpsc::channel(2);
    // The blocking parser owns only the channel. Dropping this drain on timeout
    // closes the pipe and wakes the parser instead of leaving a blocked reader.
    let parser = tokio::task::spawn_blocking(move || {
        project_export(
            ChunkReader {
                rx,
                chunk: Cursor::new(Vec::new()),
            },
            &expected_id,
        )
    });
    let mut chunk = [0; 8192];
    let mut tail = 0;
    let mut shape = JsonShape::default();
    let mut validation = Ok(());
    loop {
        let read = stdout.read(&mut chunk[tail..]).await?;
        if read == 0 {
            if tail != 0 {
                validation = Err(anyhow::anyhow!("thread export is not valid UTF-8"));
            }
            break;
        }
        // After a parse error, continue draining without buffering. The caller
        // can still report Amp's exit status and bounded stderr (e.g. auth errors).
        if tx.is_closed() || validation.is_err() {
            tail = 0;
            continue;
        }
        let total = tail + read;
        let complete = match std::str::from_utf8(&chunk[..total]) {
            Ok(_) => total,
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            Err(error) => {
                validation = Err(error).context("thread export is not valid UTF-8");
                tail = 0;
                continue;
            }
        };
        validation = shape.check(&chunk[..complete]);
        if validation.is_ok() && complete > 0 {
            let _ = tx.send(Some(chunk[..complete].to_vec())).await;
        }
        chunk.copy_within(complete..total, 0);
        tail = total - complete;
    }
    if validation.is_ok() {
        let _ = tx.send(None).await;
    }
    drop(tx);
    let projected = parser.await.map_err(io::Error::other)?;
    Ok(validation.and(projected))
}

#[derive(Default)]
enum StringState {
    #[default]
    Outside,
    Text,
    Escape,
    Hex {
        value: u16,
        digits: u8,
        low: bool,
    },
    LowSlash,
    LowU,
}

#[derive(Default)]
struct JsonShape {
    depth: usize,
    string: StringState,
}

impl JsonShape {
    // IgnoredAny checks JSON grammar, but not nesting depth or surrogate
    // pairing in discarded strings.
    fn check(&mut self, bytes: &[u8]) -> Result<()> {
        use StringState::*;

        for &byte in bytes {
            self.string = match self.string {
                Outside => match byte {
                    b'"' => Text,
                    b'{' | b'[' => {
                        self.depth += 1;
                        anyhow::ensure!(
                            self.depth <= MAX_JSON_DEPTH,
                            "thread export is nested too deeply"
                        );
                        Outside
                    }
                    b'}' | b']' => {
                        self.depth = self.depth.saturating_sub(1);
                        Outside
                    }
                    _ => Outside,
                },
                Text if byte == b'"' => Outside,
                Text if byte == b'\\' => Escape,
                Escape if byte == b'u' => Hex {
                    value: 0,
                    digits: 0,
                    low: false,
                },
                Text | Escape => Text,
                LowSlash if byte == b'\\' => LowU,
                LowU if byte == b'u' => Hex {
                    value: 0,
                    digits: 0,
                    low: true,
                },
                LowSlash | LowU => anyhow::bail!("unpaired surrogate in thread export JSON"),
                Hex { value, digits, low } => {
                    let digit = char::from(byte)
                        .to_digit(16)
                        .context("invalid Unicode escape in thread export JSON")?;
                    let value = (value << 4) | digit as u16;
                    if digits < 3 {
                        Hex {
                            value,
                            digits: digits + 1,
                            low,
                        }
                    } else {
                        match value {
                            0xD800..=0xDBFF if !low => LowSlash,
                            0xDC00..=0xDFFF if low => Text,
                            0xD800..=0xDFFF => {
                                anyhow::bail!("unpaired surrogate in thread export JSON")
                            }
                            _ if low => anyhow::bail!("unpaired surrogate in thread export JSON"),
                            _ => Text,
                        }
                    }
                }
            };
        }
        Ok(())
    }
}

struct ChunkReader {
    rx: mpsc::Receiver<Option<Vec<u8>>>,
    chunk: Cursor<Vec<u8>>,
}

impl Read for ChunkReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.chunk.position() as usize == self.chunk.get_ref().len() {
            match self.rx.blocking_recv() {
                Some(Some(chunk)) => self.chunk = Cursor::new(chunk),
                Some(None) => return Ok(0),
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Amp export drain closed",
                    ))
                }
            }
        }
        Read::read(&mut self.chunk, buf)
    }
}

#[derive(Default)]
struct Budget {
    bytes: Cell<usize>,
    skipping: Cell<bool>,
    limit: Cell<Option<Limit>>,
}

#[derive(Clone, Copy)]
enum Limit {
    InputBytes,
    Records,
}

impl Budget {
    fn sanitize_error(&self, error: serde_json::Error) -> anyhow::Error {
        use serde_json::error::Category;

        match self.limit.get() {
            Some(Limit::InputBytes) => return anyhow::anyhow!(
                "Amp thread usage projection exceeds its {MAX_PROJECTED_INPUT_BYTES} byte input budget"
            ),
            Some(Limit::Records) => return anyhow::anyhow!(
                "Amp thread usage projection exceeds {MAX_RETAINED_RECORDS} retained records of one kind"
            ),
            None => {}
        }
        // Serde's Display can include the contents of an unexpected string.
        let reason = match error.classify() {
            Category::Io => "input read failed",
            Category::Syntax => "invalid syntax",
            Category::Data => "unexpected field type or shape",
            Category::Eof => "unexpected end of input",
        };
        anyhow::anyhow!(
            "invalid Amp thread export JSON: {reason} at line {} column {}",
            error.line(),
            error.column()
        )
    }
}

struct BudgetedReader<'a, R> {
    reader: R,
    budget: &'a Budget,
}

impl<R: Read> Read for BudgetedReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.reader.read(buf)?;
        if self.budget.skipping.get() {
            return Ok(read);
        }
        let used = self.budget.bytes.get();
        if read > MAX_PROJECTED_INPUT_BYTES - used {
            self.budget.limit.set(Some(Limit::InputBytes));
            return Err(io::Error::other("Amp export input budget exhausted"));
        }
        self.budget.bytes.set(used + read);
        Ok(read)
    }
}

#[derive(Clone, Copy)]
struct Projection<'a>(&'a Budget);

impl Projection<'_> {
    fn skip<'de, M: MapAccess<'de>>(self, map: &mut M) -> Result<(), M::Error> {
        // Only IgnoredAny can consume bytes outside the budget: it validates
        // the JSON value without allocating its strings or collection items.
        self.0.skipping.set(true);
        let result = map.next_value::<IgnoredAny>();
        self.0.skipping.set(false);
        result.map(drop)
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "camelCase")]
enum ThreadField {
    Id,
    Created,
    UsageLedger,
    Messages,
    #[serde(other)]
    Other,
}

impl<'de> Visitor<'de> for Projection<'_> {
    type Value = AmpThread;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an Amp thread object")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut thread = AmpThread {
            id: None,
            created: None,
            usage_ledger: None,
            messages: None,
        };
        while let Some(key) = map.next_key()? {
            match key {
                ThreadField::Id => thread.id = map.next_value()?,
                ThreadField::Created => thread.created = map.next_value()?,
                ThreadField::UsageLedger => {
                    thread.usage_ledger = map.next_value_seed(Ledger(self))?
                }
                ThreadField::Messages => {
                    thread.messages = map.next_value_seed(Records {
                        projection: self,
                        seed: Message(self),
                        useful: |msg: &AmpMessage| {
                            msg.role.as_deref() == Some("assistant")
                                && msg
                                    .usage
                                    .as_ref()
                                    .is_some_and(|usage| usage.model.is_some())
                        },
                    })?;
                }
                ThreadField::Other => self.skip(&mut map)?,
            }
        }
        Ok(thread)
    }
}

struct Records<'a, S, T> {
    projection: Projection<'a>,
    seed: S,
    useful: fn(&T) -> bool,
}

impl<'de, S: DeserializeSeed<'de, Value = T> + Copy, T> DeserializeSeed<'de> for Records<'_, S, T> {
    type Value = Option<Vec<T>>;

    fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_option(self)
    }
}

impl<'de, S: DeserializeSeed<'de, Value = T> + Copy, T> Visitor<'de> for Records<'_, S, T> {
    type Value = Option<Vec<T>>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an array of Amp usage records")
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_some<D: serde::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_seq(self)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut retained = Vec::new();
        while let Some(record) = seq.next_element_seed(self.seed)? {
            if !(self.useful)(&record) {
                continue;
            }
            if retained.len() == MAX_RETAINED_RECORDS {
                self.projection.0.limit.set(Some(Limit::Records));
                return Err(serde::de::Error::custom("too many Amp usage records"));
            }
            retained.push(record);
        }
        Ok(Some(retained))
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "camelCase")]
enum LedgerField {
    Events,
    #[serde(other)]
    Other,
}

struct Ledger<'a>(Projection<'a>);

impl<'de> DeserializeSeed<'de> for Ledger<'_> {
    type Value = Option<AmpUsageLedger>;

    fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_option(self)
    }
}

impl<'de> Visitor<'de> for Ledger<'_> {
    type Value = Option<AmpUsageLedger>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an Amp usage ledger object")
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_some<D: serde::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_map(self)
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut events = None;
        while let Some(key) = map.next_key()? {
            match key {
                LedgerField::Events => {
                    events = map.next_value_seed(Records {
                        projection: self.0,
                        seed: Event,
                        useful: |event: &AmpUsageEvent| event.model.is_some(),
                    })?;
                }
                LedgerField::Other => self.0.skip(&mut map)?,
            }
        }
        Ok(Some(AmpUsageLedger { events }))
    }
}

#[derive(Clone, Copy)]
struct Event;

impl<'de> DeserializeSeed<'de> for Event {
    type Value = AmpUsageEvent;

    fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        AmpUsageEvent::deserialize(de)
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "camelCase")]
enum MessageField {
    Role,
    MessageId,
    Usage,
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy)]
struct Message<'a>(Projection<'a>);

impl<'de> DeserializeSeed<'de> for Message<'_> {
    type Value = AmpMessage;

    fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Message<'_> {
    type Value = AmpMessage;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an Amp message object")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut message = AmpMessage {
            role: None,
            message_id: None,
            usage: None,
        };
        while let Some(key) = map.next_key()? {
            match key {
                MessageField::Role => message.role = map.next_value()?,
                MessageField::MessageId => message.message_id = map.next_value()?,
                MessageField::Usage => message.usage = map.next_value()?,
                MessageField::Other => self.0.skip(&mut map)?,
            }
        }
        Ok(message)
    }
}

pub(super) fn project_export(reader: impl Read, expected_id: &str) -> Result<Vec<u8>> {
    use serde::de::Deserializer;

    let budget = Budget::default();
    let reader = BudgetedReader {
        reader,
        budget: &budget,
    };
    let mut de = serde_json::Deserializer::from_reader(reader);
    let thread = de
        .deserialize_map(Projection(&budget))
        .map_err(|error| budget.sanitize_error(error))?;
    de.end().map_err(|error| budget.sanitize_error(error))?;
    anyhow::ensure!(
        thread.id.as_deref() == Some(expected_id),
        "thread export has unexpected id"
    );
    Ok(serde_json::to_vec(&thread)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_oversized_strings_at_map_and_array_boundaries() {
        for prefix in [
            &b"\""[..],
            br#"{"id":"T-test","messages":""#,
            br#"{"id":"T-test","messages":[""#,
            br#"{"id":"T-test","usageLedger":""#,
            br#"{"id":"T-test","usageLedger":{"events":""#,
        ] {
            let input = prefix
                .chain(io::repeat(b'x').take((MAX_PROJECTED_INPUT_BYTES + 1) as u64))
                .chain(b"\"".as_slice());
            let error = project_export(input, "T-test").unwrap_err();
            let error = format!("{error:#}");
            assert!(error.contains("input budget"), "{error}");
            assert!(!error.contains("xxx"));
        }
    }

    #[test]
    fn ignores_empty_records_without_spending_the_retained_record_limit() {
        let skipped = "{},".repeat(MAX_RETAINED_RECORDS + 1);
        let export = format!(
            r#"{{"id":"T-test","messages":[{skipped}{{"role":"assistant","usage":{{"model":"sample"}}}}],"usageLedger":{{"events":[{skipped}{{"model":"sample"}}]}}}}"#,
        );
        let projected = project_export(export.as_bytes(), "T-test").unwrap();
        let projected: AmpThread = serde_json::from_slice(&projected).unwrap();
        assert_eq!(projected.messages.unwrap().len(), 1);
        assert_eq!(projected.usage_ledger.unwrap().events.unwrap().len(), 1);
    }

    #[test]
    fn caps_retained_messages_and_ledger_events() {
        for (start, record, end) in [
            (
                r#"{"id":"T-test","messages":["#,
                r#"{"role":"assistant","usage":{"model":"sample"}}"#,
                "]}",
            ),
            (
                r#"{"id":"T-test","usageLedger":{"events":["#,
                r#"{"model":"sample"}"#,
                "]}}",
            ),
        ] {
            let repeated = format!("{record},").repeat(MAX_RETAINED_RECORDS);
            let at_limit = format!("{start}{repeated}");
            let at_limit = format!("{}{end}", at_limit.strip_suffix(',').unwrap());
            assert!(project_export(at_limit.as_bytes(), "T-test").is_ok());
            let over_limit = format!("{start}{repeated}{record}{end}");
            let error = project_export(over_limit.as_bytes(), "T-test").unwrap_err();
            assert!(error.to_string().contains("retained records"), "{error}");
        }
    }
}
