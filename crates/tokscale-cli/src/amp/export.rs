use anyhow::{Context, Result};
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use std::cell::Cell;
use std::fmt;
use std::io::{self, Cursor, Read};
use tokio::io::AsyncReadExt;
use tokio::process::ChildStdout;
use tokio::sync::mpsc;
use tokscale_core::sessions::amp::{AmpMessage, AmpThread};

// Bound the fields deserialized into memory, not the discarded conversation.
const MAX_PROJECTED_INPUT_BYTES: usize = 16 * 1024 * 1024;
// serde_json's IgnoredAny does not apply its normal recursion limit.
const MAX_JSON_DEPTH: usize = 128;

pub(super) async fn drain_export(
    mut stdout: ChildStdout,
    expected_id: String,
) -> io::Result<Result<Vec<u8>>> {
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
    used: Cell<usize>,
    keep: Cell<bool>,
}

struct BudgetedReader<'a, R> {
    reader: R,
    budget: &'a Budget,
}

impl<R: Read> Read for BudgetedReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.budget.keep.get() {
            return self.reader.read(buf);
        }
        let used = self.budget.used.get();
        let read = self.reader.read(buf)?;
        if read > MAX_PROJECTED_INPUT_BYTES - used {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Amp thread usage projection exceeds its {MAX_PROJECTED_INPUT_BYTES} byte input budget"),
            ));
        }
        self.budget.used.set(used + read);
        Ok(read)
    }
}

#[derive(Clone, Copy)]
struct Projection<'a>(&'a Budget);

impl Projection<'_> {
    fn keep<T>(self, read: impl FnOnce() -> T) -> T {
        self.0.keep.set(true);
        let value = read();
        self.0.keep.set(false);
        value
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
        while let Some(key) = self.keep(|| map.next_key())? {
            match key {
                ThreadField::Id => thread.id = self.keep(|| map.next_value())?,
                ThreadField::Created => thread.created = self.keep(|| map.next_value())?,
                ThreadField::UsageLedger => thread.usage_ledger = self.keep(|| map.next_value())?,
                ThreadField::Messages => thread.messages = map.next_value_seed(Messages(self))?,
                ThreadField::Other => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(thread)
    }
}

#[derive(Clone, Copy)]
struct Messages<'a>(Projection<'a>);

impl<'de> DeserializeSeed<'de> for Messages<'_> {
    type Value = Option<Vec<AmpMessage>>;

    fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_option(self)
    }
}

impl<'de> Visitor<'de> for Messages<'_> {
    type Value = Option<Vec<AmpMessage>>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an array of Amp messages")
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_some<D: serde::Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        de.deserialize_seq(self)
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Self::Value, S::Error> {
        let mut messages = Vec::new();
        while let Some(message) = seq.next_element_seed(Message(self.0))? {
            if message.usage.is_some() {
                messages.push(message);
            }
        }
        Ok(Some(messages))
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
        while let Some(key) = self.0.keep(|| map.next_key())? {
            match key {
                MessageField::Role => message.role = self.0.keep(|| map.next_value())?,
                MessageField::MessageId => message.message_id = self.0.keep(|| map.next_value())?,
                MessageField::Usage => message.usage = self.0.keep(|| map.next_value())?,
                MessageField::Other => {
                    map.next_value::<IgnoredAny>()?;
                }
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
        .context("invalid Amp thread export JSON")?;
    de.end().context("invalid Amp thread export JSON")?;
    anyhow::ensure!(
        thread.id.as_deref() == Some(expected_id),
        "thread export has unexpected id"
    );
    Ok(serde_json::to_vec(&thread)?)
}
