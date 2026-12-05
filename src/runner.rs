use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Result, ensure};
use serde::Serialize;

use crate::suite::{self, Report};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Passed,
    AssertionFailed,
    ReplayMismatch,
    ReplayIncomplete,
    FixtureInvalid,
    FixtureRedacted,
    FixtureUnsupported,
    AgentSpawnFailed,
    AgentFailed,
    AgentProtocolError,
    AgentIoError,
    Timeout,
    Cancelled,
    RecordingError,
    RecordingRedacted,
    CleanupFailed,
}

impl Outcome {
    fn reason(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::AssertionFailed => "assertion_failed",
            Self::ReplayMismatch => "replay_mismatch",
            Self::ReplayIncomplete => "replay_incomplete",
            Self::FixtureInvalid => "fixture_invalid",
            Self::FixtureRedacted => "fixture_redacted",
            Self::FixtureUnsupported => "fixture_unsupported",
            Self::AgentSpawnFailed => "agent_spawn_failed",
            Self::AgentFailed => "agent_failed",
            Self::AgentProtocolError => "agent_protocol_error",
            Self::AgentIoError => "agent_io_error",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::RecordingError => "recording_error",
            Self::RecordingRedacted => "recording_redacted",
            Self::CleanupFailed => "cleanup_failed",
        }
    }
    fn regression(self) -> bool {
        matches!(
            self,
            Self::AssertionFailed | Self::ReplayMismatch | Self::ReplayIncomplete
        )
    }
}

#[derive(Debug, Serialize)]
pub struct Execution {
    pub outcome: Outcome,
    pub agent_exit_code: Option<i32>,
    pub duration_ms: u64,
    /// Path relative to Report.artifacts; no payload or command line is logged.
    pub recording: Option<String>,
    pub recording_complete: bool,
    pub cleanup_succeeded: bool,
}

fn artifacts(path: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = path {
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(path)
            .map_err(|_| anyhow::anyhow!("cannot create new artifacts directory"))?;
        Ok(path.canonicalize()?)
    } else {
        Ok(tempfile::Builder::new()
            .prefix("blackbox-run-")
            .tempdir()?
            .keep())
    }
}

