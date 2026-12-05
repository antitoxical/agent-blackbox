//! Explicitly authored synthetic data. No live-recording import, process or network API.
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::Path,
};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    protocol,
    recording::{
        Correlator, Direction, Entry, Provenance, SCHEMA_VERSION, SYNTHETIC_SCHEMA_VERSION,
    },
    redaction::{MARKER, Redactor},
    replay,
};

const MAX_SPEC: usize = 1024 * 1024;
const MAX_EVENTS: usize = 4096;
const MAX_DECLARATIONS: usize = 128;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Origin {
    Synthetic,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    schema_version: u32,
    origin: Origin,
    name: String,
    events: Vec<Event>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Event {
    direction: Direction,
    message: Value,
    #[serde(default)]
    public_strings: Vec<String>,
}

fn name(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 128
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-/".contains(&b))
}

fn pointer(text: &str) -> bool {
    if !text.starts_with('/')
        || text.len() > 256
        || text == "/id"
        || text.chars().any(|c| c.is_control() || c == '*')
    {
        return false;
    }
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '~' && !matches!(chars.next(), Some('0' | '1')) {
            return false;
        }
    }
    true
}

/// Also used on JSONL input: provenance cannot be enabled on legacy schema v1.
pub(crate) fn validate_metadata(entry: &Entry) -> Result<()> {
    match (entry.schema_version, &entry.provenance) {
        (SCHEMA_VERSION, None) => Ok(()),
        (SYNTHETIC_SCHEMA_VERSION, Some(provenance)) => {
            let redactor = Redactor::from_environment();
            ensure!(
                name(provenance.name()) && !redactor.contains_secret(provenance.name()),
                "invalid synthetic fixture name"
            );
            if let Some(source) = provenance.fixture_session_id() {
                ensure!(
                    uuid::Uuid::parse_str(source).is_ok() && source != entry.session_id,
                    "invalid synthetic observation source"
                );
            } else {
                ensure!(
                    entry.timestamp == 0 && entry.redacted == 0,
                    "authored synthetic events require zero timestamp and redactions"
                );
            }
            let declarations = provenance.public_strings();
            ensure!(
                declarations.len() <= MAX_DECLARATIONS,
                "too many public string declarations"
            );
            let mut seen = HashSet::new();
            for path in declarations {
                ensure!(
                    pointer(path)
                        && !redactor.contains_secret(path)
                        && seen.insert(path)
                        && entry.message.pointer(path).is_some_and(Value::is_string),
                    "invalid, duplicate or non-string public declaration"
                );
            }
            Ok(())
        }
        _ => anyhow::bail!("unsupported recording schema or invalid provenance"),
    }
}

fn keys_and_markers(value: &Value, redactor: &Redactor) -> Result<()> {
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                ensure!(
                    !key.contains(MARKER) && !redactor.contains_secret(key),
                    "synthetic data contains a removed or known secret value"
                );
                keys_and_markers(value, redactor)?;
            }
        }
        Value::Array(values) => {
            for value in values {
                keys_and_markers(value, redactor)?;
            }
        }
        Value::String(value) => ensure!(
            !value.contains(MARKER),
            "synthetic data contains a redaction marker; secret substitution is forbidden"
        ),
        _ => {}
    }
    Ok(())
}

pub(crate) fn validate_public_data(entry: &Entry) -> Result<()> {
    if let Some(provenance) = &entry.provenance {
        let redactor = Redactor::from_environment();
        keys_and_markers(&entry.message, &redactor)?;
        let mut sanitized = entry.message.clone();
        ensure!(
            redactor.redact_declared(&mut sanitized, provenance.public_strings()) == 0,
            "synthetic data contains undeclared text, a sensitive key or a known environment secret"
        );
    }
    Ok(())
}

