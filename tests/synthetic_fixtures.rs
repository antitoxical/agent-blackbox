use agent_blackbox::{
    fixture, protocol,
    recording::{Direction, Recorder},
    replay,
};
use serde_json::{Value, json};
use std::{
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_blackbox");
const ROOT: &str = env!("CARGO_MANIFEST_DIR");

fn spec() -> Value {
    json!({"schema_version":1,"origin":"synthetic","name":"text_case","events":[
        {"direction":"client_to_server","public_strings":["/params/arguments/order_id","/params/arguments/reason"],
         "message":{"jsonrpc":"2.0","id":"PRIVATE-AUTHOR-ID","method":"tools/call","params":{"name":"issue_refund","arguments":{"order_id":"ORDER-DEMO-1001","reason":"Item arrived damaged"}}}},
        {"direction":"server_to_client","public_strings":["/result/structuredContent/status"],
         "message":{"jsonrpc":"2.0","id":"PRIVATE-AUTHOR-ID","result":{"content":[],"structuredContent":{"status":"completed"},"isError":false}}}
    ]})
}

fn builder(directory: &Path, text: &str) -> Command {
    let path = directory.join("spec.yaml");
    std::fs::write(&path, text).unwrap();
    let mut command = Command::new(BIN);
    command
        .args(["fixture", "build", "--spec"])
        .arg(path)
        .arg("--out")
        .arg(directory.join("session.jsonl"));
    command
}

fn build(directory: &Path, spec: &Value) -> std::path::PathBuf {
    let result = builder(directory, &spec.to_string()).output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let summary: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(summary["schema_version"], 2);
    assert_eq!(summary["origin"], "synthetic");
    assert!(!String::from_utf8_lossy(&result.stdout).contains("ORDER-DEMO"));
    directory.join("session.jsonl")
}

fn run_replay(path: &Path, messages: &[Value]) -> Output {
    let mut child = Command::new(BIN)
        .args(["replay", "--recording"])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for message in messages {
        writeln!(stdin, "{message}").unwrap();
    }
    drop(stdin);
    child.wait_with_output().unwrap()
}

#[test]
fn compiler_inspect_replay_and_assertions_preserve_explicit_public_text() {
    let dir = TempDir::new().unwrap();
    let mut data = spec();
    data["events"][0]["message"]["params"]["arguments"]["a/b~c"] =
        json!("Unicode: возврат\nsecond line");
    data["events"][0]["public_strings"]
        .as_array_mut()
        .unwrap()
        .push(json!("/params/arguments/a~1b~0c"));
    let path = build(dir.path(), &data);
    let entries = replay::load(&path).unwrap();
    assert!(
        entries
            .iter()
            .all(|e| e.schema_version == 2 && e.redacted == 0 && e.timestamp == 0)
    );
    assert!(
        !std::fs::read_to_string(&path)
            .unwrap()
            .contains("PRIVATE-AUTHOR-ID")
    );
    let inspected = Command::new(BIN)
        .args(["inspect", "--recording"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(inspected.status.success());
    let metadata: Value = serde_json::from_slice(&inspected.stdout).unwrap();
    assert_eq!(metadata["origin"], "synthetic");
    assert_eq!(metadata["replayable"], true);
    assert!(!String::from_utf8_lossy(&inspected.stdout).contains("ORDER-DEMO"));
    let mut request = data["events"][0]["message"].clone();
    request["id"] = json!(999);
    let output = run_replay(&path, &[request.clone()]);
    assert!(output.status.success());
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["id"], 999);
    assert_eq!(
        response["result"]["structuredContent"]["status"],
        "completed"
    );
    request["params"]["arguments"]["reason"] = json!("UNEXPECTED-PRIVATE-TEXT");
    let mismatch = run_replay(&path, &[request]);
    assert_eq!(mismatch.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&mismatch.stdout).contains("UNEXPECTED-PRIVATE-TEXT"));
    let suite = suite(dir.path(), &path);
    assert!(
        Command::new(BIN)
            .args(["test", "--suite"])
            .arg(suite)
            .output()
            .unwrap()
            .status
            .success()
    );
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
fn invalid_or_sensitive_specs_never_create_output_or_echo_payloads() {
    let base = spec();
    let mut variants = Vec::new();
    for path in [
        "",
        "/id",
        "/params/arguments/*",
        "/params/~2",
        "/params/arguments/missing",
    ] {
        let mut data = base.clone();
        data["events"][0]["public_strings"][0] = json!(path);
        variants.push(data.to_string());
    }
    for key in ["recording", "include", "command", "env", "provenance"] {
        let mut data = base.clone();
        data[key] = json!("PRIVATE-SENTINEL");
        variants.push(data.to_string());
    }
    for (key, value) in [
        ("origin", json!("recorded")),
        ("schema_version", json!(3)),
        ("events", json!([])),
    ] {
        let mut data = base.clone();
        data[key] = value;
        variants.push(data.to_string());
    }
    let mut undeclared = base.clone();
    undeclared["events"][0]["public_strings"] = json!([]);
    variants.push(undeclared.to_string());
    let mut duplicate = base.clone();
    duplicate["events"][0]["public_strings"]
        .as_array_mut()
        .unwrap()
        .push(json!("/params/arguments/reason"));
    variants.push(duplicate.to_string());
    let mut numeric = base.clone();
    numeric["events"][0]["message"]["params"]["arguments"]["reason"] = json!(4);
    variants.push(numeric.to_string());
    let mut marker = base.clone();
    marker["events"][0]["message"]["params"]["arguments"]["reason"] =
        json!("PRIVATE-SENTINEL [REDACTED]");
    variants.push(marker.to_string());
    for key in ["api_key", "Authorization", "password"] {
        let mut secret = base.clone();
        secret["events"][0]["message"]["params"]["arguments"][key] = json!("PRIVATE-SENTINEL");
        secret["events"][0]["public_strings"]
            .as_array_mut()
            .unwrap()
            .push(json!(format!("/params/arguments/{key}")));
        variants.push(secret.to_string());
    }
    variants.extend([
        "schema_version: 1\norigin: synthetic\nname: text\nevents: &x []".into(),
        "schema_version: 1\norigin: synthetic\nname: text\nevents: !include private.yaml".into(),
        "schema_version: 1\norigin: synthetic\nname: text\nevents: []\n---\nPRIVATE-SENTINEL"
            .into(),
        base.to_string()
            .replace("\"arguments\":{", "\"arguments\":{\"x\":1,\"x\":2,"),
        "x".repeat(1024 * 1024 + 1),
    ]);
    for text in variants {
        let dir = TempDir::new().unwrap();
        let output = builder(dir.path(), &text).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "spec unexpectedly accepted");
        assert!(!dir.path().join("session.jsonl").exists());
        assert!(!String::from_utf8_lossy(&output.stdout).contains("PRIVATE-SENTINEL"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("PRIVATE-SENTINEL"));
    }
}

#[test]
fn known_environment_secret_cannot_be_declared_public() {
    let dir = TempDir::new().unwrap();
    let mut data = spec();
    data["events"][0]["message"]["params"]["arguments"]["reason"] =
        json!("PRIVATE-ENV-SECRET-92847");
    let output = builder(dir.path(), &data.to_string())
        .env("BLACKBOX_TEST_TOKEN", "PRIVATE-ENV-SECRET-92847")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(!dir.path().join("session.jsonl").exists());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("PRIVATE-ENV-SECRET-92847"));

    let another = TempDir::new().unwrap();
    let path = build(another.path(), &spec());
    let output = Command::new(BIN)
        .args(["inspect", "--recording"])
        .arg(path)
        .env("BLACKBOX_TEST_TOKEN", "Item arrived damaged")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Item arrived damaged"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("Item arrived damaged"));
}

#[test]
fn live_recorder_keeps_schema_v1_and_redacts_authored_text() {
    let dir = TempDir::new().unwrap();
    let entries = fixture::compile(&spec().to_string()).unwrap();
    let path = dir.path().join("live.jsonl");
    let mut recorder = Recorder::create(&path).unwrap();
    for entry in entries {
        recorder.append(entry.direction, &entry.message).unwrap();
    }
    recorder.finish().unwrap();
    let entries = replay::load(&path).unwrap();
    assert!(
        entries
            .iter()
            .all(|e| e.schema_version == 1 && e.provenance.is_none())
    );
    assert!(entries.iter().any(|e| e.redacted > 0));
    assert!(replay::ready(&entries).is_err());
    assert!(
        !std::fs::read_to_string(path)
            .unwrap()
            .contains("ORDER-DEMO-1001")
    );
}

#[test]
fn invalid_correlations_envelopes_and_unsupported_interactions_fail_closed() {
    let base = spec();
    let mut variants = Vec::new();
    let mut data = base.clone();
    data["events"].as_array_mut().unwrap().pop();
    variants.push(data);
    let mut data = base.clone();
    data["events"][1]["message"]["id"] = json!("unknown");
    variants.push(data);
    let mut data = base.clone();
    data["events"]
        .as_array_mut()
        .unwrap()
        .insert(1, base["events"][0].clone());
    variants.push(data);
    let mut data = base.clone();
    data["events"][0]["message"]["id"] = json!(1.5);
    variants.push(data);
    let mut data = base.clone();
    data["events"][0]["message"]["jsonrpc"] = json!("1.0");
    variants.push(data);
    let mut data = base.clone();
    data["events"][0]["message"]["params"]["requestId"] = json!(1);
    variants.push(data);
    let mut data = base.clone();
    data["events"][0]["direction"] = json!("server_to_client");
    data["events"][1]["direction"] = json!("client_to_server");
    variants.push(data);
    for data in variants {
        assert!(fixture::compile(&data.to_string()).is_err());
    }
}

#[test]
fn output_and_spec_are_never_overwritten() {
    let dir = TempDir::new().unwrap();
    let path = build(dir.path(), &spec());
    let before = std::fs::read(&path).unwrap();
    assert_eq!(
        builder(dir.path(), &spec().to_string())
            .output()
            .unwrap()
            .status
            .code(),
        Some(2)
    );
    assert_eq!(std::fs::read(path).unwrap(), before);
    let source = dir.path().join("spec.yaml");
    let before = std::fs::read(&source).unwrap();
    assert_eq!(
        Command::new(BIN)
            .args(["fixture", "build", "--spec"])
            .arg(&source)
            .arg("--out")
            .arg(&source)
            .output()
            .unwrap()
            .status
            .code(),
        Some(2)
    );
    assert_eq!(std::fs::read(source).unwrap(), before);
}

#[test]
fn schema_and_provenance_tampering_is_rejected() {
    let dir = TempDir::new().unwrap();
    let path = build(dir.path(), &spec());
    let entries: Vec<Value> = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let mut variants = Vec::new();
    for (key, value) in [
        ("schema_version", json!(3)),
        ("schema_version", json!(1)),
        ("provenance", Value::Null),
        ("timestamp", json!(123)),
        ("redacted", json!(1)),
    ] {
        let mut bad = entries.clone();
        bad[0][key] = value;
        variants.push(bad);
    }
    let mut bad = entries.clone();
    bad[1]["provenance"]["name"] = json!("different");
    variants.push(bad);
    let mut bad = entries.clone();
    bad[0]["provenance"]["public_strings"] = json!([]);
    variants.push(bad);
    let mut bad = entries.clone();
    bad[0]["message"]["params"]["arguments"]["reason"] = json!("[REDACTED]");
    variants.push(bad);
    let mut bad = entries.clone();
    bad[0]["provenance"]["kind"] = json!("recorded");
    variants.push(bad);
    for entries in variants {
        let path = dir.path().join("bad.jsonl");
        std::fs::write(
            &path,
            entries.iter().map(|e| format!("{e}\n")).collect::<String>(),
        )
        .unwrap();
        assert!(replay::load(&path).is_err());
    }
}

#[test]
fn parallel_and_repeated_calls_keep_typed_ids_and_transcript_order() {
    let mut data = spec();
    let mut a = data["events"][0].clone();
    a["message"]["id"] = json!(1);
    let mut b = a.clone();
    b["message"]["id"] = json!("1");
    let mut ra = data["events"][1].clone();
    ra["message"]["id"] = json!(1);
    let mut rb = ra.clone();
    rb["message"]["id"] = json!("1");
    data["events"] = json!([a, b, rb, ra, a, ra]);
    let dir = TempDir::new().unwrap();
    let path = build(dir.path(), &data);
    let mut first = data["events"][0]["message"].clone();
    first["id"] = json!("live");
    let mut second = first.clone();
    second["id"] = json!(9);
    let output = run_replay(&path, &[first.clone(), second, first]);
    assert!(output.status.success());
    let responses: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        responses
            .iter()
            .map(|v| v["id"].clone())
            .collect::<Vec<_>>(),
        vec![json!(9), json!("live"), json!("live")]
    );
}

