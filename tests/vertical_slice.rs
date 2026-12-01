use std::{
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

use agent_blackbox::{recording::Entry, replay};
use serde_json::{Value, json};
use tempfile::TempDir;

const BLACKBOX: &str = env!("CARGO_BIN_EXE_blackbox");
const FIXTURE: &str = env!("CARGO_BIN_EXE_mcp-fixture");

struct Peer {
    child: Child,
    input: Option<ChildStdin>,
    messages: Receiver<String>,
    errors: Option<thread::JoinHandle<String>>,
}

impl Peer {
    fn spawn(args: &[&str]) -> Self {
        let mut child = Command::new(BLACKBOX)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let (sender, messages) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if sender.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        let errors = Some(thread::spawn(move || {
            let mut s = String::new();
            stderr.read_to_string(&mut s).unwrap();
            s
        }));
        Self {
            child,
            input,
            messages,
            errors,
        }
    }

    fn record(path: &Path) -> Self {
        Self::spawn(&["record", "--out", path.to_str().unwrap(), "--", FIXTURE])
    }

    fn replay(path: &Path) -> Self {
        Self::spawn(&["replay", "--recording", path.to_str().unwrap()])
    }

    fn send(&mut self, value: &Value) {
        writeln!(self.input.as_mut().unwrap(), "{value}").unwrap();
        self.input.as_mut().unwrap().flush().unwrap();
    }

    fn receive(&self) -> Value {
        let line = self
            .messages
            .recv_timeout(Duration::from_secs(8))
            .expect("protocol response timed out");
        serde_json::from_str(&line).expect("stdout must contain only JSON-RPC")
    }

    fn finish(mut self, success: bool) -> String {
        self.input.take();
        let until = Instant::now() + Duration::from_secs(8);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < until, "child did not exit");
            thread::sleep(Duration::from_millis(10));
        };
        let errors = self.errors.take().unwrap().join().unwrap();
        assert_eq!(status.success(), success, "{errors}");
        errors
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

fn initialize(peer: &mut Peer, id: Value) {
    peer.send(&json!({"jsonrpc":"2.0","id":id,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}));
    let response = peer.receive();
    assert_eq!(response["id"], id);
    assert_eq!(response["result"]["protocolVersion"], "2025-11-25");
    peer.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    assert_eq!(peer.receive()["method"], "notifications/fixture/ready");
}

fn add(id: Value, a: i64, delay: u64) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"add","arguments":{"a":a,"b":2,"delay_ms":delay}}})
}

