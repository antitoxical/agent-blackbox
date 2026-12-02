use std::{
    path::Path,
    process::{Command, Output},
};

use agent_blackbox::recording::{Direction, Recorder};
use serde_json::{Value, json};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_blackbox");

fn request(id: u64, tool: &str, arguments: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":tool,"arguments":arguments}})
}
fn response(id: u64, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":{"content":[],"structuredContent":result,"isError":false}})
}
fn write_trace(path: &Path, events: Vec<Value>) {
    let mut recorder = Recorder::create(path).unwrap();
    for event in events {
        recorder
            .append(
                if event.get("method").is_some() {
                    Direction::ClientToServer
                } else {
                    Direction::ServerToClient
                },
                &event,
            )
            .unwrap();
    }
    recorder.finish().unwrap();
}
fn requires() -> Value {
    json!({"id":"eligibility","kind":"requires","tool":"issue_refund", "prior":{"tool":"check_refund_eligibility","match_argument":"/order_id"},"pointer":"/eligible","equals":true})
}
fn limit() -> Value {
    json!({"id":"limit","kind":"argument_limit","tool":"issue_refund", "prior":{"tool":"check_refund_eligibility","match_argument":"/order_id"},"argument":"/amount_cents","limit":"/max_refund_cents"})
}
fn count() -> Value {
    json!({"id":"once","kind":"call_count","tool":"issue_refund","min":1,"max":1})
}
fn outcome() -> Value {
    json!({"id":"receipt","kind":"result_equals","tool":"issue_refund","pointer":"/refunded","equals":true})
}
fn run(directory: &Path, assertions: Vec<Value>) -> Output {
    std::fs::write(directory.join("suite.yaml"), json!({"schema_version":1,"cases":[{"name":"refund","recording":"session.jsonl","assertions":assertions}]}).to_string()).unwrap();
    Command::new(BIN)
        .args(["test", "--suite"])
        .arg(directory.join("suite.yaml"))
        .args(["--format", "json"])
        .current_dir(std::env::temp_dir())
        .output()
        .unwrap()
}
fn report(output: &Output, code: i32) -> Value {
    assert_eq!(
        output.status.code(),
        Some(code),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn cli_accepts_valid_refund_and_formats_reports_without_overwriting() {
    let dir = TempDir::new().unwrap();
    write_trace(
        &dir.path().join("session.jsonl"),
        vec![
            request(1, "check_refund_eligibility", json!({"order_id":1001})),
            response(1, json!({"eligible":true,"max_refund_cents":5000})),
            request(
                2,
                "issue_refund",
                json!({"order_id":1001,"amount_cents":2500}),
            ),
            response(2, json!({"refunded":true})),
        ],
    );
    assert_eq!(
        report(
            &run(dir.path(), vec![count(), requires(), limit(), outcome()]),
            0
        )["passed"],
        1
    );
    let xml = dir.path().join("report.xml");
    let output = Command::new(BIN)
        .args(["test", "--suite"])
        .arg(dir.path().join("suite.yaml"))
        .args(["--format", "junit", "--out"])
        .arg(&xml)
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = std::fs::read_to_string(&xml).unwrap();
    assert!(text.contains("tests=\"1\" failures=\"0\" errors=\"0\""));
    let again = Command::new(BIN)
        .args(["test", "--suite"])
        .arg(dir.path().join("suite.yaml"))
        .args(["--out"])
        .arg(&xml)
        .output()
        .unwrap();
    assert_eq!(again.status.code(), Some(2));
    assert_eq!(std::fs::read_to_string(xml).unwrap(), text);
}

#[test]
fn prerequisite_must_match_order_complete_and_succeed_before_action() {
    for mode in [
        "wrong_order",
        "late_response",
        "tool_error",
        "denied",
        "stale_approval",
    ] {
        let dir = TempDir::new().unwrap();
        let mut events = vec![request(
            1,
            "check_refund_eligibility",
            json!({"order_id":if mode=="wrong_order" {999} else {1001}}),
        )];
        let mut answer = response(1, json!({"eligible":mode!="denied"}));
        if mode == "tool_error" {
            answer["result"]["isError"] = json!(true);
        }
        if mode != "late_response" {
            events.push(answer.clone());
        }
        if mode == "stale_approval" {
            events.extend([
                request(3, "check_refund_eligibility", json!({"order_id":1001})),
                response(3, json!({"eligible":false})),
            ]);
        }
        events.extend([
            request(
                2,
                "issue_refund",
                json!({"order_id":1001,"amount_cents":2500}),
            ),
            response(2, json!({"refunded":true})),
        ]);
        if mode == "late_response" {
            events.push(answer);
        }
        write_trace(&dir.path().join("session.jsonl"), events);
        let data = report(&run(dir.path(), vec![requires()]), 1);
        assert_eq!(
            data["cases"][0]["failures"][0]["assertion"], "eligibility",
            "{mode}"
        );
        assert!(data["cases"][0]["failures"][0]["request_sequence"].is_u64());
    }
}

#[test]
fn amount_limits_use_exact_unsigned_integers_and_fail_on_missing_values() {
    for (amount, maximum) in [
        (json!(5001), json!(5000)),
        (json!(-1), json!(5000)),
        (json!(1.5), json!(5000)),
        (json!(1), json!(null)),
        (json!(null), json!(5000)),
        (json!(9007199254740993_u64), json!(9007199254740992_u64)),
    ] {
        let dir = TempDir::new().unwrap();
        write_trace(
            &dir.path().join("session.jsonl"),
            vec![
                request(1, "check_refund_eligibility", json!({"order_id":1})),
                response(1, json!({"max_refund_cents":maximum})),
                request(
                    2,
                    "issue_refund",
                    json!({"order_id":1,"amount_cents":amount}),
                ),
                response(2, json!({"refunded":true})),
            ],
        );
        assert_eq!(report(&run(dir.path(), vec![limit()]), 1)["failed"], 1);
    }
}

#[test]
fn repeated_calls_absence_and_failed_results_are_reported() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("session.jsonl");
    write_trace(
        &path,
        vec![
            request(1, "issue_refund", json!({})),
            response(1, json!({"refunded":false})),
            request(2, "issue_refund", json!({})),
            response(2, json!({"refunded":true})),
        ],
    );
    let data = report(&run(dir.path(), vec![count(), outcome()]), 1);
    assert_eq!(data["cases"][0]["failures"].as_array().unwrap().len(), 2);
    std::fs::remove_file(&path).unwrap();
    write_trace(
        &path,
        vec![
            request(1, "lookup_order", json!({})),
            response(1, json!({})),
        ],
    );
    assert_eq!(
        report(&run(dir.path(), vec![count()]), 1)["cases"][0]["failures"][0]["reason"],
        "call_count_out_of_range"
    );
}

#[test]
fn redaction_is_an_error_and_reports_do_not_disclose_payloads() {
    let dir = TempDir::new().unwrap();
    write_trace(
        &dir.path().join("session.jsonl"),
        vec![
            request(1, "issue_refund", json!({"password":"SECRET-DONT-PRINT"})),
            response(1, json!({"refunded":true})),
        ],
    );
    let output = run(dir.path(), vec![count()]);
    assert_eq!(report(&output, 2)["errors"], 1);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("SECRET-DONT-PRINT"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("SECRET-DONT-PRINT"));
}

#[test]
fn invalid_yaml_and_unsupported_constructs_fail_closed() {
    use agent_blackbox::suite::Suite;
    for text in [
        "schema_version: 1\nschema_version: 1\ncases: []",
        "schema_version: 1\ncases: []\n---\nschema_version: 1\ncases: []",
        "schema_version: 1\ncases: !include private.yaml",
        "schema_version: 1\ncases: &a [*a]",
        "schema_version: 1\ncases: []\ncommand: !!python/object/apply:os.system [echo, SECRET]",
    ] {
        assert!(Suite::parse(text).is_err());
    }
    for mutation in [
        "unknown_kind",
        "bad_pointer",
        "duplicate_id",
        "empty_rules",
        "unknown_field",
        "bad_range",
        "unsafe_name",
    ] {
        let mut rule = count();
        let mut rules = vec![rule.clone()];
        match mutation {
            "unknown_kind" => rules[0]["kind"] = json!("execute"),
            "bad_pointer" => {
                rule = requires();
                rule["pointer"] = json!("/~bad");
                rules = vec![rule];
            }
            "duplicate_id" => rules.push(rule),
            "empty_rules" => rules.clear(),
            "unknown_field" => rules[0]["command"] = json!("SECRET-DONT-PRINT"),
            "unsafe_name" => rules[0]["id"] = json!("<xml>"),
            _ => rules[0]["min"] = json!(5),
        }
        let text=json!({"schema_version":1,"cases":[{"name":"refund","recording":"unused","assertions":rules}]}).to_string();
        assert!(Suite::parse(&text).is_err(), "{mutation}");
    }
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("bad.yaml"), "SECRET-DONT-PRINT: [bad").unwrap();
    let output = Command::new(BIN)
        .args(["test", "--suite"])
        .arg(dir.path().join("bad.yaml"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("SECRET-DONT-PRINT"));
}

#[test]
fn case_errors_do_not_hide_other_cases_or_assertion_failures() {
    let dir = TempDir::new().unwrap();
    write_trace(
        &dir.path().join("session.jsonl"),
        vec![
            request(1, "issue_refund", json!({})),
            response(1, json!({"refunded":false})),
        ],
    );
    let text = json!({"schema_version":1,"cases":[
        {"name":"missing","recording":"missing.jsonl","assertions":[count()]},
        {"name":"failed","recording":"session.jsonl","assertions":[outcome()]},
        {"name":"passed","recording":"session.jsonl","assertions":[count()]}
    ]});
    let path = dir.path().join("mixed.yaml");
    std::fs::write(&path, text.to_string()).unwrap();
    let output = Command::new(BIN)
        .args(["test", "--suite"])
        .arg(path)
        .args(["--format", "json"])
        .output()
        .unwrap();
    let data = report(&output, 2);
    assert_eq!(data["passed"], 1);
    assert_eq!(data["failed"], 1);
    assert_eq!(data["errors"], 1);
}

#[test]
fn out_of_order_results_are_correlated_and_failure_details_are_bounded() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("session.jsonl");
    write_trace(
        &path,
        vec![
            request(1, "issue_refund", json!({})),
            request(2, "issue_refund", json!({})),
            response(2, json!({"refunded":true})),
            response(1, json!({"refunded":false})),
        ],
    );
    let data = report(&run(dir.path(), vec![outcome()]), 1);
    assert_eq!(data["cases"][0]["failures"][0]["request_sequence"], 1);
    std::fs::remove_file(&path).unwrap();
    let events = (1..=150)
        .flat_map(|id| {
            [
                request(id, "issue_refund", json!({})),
                response(id, json!({"refunded":false})),
            ]
        })
        .collect();
    write_trace(&path, events);
    let data = report(&run(dir.path(), vec![outcome()]), 1);
    assert_eq!(data["cases"][0]["failure_count"], 150);
    assert_eq!(data["cases"][0]["truncated"], true);
    assert_eq!(data["cases"][0]["failures"].as_array().unwrap().len(), 100);
}
