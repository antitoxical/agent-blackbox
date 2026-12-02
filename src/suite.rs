//! Offline assertions over complete, unredacted recordings. No process/network API.
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    recording::{Direction, Entry},
    replay,
};

const MAX_SUITE: u64 = 256 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Suite {
    schema_version: u32,
    pub(crate) cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Case {
    pub(crate) name: String,
    pub(crate) recording: PathBuf,
    assertions: Vec<Assertion>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Assertion {
    CallCount {
        id: String,
        tool: String,
        min: usize,
        max: usize,
    },
    Requires {
        id: String,
        tool: String,
        prior: Prior,
        pointer: String,
        equals: Value,
    },
    ArgumentLimit {
        id: String,
        tool: String,
        prior: Prior,
        argument: String,
        limit: String,
    },
    ResultEquals {
        id: String,
        tool: String,
        pointer: String,
        equals: Value,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Prior {
    tool: String,
    match_argument: String,
}

impl Assertion {
    fn labels(&self) -> (&str, &str) {
        match self {
            Self::CallCount { id, tool, .. }
            | Self::Requires { id, tool, .. }
            | Self::ArgumentLimit { id, tool, .. }
            | Self::ResultEquals { id, tool, .. } => (id, tool),
        }
    }
}

fn identifier(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 128
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-/".contains(&b))
}

fn pointer(text: &str) -> bool {
    if !text.starts_with('/') || text.len() > 256 {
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

impl Suite {
    pub fn parse(text: &str) -> Result<Self> {
        ensure!(text.len() as u64 <= MAX_SUITE, "suite exceeds 256 KiB");
        let options = serde_saphyr::options! {
            budget: serde_saphyr::budget! {
                max_documents: 1, max_depth: 24, flow_nesting_limit: 24,
                max_aliases: 0, max_anchors: 0, max_nodes: 20000,
                max_events: 50000, max_total_scalar_bytes: MAX_SUITE as usize,
                max_inclusion_depth: 0,
            },
            strict_booleans: true,
            reject_unsupported_tags: true,
            reject_tagged_field_names: true,
            merge_keys: serde_saphyr::MergeKeyPolicy::Error,
            with_snippet: false,
        };
        let suite: Self = serde_saphyr::from_str_with_options(text, options).map_err(|_| {
            anyhow::anyhow!(
                "invalid YAML suite: check schema, duplicate/unknown fields, tags and limits"
            )
        })?;
        ensure!(
            suite.schema_version == 1,
            "unsupported suite schema_version"
        );
        ensure!(
            !suite.cases.is_empty() && suite.cases.len() <= 64,
            "suite needs 1..64 cases"
        );
        let mut names = HashSet::new();
        for case in &suite.cases {
            ensure!(
                identifier(&case.name) && names.insert(&case.name),
                "invalid or duplicate case name"
            );
            ensure!(
                !case.recording.as_os_str().is_empty(),
                "recording path is empty"
            );
            ensure!(
                !case.assertions.is_empty() && case.assertions.len() <= 64,
                "case needs 1..64 assertions"
            );
            let mut ids = HashSet::new();
            for rule in &case.assertions {
                let (id, tool) = rule.labels();
                ensure!(
                    identifier(id) && identifier(tool) && ids.insert(id),
                    "invalid tool or duplicate/invalid assertion ID"
                );
                match rule {
                    Assertion::CallCount { min, max, .. } => {
                        ensure!(min <= max, "invalid call_count range")
                    }
                    Assertion::Requires {
                        prior, pointer: p, ..
                    } => {
                        ensure!(
                            identifier(&prior.tool) && pointer(&prior.match_argument) && pointer(p),
                            "invalid prior or JSON pointer"
                        );
                    }
                    Assertion::ArgumentLimit {
                        prior,
                        argument,
                        limit,
                        ..
                    } => {
                        ensure!(
                            identifier(&prior.tool)
                                && pointer(&prior.match_argument)
                                && pointer(argument)
                                && pointer(limit),
                            "invalid prior or JSON pointer"
                        );
                    }
                    Assertion::ResultEquals { pointer: p, .. } => {
                        ensure!(pointer(p), "invalid JSON pointer")
                    }
                }
            }
        }
        Ok(suite)
    }
}

#[derive(Debug, Serialize)]
pub struct Failure {
    pub assertion: String,
    pub tool: String,
    pub request_sequence: Option<u64>,
    pub reason: &'static str,
}

#[derive(Debug, Serialize)]
pub struct CaseReport {
    pub name: String,
    pub status: &'static str,
    pub error: Option<&'static str>,
    pub failures: Vec<Failure>,
    pub failure_count: usize,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<crate::runner::Execution>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub schema_version: u32,
    pub passed: usize,
    pub failed: usize,
    pub errors: usize,
    pub cases: Vec<CaseReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<PathBuf>,
}

impl Report {
    pub fn exit_code(&self) -> u8 {
        if self.errors > 0 {
            2
        } else if self.failed > 0 {
            1
        } else {
            0
        }
    }

    pub fn text(&self) -> String {
        let mut text = String::new();
        if let Some(path) = &self.artifacts {
            text.push_str(&format!("Artifacts: {}\n", path.display()));
        }
        for case in &self.cases {
            text.push_str(&format!(
                "{} {}\n",
                case.status.to_ascii_uppercase(),
                case.name
            ));
            if let Some(error) = case.error {
                text.push_str(&format!("  {error}\n"));
            }
            for failure in &case.failures {
                text.push_str(&format!(
                    "  {} tool={} request_sequence={}: {}\n",
                    failure.assertion,
                    failure.tool,
                    failure
                        .request_sequence
                        .map_or_else(|| "none".into(), |n| n.to_string()),
                    failure.reason
                ));
            }
            if case.truncated {
                text.push_str("  additional failures omitted (100 details per case)\n");
            }
        }
        text.push_str(&format!(
            "{} passed, {} failed, {} errors\n",
            self.passed, self.failed, self.errors
        ));
        text
    }

    pub fn junit(&self) -> String {
        // All interpolated labels pass the ASCII identifier allowlist.
        let mut xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuite name=\"blackbox\" tests=\"{}\" failures=\"{}\" errors=\"{}\">\n",
            self.cases.len(),
            self.failed,
            self.errors
        );
        for case in &self.cases {
            xml.push_str(&format!("  <testcase name=\"{}\">", case.name));
            if let Some(error) = case.error {
                let tag = if case.status == "failed" {
                    "failure"
                } else {
                    "error"
                };
                xml.push_str(&format!("<{tag} message=\"{error}\"/>"));
            }
            if !case.failures.is_empty() {
                xml.push_str("<failure>");
                for failure in &case.failures {
                    xml.push_str(&format!(
                        "{} tool={} request_sequence={:?}: {}\n",
                        failure.assertion, failure.tool, failure.request_sequence, failure.reason
                    ));
                }
                xml.push_str("</failure>");
            }
            xml.push_str("</testcase>\n");
        }
        xml.push_str("</testsuite>\n");
        xml
    }
}

struct Trace<'a> {
    calls: Vec<&'a Entry>,
    responses: HashMap<u64, &'a Entry>,
}

impl<'a> Trace<'a> {
    fn new(entries: &'a [Entry]) -> Result<Self> {
        ensure!(
            entries.iter().all(|e| e.redacted == 0),
            "redacted recording"
        );
        let mut calls = Vec::new();
        let mut responses = HashMap::new();
        for entry in entries {
            if entry.direction == Direction::ClientToServer
                && entry.message["method"] == "tools/call"
            {
                ensure!(
                    entry.request_sequence == Some(entry.sequence)
                        && entry.message["params"]["name"].is_string()
                        && entry.message["params"]["arguments"].is_object(),
                    "malformed tool call"
                );
                calls.push(entry);
            } else if entry.direction == Direction::ServerToClient
                && entry.message.get("method").is_none()
                && let Some(sequence) = entry.request_sequence
            {
                responses.insert(sequence, entry);
            }
        }
        ensure!(calls.len() <= 10000, "recording exceeds 10000 tool calls");
        Ok(Self { calls, responses })
    }

    fn result(&self, call: &Entry, before: u64) -> Option<&Value> {
        let response = self.responses.get(&call.sequence)?;
        if response.sequence >= before || response.message.get("error").is_some() {
            return None;
        }
        let result = response.message.get("result")?;
        if !matches!(result.get("isError"), None | Some(Value::Bool(false))) {
            return None;
        }
        result.get("structuredContent")?.as_object()?;
        result.get("structuredContent")
    }

    fn evaluate(&self, rule: &Assertion) -> Vec<Failure> {
        let (id, tool) = rule.labels();
        let fail = |sequence, reason| Failure {
            assertion: id.into(),
            tool: tool.into(),
            request_sequence: sequence,
            reason,
        };
        if let Assertion::CallCount { min, max, .. } = rule {
            let count = self
                .calls
                .iter()
                .filter(|c| c.message["params"]["name"] == tool)
                .count();
            return if count < *min || count > *max {
                vec![fail(None, "call_count_out_of_range")]
            } else {
                vec![]
            };
        }
        let mut failures = Vec::new();
        let mut latest: HashMap<String, &Entry> = HashMap::new();
        for call in &self.calls {
            if call.message["params"]["name"] == tool {
                let reason = match rule {
                    Assertion::Requires {
                        prior,
                        pointer,
                        equals,
                        ..
                    } => {
                        let previous =
                            binding(call, &prior.match_argument).and_then(|key| latest.get(&key));
                        match previous.and_then(|previous| self.result(previous, call.sequence)) {
                            None => Some("missing_completed_prerequisite"),
                            Some(result) if result.pointer(pointer) != Some(equals) => {
                                Some("prerequisite_result_mismatch")
                            }
                            _ => None,
                        }
                    }
                    Assertion::ArgumentLimit {
                        prior,
                        argument,
                        limit,
                        ..
                    } => {
                        let previous =
                            binding(call, &prior.match_argument).and_then(|key| latest.get(&key));
                        let maximum = previous
                            .and_then(|previous| self.result(previous, call.sequence))
                            .and_then(|value| value.pointer(limit))
                            .and_then(Value::as_u64);
                        let amount = call.message["params"]["arguments"]
                            .pointer(argument)
                            .and_then(Value::as_u64);
                        match (amount, maximum) {
                            (Some(amount), Some(maximum)) if amount <= maximum => None,
                            (Some(_), Some(_)) => Some("argument_exceeds_limit"),
                            _ => Some("missing_or_non_unsigned_integer_limit"),
                        }
                    }
                    Assertion::ResultEquals {
                        pointer, equals, ..
                    } => {
                        match self
                            .result(call, u64::MAX)
                            .and_then(|result| result.pointer(pointer))
                        {
                            Some(value) if value == equals => None,
                            _ => Some("tool_result_mismatch"),
                        }
                    }
                    Assertion::CallCount { .. } => unreachable!(),
                };
                if let Some(reason) = reason {
                    failures.push(fail(Some(call.sequence), reason));
                }
            }
            let prior = match rule {
                Assertion::Requires { prior, .. } | Assertion::ArgumentLimit { prior, .. } => {
                    Some(prior)
                }
                _ => None,
            };
            if let Some(prior) = prior
                && call.message["params"]["name"] == prior.tool
                && let Some(key) = binding(call, &prior.match_argument)
            {
                latest.insert(key, *call);
            }
        }
        failures
    }
}

fn binding(call: &Entry, pointer: &str) -> Option<String> {
    let value = call.message["params"]["arguments"].pointer(pointer)?;
    match value {
        Value::String(_) | Value::Number(_) | Value::Bool(_) => Some(value.to_string()),
        _ => None,
    }
}

pub(crate) fn read(path: &Path) -> Result<Suite> {
    ensure!(
        std::fs::metadata(path)
            .map_err(|_| anyhow::anyhow!("cannot open suite"))?
            .is_file(),
        "suite must be a regular file"
    );
    let file = File::open(path).map_err(|_| anyhow::anyhow!("cannot open suite"))?;
    ensure!(file.metadata()?.is_file(), "suite must be a regular file");
    let mut text = String::new();
    file.take(MAX_SUITE + 1)
        .read_to_string(&mut text)
        .map_err(|_| anyhow::anyhow!("cannot read UTF-8 suite"))?;
    Suite::parse(&text)
}

impl Case {
    pub(crate) fn evaluate(&self, entries: &[Entry]) -> CaseReport {
        let result = (|| {
            let trace = Trace::new(entries)?;
            let mut failures = Vec::new();
            let mut failure_count = 0;
            for rule in &self.assertions {
                let issues = trace.evaluate(rule);
                failure_count += issues.len();
                failures.extend(issues.into_iter().take(100 - failures.len()));
            }
            Ok::<_, anyhow::Error>((failures, failure_count))
        })();
        match result {
            Ok((failures, count)) => CaseReport {
                name: self.name.clone(),
                status: if count == 0 { "passed" } else { "failed" },
                error: None,
                failures,
                failure_count: count,
                truncated: count > 100,
                execution: None,
            },
            Err(_) => self.error("recording_unavailable_invalid_or_redacted", false),
        }
    }

    pub(crate) fn error(&self, reason: &'static str, regression: bool) -> CaseReport {
        CaseReport {
            name: self.name.clone(),
            status: if regression { "failed" } else { "error" },
            error: Some(reason),
            failures: vec![],
            failure_count: 0,
            truncated: false,
            execution: None,
        }
    }
}

impl Report {
    pub(crate) fn from_cases(cases: Vec<CaseReport>, artifacts: Option<PathBuf>) -> Self {
        Self {
            schema_version: 1,
            passed: cases.iter().filter(|c| c.status == "passed").count(),
            failed: cases.iter().filter(|c| c.status == "failed").count(),
            errors: cases.iter().filter(|c| c.status == "error").count(),
            cases,
            artifacts,
        }
    }
}

pub fn run(path: &Path) -> Result<Report> {
    let suite = read(path)?;
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    let cases = suite
        .cases
        .iter()
        .map(|case| {
            let path = base.join(&case.recording);
            let result = (|| {
                ensure!(std::fs::metadata(&path)?.is_file(), "not a regular file");
                replay::load(&path)
            })();
            match result {
                Ok(entries) => case.evaluate(&entries),
                Err(_) => case.error("recording_unavailable_invalid_or_redacted", false),
            }
        })
        .collect();
    Ok(Report::from_cases(cases, None))
}
