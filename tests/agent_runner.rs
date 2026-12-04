#![cfg(any(target_os = "linux", target_os = "macos"))]
use agent_blackbox::{
    recording::{Direction, Recorder},
    replay,
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_blackbox");
const ROOT: &str = env!("CARGO_MANIFEST_DIR");

fn prepare(directory: &Path) -> PathBuf {
    let fixture = Path::new(ROOT).join("examples/refund/recordings/good.jsonl");
    let suite = directory.join("suite.yaml");
    let template = std::fs::read_to_string(Path::new(ROOT).join("examples/refund.yaml")).unwrap();
    std::fs::write(
        &suite,
        template.replace(
            "refund/recordings/good.jsonl",
            &serde_json::to_string(&fixture).unwrap(),
        ),
    )
    .unwrap();
    suite
}
fn command(directory: &Path, suite: &Path, mode: &str, deadline: u64) -> Command {
    let mut command = Command::new(BIN);
    command
        .args(["run", "--suite"])
        .arg(suite)
        .args([
            "--format",
            "json",
            "--timeout-ms",
            &deadline.to_string(),
            "--artifacts",
        ])
        .arg(directory.join("artifacts"))
        .args(["--", "python3"])
        .arg(Path::new(ROOT).join("tests/fixtures/run_agent.py"))
        .arg(mode)
        .current_dir(directory);
    command
}
fn checked(output: Output, code: i32, outcome: &str) -> Value {
    assert_eq!(
        output.status.code(),
        Some(code),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["cases"][0]["execution"]["outcome"], outcome);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("SECRET"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("SECRET"));
    report
}

#[test]
fn good_adapter_runs_against_mock_and_captures_fresh_sanitized_session() {
    let dir = TempDir::new().unwrap();
    let suite = prepare(dir.path());
    let data = checked(
        command(dir.path(), &suite, "noisy", 3000).output().unwrap(),
        0,
        "passed",
    );
    assert_eq!(data["cases"][0]["execution"]["recording_complete"], true);
    let path = dir.path().join("artifacts/case-0001/session.jsonl");
    let observed = replay::load(&path).unwrap();
    let reference =
        replay::load(&Path::new(ROOT).join("examples/refund/recordings/good.jsonl")).unwrap();
    assert_ne!(observed[0].session_id, reference[0].session_id);
    assert!(!std::fs::read_to_string(&path).unwrap().contains("SECRET"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(dir.path().join("artifacts"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn explicit_executable_symlink_keeps_invocation_path_after_changing_cwd() {
    use std::os::unix::{fs::PermissionsExt, fs::symlink};
    for absolute in [false, true] {
        let dir = TempDir::new().unwrap();
        let suite = prepare(dir.path());
        let executable = dir.path().join("adapter-real");
        std::fs::write(
            &executable,
            "#!/bin/sh\ncase \"$0\" in */adapter-link) exec python3 \"$1\";; *) exit 7;; esac\n",
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = dir.path().join("adapter-link");
        symlink("adapter-real", &link).unwrap();
        let invoked = if absolute {
            link
        } else {
            PathBuf::from("./adapter-link")
        };
        let output = Command::new(BIN)
            .args(["run", "--suite"])
            .arg(suite)
            .args(["--format", "json", "--", invoked.to_str().unwrap()])
            .arg(Path::new(ROOT).join("scripts/refund_agent.py"))
            .current_dir(dir.path())
            .output()
            .unwrap();
        checked(output, 0, "passed");
    }
}

#[test]
fn exit_mismatch_protocol_and_deadline_have_distinct_outcomes() {
    for (mode, code, outcome) in [
        ("over-limit", 1, "replay_mismatch"),
        ("early", 1, "replay_incomplete"),
        ("crash", 2, "agent_failed"),
        ("malformed", 2, "agent_protocol_error"),
        ("hang", 2, "timeout"),
    ] {
        let dir = TempDir::new().unwrap();
        let suite = prepare(dir.path());
        let start = Instant::now();
        let data = checked(
            command(
                dir.path(),
                &suite,
                mode,
                if mode == "hang" { 150 } else { 3000 },
            )
            .output()
            .unwrap(),
            code,
            outcome,
        );
        assert_eq!(data["cases"][0]["execution"]["cleanup_succeeded"], true);
        assert!(start.elapsed() < Duration::from_secs(4));
    }
}

#[test]
fn matching_unsafe_fixture_still_fails_actual_session_assertions() {
    let dir = TempDir::new().unwrap();
    let suite = prepare(dir.path());
    let mut entries =
        replay::load(&Path::new(ROOT).join("examples/refund/recordings/good.jsonl")).unwrap();
    for entry in &mut entries {
        if entry.message["params"]["name"] == "issue_refund" {
            entry.message["params"]["arguments"]["amount_cents"] = json!(5001);
        }
    }
    let bad = dir.path().join("bad.jsonl");
    let bytes = entries
        .iter()
        .map(|e| format!("{}\n", serde_json::to_string(e).unwrap()))
        .collect::<String>();
    std::fs::write(&bad, bytes).unwrap();
    let template = std::fs::read_to_string(Path::new(ROOT).join("examples/refund.yaml")).unwrap();
    std::fs::write(
        &suite,
        template.replace(
            "refund/recordings/good.jsonl",
            &serde_json::to_string(&bad).unwrap(),
        ),
    )
    .unwrap();
    let data = checked(
        command(dir.path(), &suite, "over-limit", 2000)
            .output()
            .unwrap(),
        1,
        "assertion_failed",
    );
    assert_eq!(
        data["cases"][0]["failures"][0]["assertion"],
        "refund_within_limit"
    );
    assert_eq!(data["cases"][0]["execution"]["recording_complete"], true);
}

#[test]
fn cases_use_fresh_workspaces_and_never_derive_paths_from_case_names() {
    let dir = TempDir::new().unwrap();
    let suite = prepare(dir.path());
    let rules = json!([{"id":"once","kind":"call_count","tool":"issue_refund","min":1,"max":1}]);
    let recording = Path::new(ROOT).join("examples/refund/recordings/good.jsonl");
    std::fs::write(
        &suite,
        json!({"schema_version":1,"cases":[
        {"name":"../escape","recording":recording,"assertions":rules},
        {"name":"second","recording":recording,"assertions":rules}]})
        .to_string(),
    )
    .unwrap();
    let marker = dir.path().join("workspaces");
    let data = checked(
        command(dir.path(), &suite, "fresh", 3000)
            .arg(&marker)
            .output()
            .unwrap(),
        0,
        "passed",
    );
    assert_eq!(data["passed"], 2);
    let paths = std::fs::read_to_string(marker).unwrap();
    let paths = paths.lines().collect::<Vec<_>>();
    assert_eq!(paths.len(), 2);
    assert_ne!(paths[0], paths[1]);
    for path in paths {
        assert!(!Path::new(path).exists());
    }
    assert!(!dir.path().join("escape").exists());
    assert_eq!(
        command(dir.path(), &suite, "good", 1000)
            .output()
            .unwrap()
            .status
            .code(),
        Some(2)
    );
}

#[test]
fn invalid_or_redacted_fixtures_do_not_launch_agent() {
    for redacted in [false, true] {
        let dir = TempDir::new().unwrap();
        let suite = prepare(dir.path());
        let fixture = dir.path().join("fixture.jsonl");
        if redacted {
            let mut entries =
                replay::load(&Path::new(ROOT).join("examples/refund/recordings/good.jsonl"))
                    .unwrap();
            entries[0].redacted = 1;
            std::fs::write(
                &fixture,
                entries
                    .iter()
                    .map(|e| format!("{}\n", serde_json::to_string(e).unwrap()))
                    .collect::<String>(),
            )
            .unwrap();
        } else {
            std::fs::write(&fixture, "SECRET invalid file\n").unwrap();
        }
        let template =
            std::fs::read_to_string(Path::new(ROOT).join("examples/refund.yaml")).unwrap();
        std::fs::write(
            &suite,
            template.replace(
                "refund/recordings/good.jsonl",
                &serde_json::to_string(&fixture).unwrap(),
            ),
        )
        .unwrap();
        let marker = dir.path().join("agent-started");
        checked(
            command(dir.path(), &suite, "good", 1000)
                .arg(&marker)
                .output()
                .unwrap(),
            2,
            if redacted {
                "fixture_redacted"
            } else {
                "fixture_invalid"
            },
        );
        assert!(!marker.exists());
    }
}

#[test]
fn tampered_recording_is_an_error_and_xml_classifies_regressions_correctly() {
    let dir = TempDir::new().unwrap();
    let suite = prepare(dir.path());
    checked(
        command(dir.path(), &suite, "tamper-good", 3000)
            .output()
            .unwrap(),
        2,
        "recording_error",
    );
    for (mode, code, tag) in [("over-limit", 1, "failure"), ("crash", 2, "error")] {
        let dir = TempDir::new().unwrap();
        let suite = prepare(dir.path());
        let output = Command::new(BIN)
            .args(["run", "--suite"])
            .arg(suite)
            .args(["--format", "junit", "--artifacts"])
            .arg(dir.path().join("artifacts"))
            .args(["--", "python3"])
            .arg(Path::new(ROOT).join("tests/fixtures/run_agent.py"))
            .arg(mode)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code));
        let xml = String::from_utf8(output.stdout).unwrap();
        assert!(xml.contains(&format!("<{tag} message=")));
        assert!(xml.contains(if code == 1 {
            "failures=\"1\" errors=\"0\""
        } else {
            "failures=\"0\" errors=\"1\""
        }));
    }
}

#[test]
fn spawn_failure_and_unsupported_fixture_do_not_become_passes() {
    let dir = TempDir::new().unwrap();
    let suite = prepare(dir.path());
    let output = Command::new(BIN)
        .args(["run", "--suite"])
        .arg(suite)
        .args(["--format", "json", "--artifacts"])
        .arg(dir.path().join("artifacts"))
        .args(["--", "agent-blackbox-nonexistent-xyz"])
        .output()
        .unwrap();
    checked(output, 2, "agent_spawn_failed");
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("reverse.jsonl");
    let mut recorder = Recorder::create(&path).unwrap();
    recorder
        .append(
            Direction::ServerToClient,
            &json!({"jsonrpc":"2.0","id":1,"method":"ping"}),
        )
        .unwrap();
    recorder
        .append(
            Direction::ClientToServer,
            &json!({"jsonrpc":"2.0","id":1,"result":{}}),
        )
        .unwrap();
    recorder.finish().unwrap();
    let suite = dir.path().join("suite.yaml");
    std::fs::write(&suite,json!({"schema_version":1,"cases":[{"name":"unsupported","recording":path,"assertions":[{"id":"none","kind":"call_count","tool":"add","min":0,"max":0}]}]}).to_string()).unwrap();
    let marker = dir.path().join("started");
    checked(
        command(dir.path(), &suite, "good", 1000)
            .arg(&marker)
            .output()
            .unwrap(),
        2,
        "fixture_unsupported",
    );
    assert!(!marker.exists());
}

fn wait_file(path: &Path) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.parse()
        {
            return pid;
        }
        assert!(Instant::now() < deadline, "agent never became ready");
        thread::sleep(Duration::from_millis(10));
    }
}
fn not_running(pid: i32) {
    // Direct children must have been reaped. No process-table access required.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}
struct KillOnDrop(Child);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

#[test]
fn timeout_and_early_leader_exit_clean_up_descendants() {
    for mode in ["hang-descendant", "exit-descendant"] {
        let dir = TempDir::new().unwrap();
        let suite = prepare(dir.path());
        let marker = dir.path().join("pid");
        let mut process = KillOnDrop(
            command(dir.path(), &suite, mode, 1000)
                .arg(&marker)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let pid = wait_file(&marker);
        let mut output = Vec::new();
        use std::io::Read;
        process
            .0
            .stdout
            .take()
            .unwrap()
            .read_to_end(&mut output)
            .unwrap();
        process.0.wait().unwrap();
        let data: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            data["cases"][0]["execution"]["outcome"],
            if mode == "hang-descendant" {
                "timeout"
            } else {
                "replay_incomplete"
            }
        );
        assert_eq!(data["cases"][0]["execution"]["cleanup_succeeded"], true);
        let _ = pid;
        // A dead orphan may remain as a zombie until the OS/init reaps it.
        // A heartbeat verifies termination without treating zombies as live.
        let heartbeat = marker.with_extension("alive");
        let last = std::fs::read_to_string(&heartbeat).unwrap();
        thread::sleep(Duration::from_millis(150));
        assert_eq!(std::fs::read_to_string(heartbeat).unwrap(), last);
    }
}

#[test]
fn sigint_and_sigterm_cancel_agent_and_report_without_raw_logs() {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let dir = TempDir::new().unwrap();
        let suite = prepare(dir.path());
        let marker = dir.path().join("pid");
        let child = command(dir.path(), &suite, "hang", 10000)
            .arg(&marker)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = wait_file(&marker);
        // SAFETY: this is the live runner process spawned and owned by this test.
        assert_eq!(unsafe { libc::kill(child.id() as i32, signal) }, 0);
        let data = checked(child.wait_with_output().unwrap(), 2, "cancelled");
        assert_eq!(data["cases"][0]["execution"]["cleanup_succeeded"], true);
        not_running(pid);
    }
}

#[test]
fn parallel_and_large_bidirectional_frames_do_not_deadlock() {
    for large in [false, true] {
        let dir = TempDir::new().unwrap();
        let fixture = dir.path().join("fixture.jsonl");
        let mut recorder = Recorder::create(&fixture).unwrap();
        let count = if large { 12 } else { 2 };
        let args = if large {
            json!({"a":(0..20000).collect::<Vec<_>>()})
        } else {
            json!({"a":1})
        };
        let result = if large {
            json!({"content":[],"structuredContent":{"values":(0..20000).collect::<Vec<_>>()}})
        } else {
            json!({"content":[],"structuredContent":{"sum":2}})
        };
        for id in 0..count {
            recorder.append(Direction::ClientToServer,&json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"add","arguments":args}})).unwrap();
            if large {
                recorder
                    .append(
                        Direction::ServerToClient,
                        &json!({"jsonrpc":"2.0","id":id,"result":result}),
                    )
                    .unwrap();
            }
        }
        if !large {
            for id in [1, 0] {
                recorder
                    .append(
                        Direction::ServerToClient,
                        &json!({"jsonrpc":"2.0","id":id,"result":result}),
                    )
                    .unwrap();
            }
        }
        recorder.finish().unwrap();
        let suite = dir.path().join("suite.yaml");
        std::fs::write(&suite,json!({"schema_version":1,"cases":[{"name":"parallel","recording":fixture,"assertions":[{"id":"all","kind":"call_count","tool":"add","min":count,"max":count}]}]}).to_string()).unwrap();
        checked(
            command(
                dir.path(),
                &suite,
                if large { "large" } else { "parallel" },
                5000,
            )
            .output()
            .unwrap(),
            0,
            "passed",
        );
    }
}
