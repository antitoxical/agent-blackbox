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
pub const SYNTHETIC_SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Provenance {
    Synthetic {
        name: String,
        public_strings: Vec<String>,
    },
    SyntheticObservation {
        name: String,
        fixture_session_id: String,
        public_strings: Vec<String>,
    },
}

impl Provenance {
    pub fn name(&self) -> &str {
        match self {
            Self::Synthetic { name, .. } | Self::SyntheticObservation { name, .. } => name,
        }
    }

    pub fn public_strings(&self) -> &[String] {
        match self {
            Self::Synthetic { public_strings, .. }
            | Self::SyntheticObservation { public_strings, .. } => public_strings,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Synthetic { .. } => "synthetic",
            Self::SyntheticObservation { .. } => "synthetic_observation",
        }
    }

    pub fn fixture_session_id(&self) -> Option<&str> {
        match self {
            Self::Synthetic { .. } => None,
            Self::SyntheticObservation {
                fixture_session_id, ..
            } => Some(fixture_session_id),
        }
    }

    pub(crate) fn same_origin(&self, other: &Self) -> bool {
        self.kind() == other.kind()
            && self.name() == other.name()
            && self.fixture_session_id() == other.fixture_session_id()
    }
}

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<Provenance>,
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
    synthetic_source: Option<(String, String)>,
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
            synthetic_source: None,
        })
    }

    pub(crate) fn capturing(path: &Path, reference: &Entry) -> Result<Self> {
        let mut recorder = Self::create(path)?;
        recorder.captured = Some(Vec::new());
        recorder.synthetic_source = reference
            .provenance
            .as_ref()
            .map(|p| (p.name().to_owned(), reference.session_id.clone()));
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
        self.append_inner(direction, message, &[])
    }

    /// The reference is a validated replay event, not an author-controlled flag.
    /// Recheck equality here before permitting any declared application text.
    pub(crate) fn append_matched(
        &mut self,
        direction: Direction,
        message: &Value,
        reference: &Entry,
    ) -> Result<()> {
        crate::fixture::validate_metadata(reference)?;
        ensure!(
            direction == reference.direction
                && reference.redacted == 0
                && message.get("id").is_some() == reference.message.get("id").is_some()
                && protocol::signature(message) == protocol::signature(&reference.message),
            "observation does not exactly match its reference"
        );
        let pointers = match (&self.synthetic_source, &reference.provenance) {
            (Some((name, session)), Some(provenance)) => {
                ensure!(
                    reference.schema_version == SYNTHETIC_SCHEMA_VERSION
                        && name == provenance.name()
                        && session == &reference.session_id,
                    "observation provenance does not match reference"
                );
                provenance.public_strings()
            }
            (None, None) => &[],
            _ => anyhow::bail!("observation provenance does not match reference"),
        };
        self.append_inner(direction, message, pointers)
    }

    fn append_inner(
        &mut self,
        direction: Direction,
        message: &Value,
        pointers: &[String],
    ) -> Result<()> {
        let sequence = self.sequence + 1;
        let request_sequence = self.correlator.observe(direction, message, sequence)?;
        let mut message = message.clone();
        // Never persist user-supplied IDs. Correlation is explicit and lossless.
        if let Some(request) = request_sequence {
            message["id"] = Value::String(format!("r-{request}"));
        }
        let redacted = self.redactor.redact_declared(&mut message, pointers);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_millis()
            .try_into()?;
        let entry = Entry {
            schema_version: if self.synthetic_source.is_some() {
                SYNTHETIC_SCHEMA_VERSION
            } else {
                SCHEMA_VERSION
            },
            sequence,
            direction,
            timestamp,
            session_id: self.session_id.clone(),
            request_sequence,
            redacted,
            provenance: self.synthetic_source.as_ref().map(|(name, session)| {
                Provenance::SyntheticObservation {
                    name: name.clone(),
                    fixture_session_id: session.clone(),
                    public_strings: pointers
                        .iter()
                        .filter(|p| {
                            message.pointer(p).is_some_and(|v| {
                                v.as_str()
                                    .is_some_and(|s| !s.contains(crate::redaction::MARKER))
                            })
                        })
                        .cloned()
                        .collect(),
                }
            }),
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn matched_text_permission_requires_exact_reference_inside_recorder() {
        let data = json!({"schema_version":1,"origin":"synthetic","name":"gate","events":[
            {"direction":"client_to_server","public_strings":["/params/arguments/text"],"message":
                {"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo","arguments":{"text":"public test text"}}}},
            {"direction":"server_to_client","message":{"jsonrpc":"2.0","id":1,"result":{}}}
        ]});
        let entries = crate::fixture::compile(&data.to_string()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("observed.jsonl");
        let mut recorder = Recorder::capturing(&path, &entries[0]).unwrap();
        let mut unexpected = entries[0].message.clone();
        unexpected["params"]["arguments"]["text"] = json!("UNEXPECTED-PRIVATE-TEXT");
        assert!(
            recorder
                .append_matched(Direction::ClientToServer, &unexpected, &entries[0])
                .is_err()
        );
        assert!(recorder.captured().is_empty());
        assert!(std::fs::read(path).unwrap().is_empty());
    }
}