fn suite(directory: &Path, recording: &Path) -> std::path::PathBuf {
    let path = directory.join("suite.yaml");
    std::fs::write(&path, json!({"schema_version":1,"cases":[{"name":"text","recording":recording,"assertions":[
        {"id":"once","kind":"call_count","tool":"issue_refund","min":1,"max":1},
        {"id":"status","kind":"result_equals","tool":"issue_refund","pointer":"/status","equals":"completed"}
    ]}]}).to_string()).unwrap();
    path
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn runner_only_preserves_text_after_full_match_and_marks_new_observations() {
    for matched in [true, false] {
        let dir = TempDir::new().unwrap();
        let fixture = build(dir.path(), &spec());
        let suite = suite(dir.path(), &fixture);
        let output = Command::new(BIN)
            .args(["run", "--suite"])
            .arg(&suite)
            .args(["--format", "json", "--artifacts"])
            .arg(dir.path().join("artifacts"))
            .args(["--", "python3"])
            .arg(Path::new(ROOT).join("tests/fixtures/text_agent.py"))
            .arg(if matched {
                "Item arrived damaged"
            } else {
                "UNEXPECTED-PRIVATE-TEXT"
            })
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(if matched { 0 } else { 1 }));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("UNEXPECTED-PRIVATE-TEXT"));
        let observed = dir.path().join("artifacts/case-0001/session.jsonl");
        let bytes = std::fs::read_to_string(&observed).unwrap();
        assert!(
            !bytes.contains("UNEXPECTED-PRIVATE-TEXT") && !bytes.contains("PRIVATE-REQUEST-ID")
        );
        if matched {
            let entries = replay::load(&observed).unwrap();
            assert_ne!(
                entries[0].session_id,
                replay::load(&fixture).unwrap()[0].session_id
            );
            assert!(entries.iter().all(|e| e.redacted == 0
                && e.provenance.as_ref().unwrap().kind() == "synthetic_observation"));
            assert_eq!(
                entries[0].provenance.as_ref().unwrap().fixture_session_id(),
                Some(replay::load(&fixture).unwrap()[0].session_id.as_str())
            );
            assert_eq!(entries[0].direction, Direction::ClientToServer);
            assert_eq!(
                entries[0].message["params"]["arguments"]["order_id"],
                "ORDER-DEMO-1001"
            );
            assert!(
                Command::new(BIN)
                    .args(["test", "--suite"])
                    .arg(crate::suite(dir.path(), &observed))
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        } else {
            // Even the unchanged order ID gets no partial-match permission.
            assert!(!bytes.contains("ORDER-DEMO-1001"));
            let entry: Value = serde_json::from_str(bytes.lines().next().unwrap()).unwrap();
            assert!(entry["redacted"].as_u64().unwrap() >= 2);
            assert_eq!(entry["provenance"]["public_strings"], json!([]));
        }
    }
}

#[test]
fn authored_request_comparison_still_ignores_only_top_level_id() {
    let entries = fixture::compile(&spec().to_string()).unwrap();
    let mut mock = replay::Replay::new(entries.clone()).unwrap();
    let mut request = entries[0].message.clone();
    request["id"] = json!(2);
    assert_eq!(
        protocol::signature(&request),
        protocol::signature(&entries[0].message)
    );
    request["extra"] = json!(true);
    assert!(mock.accept(&request).is_err());
}
