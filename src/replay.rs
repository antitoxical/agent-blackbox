use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader as SyncReader},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::io::BufReader;

use crate::{
    fixture,
    protocol::{self, Id},
    recording::{Correlator, Direction, Entry},
};

const MAX_RECORDING: u64 = 64 * 1024 * 1024;

pub fn load(path: &Path) -> Result<Vec<Entry>> {
    let file = File::open(path).context("cannot open local recording")?;
    ensure!(
        file.metadata()?.is_file(),
        "recording must be a regular file"
    );
    ensure!(
        file.metadata()?.len() <= MAX_RECORDING,
        "recording exceeds 64 MiB limit"
    );
    let mut entries: Vec<Entry> = Vec::new();
    let mut correlation = Correlator::default();
    let mut total = 0;
    let mut reader = SyncReader::new(file);
    let mut index = 0;
    loop {
        let mut line = Vec::new();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        ensure!(line.last() == Some(&b'\n'), "unterminated recording entry");
        total += line.len();
        ensure!(
            total as u64 <= MAX_RECORDING,
            "recording exceeds 64 MiB limit"
        );
        ensure!(
            line.len() <= protocol::MAX_FRAME * 2,
            "recording entry too large"
        );
        let entry: Entry = crate::strict_json::parse(&line)
            .and_then(|value| Ok(serde_json::from_value(value)?))
            .map_err(|_| anyhow::anyhow!("invalid recording entry at line {}", index + 1))?;
        fixture::validate_metadata(&entry)?;
        ensure!(entry.sequence == index as u64 + 1, "invalid sequence");
        ensure!(
            uuid::Uuid::parse_str(&entry.session_id).is_ok(),
            "invalid session ID"
        );
        if let Some(first) = entries.first() {
            ensure!(entry.session_id == first.session_id, "mixed sessions");
            same_origin(first, &entry)?;
        }
        // Redacted messages need not conform to their original schema (a secret
        // object can be replaced by a string). Validate unredacted messages only.
        if entry.redacted == 0 {
            protocol::validate(&entry.message)?;
            fixture::validate_public_data(&entry)?;
        }
        let expected = correlation.observe(entry.direction, &entry.message, entry.sequence)?;
        ensure!(
            expected == entry.request_sequence,
            "corrupt request correlation"
        );
        if let Some(sequence) = expected {
            ensure!(
                entry.message["id"] == json!(format!("r-{sequence}")),
                "invalid recording ID alias"
            );
        }
        entries.push(entry);
        index += 1;
    }
    ensure!(!entries.is_empty(), "empty recording");
    ensure!(
        correlation.is_empty(),
        "incomplete recording: unanswered requests"
    );
    Ok(entries)
}

pub fn ready(entries: &[Entry]) -> Result<()> {
    let first = entries.first().context("empty recording")?;
    for entry in entries {
        fixture::validate_metadata(entry)?;
        same_origin(first, entry)?;
    }
    ensure!(
        entries.iter().all(|e| e.redacted == 0),
        "recording contains redacted data; exact replay is unavailable (no secret substitution)"
    );
    ensure!(
        !entries
            .iter()
            .any(|e| e.direction == Direction::ServerToClient
                && e.message.get("method").is_some()
                && e.message.get("id").is_some()),
        "server-initiated requests are not supported by this replay MVP"
    );
    ensure!(
        !entries.iter().any(|e| e
            .message
            .get("params")
            .and_then(|p| p.get("requestId"))
            .is_some()),
        "ID-referencing notifications require remapping unsupported by this replay MVP"
    );
    for entry in entries {
        fixture::validate_public_data(entry)?;
    }
    Ok(())
}

fn same_origin(first: &Entry, entry: &Entry) -> Result<()> {
    ensure!(
        first.schema_version == entry.schema_version,
        "mixed recording schemas"
    );
    ensure!(
        match (&first.provenance, &entry.provenance) {
            (None, None) => true,
            (Some(a), Some(b)) => a.same_origin(b),
            _ => false,
        },
        "mixed recording provenance"
    );
    Ok(())
}