#[test]
fn record_inspect_replay_parallel_and_repeated_calls() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("session.jsonl");
    let mut record = Peer::record(&path);
    initialize(&mut record, json!(1));
    record.send(&json!({"jsonrpc":"2.0","id":"list","method":"tools/list"}));
    let tools = record.receive()["result"].clone();
    assert_eq!(tools["tools"][0]["name"], "add");
    record.send(&add(json!(2), 10, 160));
    record.send(&add(json!("2"), 20, 0));
    assert_eq!(record.receive()["id"], "2");
    assert_eq!(record.receive()["id"], 2);
    for _ in 0..2 {
        record.send(&add(json!(2), 30, 0));
        assert_eq!(record.receive()["result"]["structuredContent"]["sum"], 32.0);
    }
    assert!(record.finish(true).is_empty());

    let entries = replay::load(&path).unwrap();
    replay::ready(&entries).unwrap();
    assert!(entries.iter().all(|e| e.redacted == 0));
    let inspect = Command::new(BLACKBOX)
        .args(["inspect", "--recording", path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(inspect.status.success());
    let info: Value = serde_json::from_slice(&inspect.stdout).unwrap();
    assert_eq!(info["replayable"], true);
    assert_eq!(info["requests"], 6);
    assert!(!String::from_utf8_lossy(&inspect.stdout).contains("structuredContent"));

    let mut mock = Peer::replay(&path);
    initialize(&mut mock, json!("new-init"));
    mock.send(&json!({"method":"tools/list","id":500,"jsonrpc":"2.0"}));
    assert_eq!(mock.receive()["result"], tools);
    // Object keys reordered; IDs differ; numeric and string IDs are distinct.
    mock.send(&json!({"params":{"arguments":{"delay_ms":160,"b":2,"a":10},"name":"add"},"method":"tools/call","id":"slow","jsonrpc":"2.0"}));
    mock.send(&add(json!("fast"), 20, 0));
    assert_eq!(mock.receive()["id"], "fast");
    let slow = mock.receive();
    assert_eq!(slow["id"], "slow");
    assert_eq!(slow["result"]["structuredContent"]["sum"], 12.0);
    for id in ["repeat-1", "repeat-2"] {
        mock.send(&add(json!(id), 30, 0));
        assert_eq!(mock.receive()["id"], id);
    }
    assert!(mock.finish(true).is_empty());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn redaction_is_before_disk_and_does_not_change_live_wire() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("secret.jsonl");
    let secret = "sk-test-very-private-value";
    let mut record = Peer::record(&path);
    record.send(&json!({"jsonrpc":"2.0","id":secret,"method":"tools/call","params":{"name":"echo","arguments":{"text":format!("Bearer {secret}"),"nested":{"api_key":secret,"password":12345}}}}));
    let response = record.receive();
    assert_eq!(response["id"], secret);
    assert_eq!(
        response["result"]["content"][0]["text"],
        format!("Bearer {secret}")
    );
    record.finish(true);
    let bytes = std::fs::read_to_string(&path).unwrap();
    assert!(!bytes.contains(secret));
    assert!(!bytes.contains("12345"));
    assert!(!bytes.contains("fixture stderr"));
    assert!(bytes.contains("[REDACTED]"));
    let entries = replay::load(&path).unwrap();
    assert!(
        replay::ready(&entries)
            .unwrap_err()
            .to_string()
            .contains("redacted")
    );
    let mock = Peer::replay(&path);
    assert!(mock.finish(false).contains("no secret substitution"));
}

fn small_recording(path: &Path) {
    let mut record = Peer::record(path);
    record.send(&add(json!(1), 5, 0));
    record.receive();
    record.finish(true);
}

#[test]
fn mismatches_unknown_methods_and_extra_repetitions_are_refused() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("small.jsonl");
    small_recording(&path);
    for request in [
        add(json!(99), 6, 0),
        json!({"jsonrpc":"2.0","id":99,"method":"unknown"}),
    ] {
        let mut mock = Peer::replay(&path);
        mock.send(&request);
        let response = mock.receive();
        assert_eq!(response["id"], 99);
        assert_eq!(response["error"]["code"], -32001);
        mock.finish(false);
    }
    let mut mock = Peer::replay(&path);
    mock.send(&add(json!(9), 5, 0));
    mock.receive();
    mock.send(&add(json!(10), 5, 0));
    assert_eq!(mock.receive()["error"]["code"], -32001);
    mock.finish(false);
    assert!(
        Peer::replay(&path)
            .finish(false)
            .contains("before recording was consumed")
    );
}

#[test]
fn existing_recording_is_never_overwritten() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("existing.jsonl");
    std::fs::write(&path, "keep me").unwrap();
    Peer::record(&path).finish(false);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "keep me");
}

#[test]
fn duplicate_pending_ids_are_refused_as_ambiguous() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("parallel.jsonl");
    let mut record = Peer::record(&path);
    record.send(&add(json!(1), 1, 150));
    record.send(&add(json!(2), 2, 0));
    record.receive();
    record.receive();
    record.finish(true);
    let mut mock = Peer::replay(&path);
    mock.send(&add(json!("same"), 1, 150));
    mock.send(&add(json!("same"), 2, 0));
    assert_eq!(mock.receive()["error"]["code"], -32001);
    assert!(mock.finish(false).contains("ambiguous"));
}

#[test]
fn malformed_recordings_and_incomplete_sessions_fail_closed() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("session.jsonl");
    small_recording(&path);
    let entries = replay::load(&path).unwrap();
    for mutation in 0..5 {
        let mut changed = entries.clone();
        match mutation {
            0 => changed[1].sequence = 8,
            1 => changed[1].request_sequence = Some(8),
            2 => changed[1].session_id = uuid::Uuid::new_v4().to_string(),
            3 => changed[0].schema_version = 999,
            _ => {
                changed.pop();
            }
        }
        write_entries(&path, &changed);
        assert!(replay::load(&path).is_err());
    }
    std::fs::write(&path, "{bad secret json}\n").unwrap();
    let errors = Peer::replay(&path).finish(false);
    assert!(!errors.contains("bad secret"));
}

fn write_entries(path: &Path, entries: &[Entry]) {
    let mut file = std::fs::File::create(path).unwrap();
    for entry in entries {
        writeln!(file, "{}", serde_json::to_string(entry).unwrap()).unwrap();
    }
}