pub fn compile(text: &str) -> Result<Vec<Entry>> {
    ensure!(text.len() <= MAX_SPEC, "fixture spec exceeds 1 MiB");
    let options = serde_saphyr::options! {
        budget: serde_saphyr::budget! {
            max_documents: 1, max_depth: 24, flow_nesting_limit: 24,
            max_aliases: 0, max_anchors: 0, max_nodes: 100000,
            max_events: 250000, max_total_scalar_bytes: MAX_SPEC,
            max_inclusion_depth: 0,
        },
        strict_booleans: true,
        reject_unsupported_tags: true,
        reject_tagged_field_names: true,
        merge_keys: serde_saphyr::MergeKeyPolicy::Error,
        with_snippet: false,
    };
    let spec: Spec = serde_saphyr::from_str_with_options(text, options).map_err(|_| {
        anyhow::anyhow!(
            "invalid synthetic YAML spec: check schema, duplicate/unknown fields, tags and limits"
        )
    })?;
    let Origin::Synthetic = spec.origin;
    ensure!(
        spec.schema_version == 1,
        "unsupported fixture spec schema_version"
    );
    ensure!(name(&spec.name), "invalid synthetic fixture name");
    ensure!(
        !spec.events.is_empty() && spec.events.len() <= MAX_EVENTS,
        "fixture requires 1..4096 events"
    );
    let session_id = uuid::Uuid::new_v4().to_string();
    let mut correlator = Correlator::default();
    let mut entries = Vec::new();
    for (index, event) in spec.events.into_iter().enumerate() {
        protocol::validate(&event.message)?;
        ensure!(
            serde_json::to_vec(&event.message)?.len() < protocol::MAX_FRAME,
            "fixture frame exceeds 1 MiB"
        );
        let sequence = index as u64 + 1;
        let request_sequence = correlator.observe(event.direction, &event.message, sequence)?;
        let mut message = event.message;
        if let Some(sequence) = request_sequence {
            message["id"] = json!(format!("r-{sequence}"));
        }
        let entry = Entry {
            schema_version: SYNTHETIC_SCHEMA_VERSION,
            sequence,
            direction: event.direction,
            timestamp: 0,
            session_id: session_id.clone(),
            request_sequence,
            redacted: 0,
            message,
            provenance: Some(Provenance::Synthetic {
                name: spec.name.clone(),
                public_strings: event.public_strings,
            }),
        };
        validate_metadata(&entry)?;
        validate_public_data(&entry)?;
        entries.push(entry);
    }
    ensure!(correlator.is_empty(), "fixture has unanswered requests");
    replay::ready(&entries)?;
    Ok(entries)
}

#[derive(Serialize)]
pub struct BuildSummary {
    schema_version: u32,
    origin: &'static str,
    name: String,
    session_id: String,
    events: usize,
}

pub fn build(spec: &Path, out: &Path) -> Result<BuildSummary> {
    ensure!(
        std::fs::metadata(spec).is_ok_and(|m| m.is_file()),
        "fixture spec must be a regular file"
    );
    let file = File::open(spec).map_err(|_| anyhow::anyhow!("cannot open fixture spec"))?;
    ensure!(
        file.metadata()?.is_file(),
        "fixture spec must be a regular file"
    );
    let mut text = String::new();
    file.take(MAX_SPEC as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| anyhow::anyhow!("cannot read UTF-8 fixture spec"))?;
    let entries = compile(&text)?;
    // Validate and serialize everything before opening the exclusive output.
    let mut bytes = Vec::new();
    for entry in &entries {
        let line = serde_json::to_vec(entry)?;
        ensure!(
            line.len() < protocol::MAX_FRAME * 2,
            "compiled fixture entry exceeds limit"
        );
        bytes.extend(line);
        bytes.push(b'\n');
    }
    ensure!(
        bytes.len() <= 64 * 1024 * 1024,
        "compiled fixture exceeds 64 MiB"
    );
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(out).map_err(|_| {
        anyhow::anyhow!("cannot create fixture (existing files are never overwritten)")
    })?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    Ok(BuildSummary {
        schema_version: SYNTHETIC_SCHEMA_VERSION,
        origin: "synthetic",
        name: entries[0]
            .provenance
            .as_ref()
            .expect("compiled provenance")
            .name()
            .into(),
        session_id: entries[0].session_id.clone(),
        events: entries.len(),
    })
}
