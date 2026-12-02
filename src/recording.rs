use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::Write,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    protocol::{self, Id},
    redaction::Redactor,
};

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    ClientToServer,
    ServerToClient,
}

impl Direction {
    fn opposite(self) -> Self {
        match self {
            Self::ClientToServer => Self::ServerToClient,
            Self::ServerToClient => Self::ClientToServer,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub schema_version: u32,
    pub sequence: u64,
    pub direction: Direction,
    /// Unix epoch milliseconds; sequence is the authoritative total order.
    pub timestamp: u64,
    pub session_id: String,
    /// Request's sequence for requests and their responses; None for notifications.
    pub request_sequence: Option<u64>,
    pub redacted: usize,
    pub message: Value,
}

#[derive(Default)]
pub struct Correlator {
    client: HashMap<Id, u64>,
    server: HashMap<Id, u64>,
}

impl Correlator {
    fn pending(&mut self, direction: Direction) -> &mut HashMap<Id, u64> {
        match direction {
            Direction::ClientToServer => &mut self.client,
            Direction::ServerToClient => &mut self.server,
        }
    }

    pub fn observe(
        &mut self,
        direction: Direction,
        message: &Value,
        sequence: u64,
    ) -> Result<Option<u64>> {
        let Some(id) = protocol::id(message)? else {
            return Ok(None);
        };
        if message.get("method").is_some() {
            let pending = self.pending(direction);
            ensure!(!pending.contains_key(&id), "duplicate in-flight request ID");
            pending.insert(id, sequence);
            Ok(Some(sequence))
        } else {
            Ok(Some(
                self.pending(direction.opposite())
                    .remove(&id)
                    .context("response has no matching pending request")?,
            ))
        }
    }

    pub fn is_empty(&self) -> bool {
        self.client.is_empty() && self.server.is_empty()
    }
}

pub struct Recorder {
    file: File,
    sequence: u64,
    session_id: String,
    redactor: Redactor,
    correlator: Correlator,
    captured: Option<Vec<Entry>>,
}

impl Recorder {
    pub fn create(path: &Path) -> Result<Self> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        Ok(Self {
            file: options
                .open(path)
                .context("cannot create recording (existing files are never overwritten)")?,
            sequence: 0,
            session_id: uuid::Uuid::new_v4().to_string(),
            redactor: Redactor::from_environment(),
            correlator: Correlator::default(),
            captured: None,
        })
    }

    pub(crate) fn capturing(path: &Path) -> Result<Self> {
        let mut recorder = Self::create(path)?;
        recorder.captured = Some(Vec::new());
        Ok(recorder)
    }

    pub(crate) fn captured(&self) -> &[Entry] {
        self.captured.as_deref().unwrap_or_default()
    }

    #[cfg(unix)]
    pub(crate) fn owns_path(&self, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let Ok(current) = std::fs::symlink_metadata(path) else {
            return false;
        };
        let Ok(original) = self.file.metadata() else {
            return false;
        };
        current.is_file() && current.dev() == original.dev() && current.ino() == original.ino()
    }

    pub fn append(&mut self, direction: Direction, message: &Value) -> Result<()> {
        let sequence = self.sequence + 1;
        let request_sequence = self.correlator.observe(direction, message, sequence)?;
        let mut message = message.clone();
        // Never persist user-supplied IDs. Correlation is explicit and lossless.
        if let Some(request) = request_sequence {
            message["id"] = Value::String(format!("r-{request}"));
        }
        let redacted = self.redactor.redact(&mut message);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_millis()
            .try_into()?;
        let entry = Entry {
            schema_version: SCHEMA_VERSION,
            sequence,
            direction,
            timestamp,
            session_id: self.session_id.clone(),
            request_sequence,
            redacted,
            message,
        };
        let mut bytes = serde_json::to_vec(&entry)?;
        bytes.push(b'\n');
        self.file
            .write_all(&bytes)
            .context("cannot write sanitized recording")?;
        self.file.flush()?;
        if let Some(captured) = &mut self.captured {
            captured.push(entry);
        }
        self.sequence = sequence;
        Ok(())
    }

    pub fn finish(&mut self) -> Result<()> {
        self.file.sync_all()?;
        ensure!(
            self.correlator.is_empty(),
            "recording ended with unanswered requests; strict replay unavailable"
        );
        Ok(())
    }
}