pub fn inspect(path: &Path) -> Result<()> {
    let entries = load(path)?;
    let reason = ready(&entries).err().map(|e| e.to_string());
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "schema_version": entries[0].schema_version,
            "origin": entries[0].provenance.as_ref().map_or("recorded", |p| p.kind()),
            "fixture_name": entries[0].provenance.as_ref().map(|p| p.name()),
            "fixture_session_id": entries[0].provenance.as_ref().and_then(|p| p.fixture_session_id()),
            "session_id": entries[0].session_id,
            "events": entries.len(),
            "requests": entries.iter().filter(|e| e.request_sequence == Some(e.sequence)).count(),
            "redactions": entries.iter().map(|e| e.redacted).sum::<usize>(),
            "replayable": reason.is_none(),
            "reason": reason,
        }))?
    );
    Ok(())
}

/// A transcript scheduler, not a lookup cache. Two identical calls occupy two
/// distinct positions. Server events wait until all earlier client events match.
pub struct Replay {
    entries: Vec<Entry>,
    cursor: usize,
    live_ids: HashMap<u64, Value>,
    pending: HashMap<Id, u64>,
}

impl Replay {
    pub fn new(entries: Vec<Entry>) -> Result<Self> {
        ready(&entries)?;
        Ok(Self {
            entries,
            cursor: 0,
            live_ids: HashMap::new(),
            pending: HashMap::new(),
        })
    }

    pub fn drain(&mut self) -> Result<Vec<Value>> {
        Ok(self
            .drain_entries()?
            .into_iter()
            .map(|entry| entry.message)
            .collect())
    }

    /// Internal evidence for Recorder: cloned validated events with live wire IDs.
    pub(crate) fn drain_entries(&mut self) -> Result<Vec<Entry>> {
        let mut output = Vec::new();
        while let Some(entry) = self.entries.get(self.cursor) {
            if entry.direction == Direction::ClientToServer {
                break;
            }
            let mut event = entry.clone();
            if let Some(sequence) = entry.request_sequence {
                let id = self
                    .live_ids
                    .remove(&sequence)
                    .context("response reached before request")?;
                self.pending
                    .remove(&protocol::id(&json!({"id": id}))?.context("missing ID")?);
                event.message["id"] = id;
            }
            output.push(event);
            self.cursor += 1;
        }
        Ok(output)
    }

    pub fn accept(&mut self, message: &Value) -> Result<Vec<Value>> {
        Ok(self
            .accept_entry(message)?
            .1
            .into_iter()
            .map(|entry| entry.message)
            .collect())
    }

    pub(crate) fn accept_entry(&mut self, message: &Value) -> Result<(Entry, Vec<Entry>)> {
        protocol::validate(message)?;
        let entry = self
            .entries
            .get(self.cursor)
            .context("recording exhausted: unexpected input")?;
        ensure!(
            entry.direction == Direction::ClientToServer,
            "server events have not been drained"
        );
        ensure!(
            message.get("method").is_some(),
            "unexpected client response"
        );
        ensure!(
            message.get("id").is_some() == entry.message.get("id").is_some(),
            "request/notification kind mismatch"
        );
        ensure!(
            protocol::signature(message) == protocol::signature(&entry.message),
            "method or canonical parameters mismatch"
        );
        if let Some(id) = protocol::id(message)? {
            ensure!(
                !self.pending.contains_key(&id),
                "ambiguous duplicate in-flight ID"
            );
            self.pending.insert(id, entry.sequence);
            self.live_ids.insert(entry.sequence, message["id"].clone());
        }
        let accepted = entry.clone();
        self.cursor += 1;
        Ok((accepted, self.drain_entries()?))
    }

    pub fn finish(&self) -> Result<()> {
        ensure!(
            self.cursor == self.entries.len(),
            "input ended before recording was consumed"
        );
        Ok(())
    }
}

pub async fn serve(path: &Path) -> Result<()> {
    let mut replay = Replay::new(load(path)?)?;
    let mut input = BufReader::new(tokio::io::stdin());
    let mut output = tokio::io::stdout();
    let mut buffer = Vec::new();
    for message in replay.drain()? {
        protocol::write_message(&mut output, &message).await?;
    }
    while let Some(bytes) = protocol::read_frame(&mut input, &mut buffer).await? {
        let message = protocol::parse(&bytes)?;
        match replay.accept(&message) {
            Ok(messages) => {
                for message in messages {
                    protocol::write_message(&mut output, &message).await?;
                }
            }
            Err(error) => {
                if message.get("id").is_some() {
                    protocol::write_message(
                        &mut output,
                        &json!({"jsonrpc":"2.0", "id":message["id"],
                        "error":{"code":-32001,"message":"Strict replay refused input"}}),
                    )
                    .await?;
                }
                return Err(error);
            }
        }
    }
    replay.finish()
}