#[test]
fn child_exit_with_open_client_stdin_does_not_hang() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("exit.jsonl");
    let mut peer = Peer::spawn(&[
        "record",
        "--out",
        path.to_str().unwrap(),
        "--",
        FIXTURE,
        "--exit-immediately",
    ]);
    let until = Instant::now() + Duration::from_secs(4);
    loop {
        if peer.child.try_wait().unwrap().is_some() {
            break;
        }
        assert!(
            Instant::now() < until,
            "proxy hung on stdin after server exit"
        );
        thread::sleep(Duration::from_millis(10));
    }
    peer.finish(true);
}

#[test]
fn replay_never_relaunches_original_server() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("session.jsonl");
    let marker = directory.path().join("launched");
    let mut record = Peer::spawn(&[
        "record",
        "--out",
        path.to_str().unwrap(),
        "--",
        FIXTURE,
        "--launch-marker",
        marker.to_str().unwrap(),
    ]);
    record.send(&add(json!(1), 5, 0));
    record.receive();
    record.finish(true);
    assert!(marker.exists());
    std::fs::remove_file(&marker).unwrap();
    let mut mock = Peer::replay(&path);
    mock.send(&add(json!(99), 5, 0));
    assert_eq!(mock.receive()["id"], 99);
    mock.finish(true);
    assert!(!marker.exists(), "replay launched the original server");
}

#[test]
fn legacy_server_requests_are_proxied_but_replay_refuses_them() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("reverse.jsonl");
    let mut record = Peer::spawn(&[
        "record",
        "--out",
        path.to_str().unwrap(),
        "--",
        FIXTURE,
        "--server-request",
    ]);
    let reverse = record.receive();
    assert_eq!(reverse["id"], "server-1");
    record.send(&json!({"jsonrpc":"2.0","id":"server-1","result":{}}));
    record.send(&add(json!("server-1"), 4, 0));
    assert_eq!(record.receive()["result"]["structuredContent"]["sum"], 6.0);
    record.finish(true);
    assert!(
        Peer::replay(&path)
            .finish(false)
            .contains("server-initiated")
    );
}

#[test]
fn server_shutdown_has_a_deadline() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("hung.jsonl");
    let peer = Peer::spawn(&[
        "record",
        "--out",
        path.to_str().unwrap(),
        "--",
        FIXTURE,
        "--hang",
    ]);
    assert!(peer.finish(false).contains("timed out"));
}

#[test]
fn large_bidirectional_frames_do_not_deadlock() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("large.jsonl");
    let mut record = Peer::record(&path);
    let text = "x".repeat(128 * 1024);
    for id in 0..12 {
        record.send(&json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"echo","arguments":{"text":text}}}));
    }
    let mut ids = std::collections::HashSet::new();
    for _ in 0..12 {
        let response = record.receive();
        assert_eq!(response["result"]["content"][0]["text"], text);
        ids.insert(response["id"].as_i64().unwrap());
    }
    assert_eq!(ids.len(), 12);
    record.finish(true);
    assert!(std::fs::metadata(path).unwrap().len() < 32 * 1024);
}

#[test]
fn truncated_lines_and_non_json_protocol_data_are_rejected() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("session.jsonl");
    small_recording(&path);
    let mut contents = std::fs::read(&path).unwrap();
    contents.pop();
    std::fs::write(&path, contents).unwrap();
    assert!(
        replay::load(&path)
            .unwrap_err()
            .to_string()
            .contains("unterminated")
    );
    let path = directory.path().join("invalid.jsonl");
    let mut record = Peer::record(&path);
    writeln!(record.input.as_mut().unwrap(), "secret invalid JSON").unwrap();
    let errors = record.finish(false);
    assert!(errors.contains("invalid JSON"));
    assert!(!errors.contains("secret invalid"));
    assert!(std::fs::read(path).unwrap().is_empty());
}

#[test]
fn duplicate_json_keys_are_rejected_in_requests_and_recordings() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("duplicate.jsonl");
    let mut record = Peer::record(&path);
    writeln!(
        record.input.as_mut().unwrap(),
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"method\":\"secret\"}}"
    )
    .unwrap();
    assert!(record.finish(false).contains("ambiguous"));
    let path = directory.path().join("session.jsonl");
    small_recording(&path);
    let contents =
        std::fs::read_to_string(&path)
            .unwrap()
            .replacen("\"sum\":", "\"sum\":999,\"sum\":", 1);
    std::fs::write(&path, contents).unwrap();
    assert!(replay::load(&path).is_err());
}