pub async fn run(
    path: &Path,
    command: &[OsString],
    timeout_ms: u64,
    output: Option<&Path>,
) -> Result<Report> {
    ensure!(!command.is_empty(), "missing agent command");
    ensure!(
        (1..=3_600_000).contains(&timeout_ms),
        "timeout-ms must be 1..3600000"
    );
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (path, output);
        anyhow::bail!("agent runner currently supports Linux and macOS only");
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let suite = suite::read(path)?;
        // Make an explicit executable path absolute before changing cwd, but
        // preserve symlinks: Python virtualenvs depend on the invoked path.
        // Bare executable names retain PATH lookup semantics.
        let mut command = command.to_vec();
        if Path::new(&command[0]).components().count() > 1 {
            let executable = Path::new(&command[0]);
            command[0] = if executable.is_absolute() {
                executable.to_path_buf()
            } else {
                std::env::current_dir()?.join(executable)
            }
            .into_os_string();
        }
        let root = artifacts(output)?;
        let base = path.parent().unwrap_or_else(|| Path::new("."));
        let (cancel, receiver) = tokio::sync::watch::channel(false);
        let mut interrupt =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let handler = tokio::spawn(async move {
            tokio::select! { _ = interrupt.recv() => {}, _ = terminate.recv() => {} }
            let _ = cancel.send(true);
        });
        let mut cases = Vec::new();
        for (index, case) in suite.cases.iter().enumerate() {
            cases.push(
                unix::case(
                    case,
                    &base.join(&case.recording),
                    &command,
                    Duration::from_millis(timeout_ms),
                    &root,
                    index,
                    receiver.clone(),
                )
                .await,
            );
        }
        handler.abort();
        Ok(Report::from_cases(cases, Some(root)))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    use super::*;
    use crate::{
        process_group::Group,
        protocol,
        recording::{Direction, Entry, Recorder},
        replay::{self, Replay},
        suite::{Case, CaseReport},
    };
    use std::{
        process::Stdio,
        sync::{Arc, Mutex},
        time::Instant,
    };
    use tokio::{
        io::{AsyncWrite, BufReader},
        process::{ChildStdin, ChildStdout, Command},
        sync::watch,
        time::{Instant as AsyncInstant, sleep_until, timeout},
    };

    type Shared = Arc<Mutex<Recorder>>;

    async fn emit(
        writer: &mut (impl AsyncWrite + Unpin),
        recorder: &Shared,
        messages: Vec<Entry>,
    ) -> std::result::Result<(), Outcome> {
        for message in messages {
            // A prerequisite is complete only after its full frame has been
            // written. The reader and writer futures share one task, so this
            // append cannot be interleaved with another observed client frame.
            protocol::write_message(writer, &message.message)
                .await
                .map_err(|_| Outcome::AgentIoError)?;
            recorder
                .lock()
                .map_err(|_| Outcome::RecordingError)?
                .append_matched(Direction::ServerToClient, &message.message, &message)
                .map_err(|_| Outcome::RecordingError)?;
        }
        Ok(())
    }

    async fn exchange(
        mut input: ChildStdin,
        output: ChildStdout,
        mut replay: Replay,
        recorder: Shared,
    ) -> std::result::Result<bool, Outcome> {
        // The entire fixture is limited to 64 MiB. Each server event is queued
        // once, so this queue is bounded by fixture size rather than a message
        // count. A slow response reader must not block pipelined agent writes.
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        for message in replay
            .drain_entries()
            .map_err(|_| Outcome::FixtureInvalid)?
        {
            sender.send(message).map_err(|_| Outcome::AgentIoError)?;
        }
        let writer_recorder = Arc::clone(&recorder);
        let writer = async move {
            while let Some(message) = receiver.recv().await {
                emit(&mut input, &writer_recorder, vec![message]).await?;
            }
            Ok::<(), Outcome>(())
        };
        let reader = async move {
            let mut reader = BufReader::new(output);
            let mut buffer = Vec::new();
            while let Some(bytes) = protocol::read_frame(&mut reader, &mut buffer)
                .await
                .map_err(|_| Outcome::AgentProtocolError)?
            {
                let message = protocol::parse(&bytes).map_err(|_| Outcome::AgentProtocolError)?;
                let responses = replay.accept_entry(&message);
                if responses.is_err() {
                    if let Ok(mut recorder) = recorder.lock() {
                        let _ = recorder.append(Direction::ClientToServer, &message);
                    }
                    return Err(Outcome::ReplayMismatch);
                }
                let (reference, responses) = responses.map_err(|_| Outcome::ReplayMismatch)?;
                recorder
                    .lock()
                    .map_err(|_| Outcome::RecordingError)?
                    .append_matched(Direction::ClientToServer, &message, &reference)
                    .map_err(|_| Outcome::RecordingError)?;
                for message in responses {
                    sender.send(message).map_err(|_| Outcome::AgentIoError)?;
                }
            }
            drop(sender);
            Ok(replay.finish().is_ok())
        };
        tokio::pin!(reader, writer);
        tokio::select! {
            result = &mut reader => { let complete = result?; writer.await?; Ok(complete) }
            result = &mut writer => { result?; reader.await }
        }
    }

    pub(super) async fn case(
        case: &Case,
        fixture: &Path,
        command: &[OsString],
        duration: Duration,
        root: &Path,
        index: usize,
        mut cancelled: watch::Receiver<bool>,
    ) -> CaseReport {
        let start = Instant::now();
        let mut execution = Execution {
            outcome: Outcome::Passed,
            agent_exit_code: None,
            duration_ms: 0,
            recording: None,
            recording_complete: false,
            cleanup_succeeded: true,
        };
        let mut result = case.error("fixture_invalid", false);
        let mut workspace = None;
        let outcome = async {
            if *cancelled.borrow() {
                return Err(Outcome::Cancelled);
            }
            if !std::fs::metadata(fixture).is_ok_and(|m| m.is_file()) {
                return Err(Outcome::FixtureInvalid);
            }
            let entries = replay::load(fixture).map_err(|_| Outcome::FixtureInvalid)?;
            if entries.iter().any(|e| e.redacted != 0) {
                return Err(Outcome::FixtureRedacted);
            }
            let reference = entries[0].clone();
            let replay = Replay::new(entries).map_err(|_| Outcome::FixtureUnsupported)?;
            let relative = format!("case-{:04}", index + 1);
            let directory = root.join(&relative);
            std::fs::create_dir(&directory).map_err(|_| Outcome::RecordingError)?;
            let cwd = directory.join("work");
            std::fs::create_dir(&cwd).map_err(|_| Outcome::RecordingError)?;
            workspace = Some(cwd.clone());
            let recorder = Arc::new(Mutex::new(
                Recorder::capturing(&directory.join("session.jsonl"), &reference)
                    .map_err(|_| Outcome::RecordingError)?,
            ));
            execution.recording = Some(format!("{relative}/session.jsonl"));
            if *cancelled.borrow() {
                return Err(Outcome::Cancelled);
            }
            let deadline = AsyncInstant::now() + duration;
            let mut child = Command::new(&command[0])
                .args(&command[1..])
                .current_dir(&cwd)
                .env("BLACKBOX_CASE_NAME", &case.name)
                .env("BLACKBOX_CASE_DIR", &cwd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0)
                .kill_on_drop(true)
                .spawn()
                .map_err(|_| Outcome::AgentSpawnFailed)?;
            let input = child.stdin.take().expect("piped stdin");
            let output = child.stdout.take().expect("piped stdout");
            let mut stderr = child.stderr.take().expect("piped stderr");
            let mut group = Group::new(child);
            let drain =
                tokio::spawn(
                    async move { tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await },
                );
            let mut transfer = tokio::spawn(exchange(input, output, replay, Arc::clone(&recorder)));
            let mut completed = None;
            let mut stopped = None;
            loop {
                tokio::select! {
                    transfer_result = &mut transfer, if completed.is_none() => {
                        match transfer_result {
                            Ok(Ok(value)) => completed = Some(value),
                            Ok(Err(reason)) => { stopped = Some(reason); break; },
                            Err(_) => { stopped = Some(Outcome::AgentIoError); break; }
                        }
                    }
                    exit = group.observe_exit() => {
                        if exit.is_err() { stopped = Some(Outcome::CleanupFailed); }
                        break;
                    }
                    () = sleep_until(deadline) => { stopped = Some(Outcome::Timeout); break; }
                    _ = cancelled.changed() => { stopped = Some(Outcome::Cancelled); break; }
                }
            }
            if stopped.is_some() {
                transfer.abort();
            }
            let cleanup = group.cleanup().await;
            execution.cleanup_succeeded = cleanup.is_ok();
            execution.agent_exit_code = cleanup.as_ref().ok().and_then(|s| s.code());
            if completed.is_none() && stopped.is_none() {
                match timeout(Duration::from_millis(200), &mut transfer).await {
                    Ok(Ok(Ok(value))) => completed = Some(value),
                    Ok(Ok(Err(reason))) => stopped = Some(reason),
                    _ => stopped = Some(Outcome::AgentIoError),
                }
            }
            transfer.abort();
            if !transfer.is_finished() {
                let _ = transfer.await;
            }
            drain.abort();
            if cleanup.is_err() {
                return Err(Outcome::CleanupFailed);
            }
            if let Some(reason) = stopped {
                return Err(reason);
            }
            if !cleanup.is_ok_and(|s| s.success()) {
                return Err(Outcome::AgentFailed);
            }
            if completed != Some(true) {
                return Err(Outcome::ReplayIncomplete);
            }
            let mut recorder = recorder.lock().map_err(|_| Outcome::RecordingError)?;
            recorder.finish().map_err(|_| Outcome::RecordingError)?;
            let recording_path = directory.join("session.jsonl");
            if !recorder.owns_path(&recording_path) {
                return Err(Outcome::RecordingError);
            }
            let saved = replay::load(&recording_path).map_err(|_| Outcome::RecordingError)?;
            if saved != recorder.captured() {
                return Err(Outcome::RecordingError);
            }
            execution.recording_complete = true;
            if recorder.captured().iter().any(|e| e.redacted != 0) {
                return Err(Outcome::RecordingRedacted);
            }
            // Evaluate runner-owned sanitized observations, NEVER the reference
            // fixture or a file that the child may have modified on disk.
            result = case.evaluate(recorder.captured());
            Ok(if result.status == "passed" {
                Outcome::Passed
            } else if result.status == "failed" {
                Outcome::AssertionFailed
            } else {
                Outcome::RecordingError
            })
        }
        .await;
        execution.outcome = match outcome {
            Ok(outcome) => outcome,
            Err(reason) => {
                result = case.error(reason.reason(), reason.regression());
                reason
            }
        };
        if execution.cleanup_succeeded
            && let Some(path) = workspace
            && let Err(error) = std::fs::remove_dir_all(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            execution.outcome = Outcome::CleanupFailed;
            execution.cleanup_succeeded = false;
            result = case.error("cleanup_failed", false);
        }
        execution.duration_ms = start.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        result.execution = Some(execution);
        result
    }
}
