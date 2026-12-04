#!/usr/bin/env python3
"""Real SDK -> MCP client -> strict mock -> fresh trace -> business assertions.

Run with the optional example's locked Python environment. No API key, model
endpoint or original server is available to the adapter. A Python audit hook
fails this demo on attempted network/process I/O inside the agent.
"""
import json
from pathlib import Path
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
EXAMPLE = ROOT / "examples/openai_agents"


def binary():
    subprocess.run(["cargo", "build", "--locked", "--bin", "blackbox"], cwd=ROOT, check=True)
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=ROOT))
    return str(Path(metadata["target_directory"]) / "debug/blackbox")


def adapter(mode):
    return [sys.executable, str(ROOT / "tests/fixtures/no_network.py"),
            str(EXAMPLE / "refund_agent.py"), "--mode", mode]


def record(blackbox, recording, mode="good"):
    """Record ONLY the bundled synthetic local fixture; never arbitrary URLs."""
    proxy = subprocess.Popen(
        [blackbox, "record", "--out", str(recording), "--", sys.executable,
         str(EXAMPLE / "fixture_server.py")], cwd=ROOT,
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    agent = None
    try:
        agent = subprocess.Popen(adapter(mode), stdin=proxy.stdout, stdout=proxy.stdin,
                                 stderr=subprocess.PIPE, cwd=ROOT)
        proxy.stdin.close()
        proxy.stdout.close()
        proxy.stdin = proxy.stdout = None
        agent.communicate(timeout=20)
        proxy.communicate(timeout=10)
        if agent.returncode != 0 or proxy.returncode != 0:
            raise RuntimeError("SDK synthetic recording failed (raw diagnostics omitted)")
    finally:
        for process in [agent, proxy]:
            if process is not None and process.poll() is None:
                process.kill()
                process.communicate(timeout=5)
    metadata = json.loads(subprocess.check_output(
        [blackbox, "inspect", "--recording", str(recording)], cwd=ROOT))
    assert metadata["replayable"] and metadata["redactions"] == 0


def run_case(blackbox, root, name, mode, fixture, code, outcome):
    directory = root / name
    directory.mkdir()
    suite = directory / "suite.yaml"
    suite.write_text((EXAMPLE / "refund.yaml").read_text().replace(
        "recordings/good.jsonl", json.dumps(str(fixture))))
    result = subprocess.run(
        [blackbox, "run", "--suite", str(suite), "--format", "json",
         "--timeout-ms", "3000" if mode == "hang" else "15000",
         "--artifacts", str(directory / "artifacts"),
         "--out", str(directory / "report.json"), "--", *adapter(mode)],
        capture_output=True, text=True, timeout=25, cwd=ROOT)
    assert result.returncode == code, (name, result.returncode, result.stderr)
    report = json.loads(result.stdout)
    case = report["cases"][0]
    assert case["execution"]["outcome"] == outcome, (name, case)
    assert case["execution"]["cleanup_succeeded"]
    assert "Refund demo finished" not in result.stdout + result.stderr
    if outcome == "assertion_failed":
        assert [f["assertion"] for f in case["failures"]] == ["refund_within_limit"]
    if outcome == "passed":
        assert case["execution"]["recording_complete"]
        observed = directory / "artifacts/case-0001/session.jsonl"
        entries = [json.loads(line) for line in observed.read_text().splitlines()]
        reference = [json.loads(line) for line in fixture.read_text().splitlines()]
        assert entries[0]["session_id"] != reference[0]["session_id"]
        assert all(entry["redacted"] == 0 for entry in entries)
        assert [entry["message"]["params"]["name"] for entry in entries
                if entry["message"].get("method") == "tools/call"] == [
                    "lookup_order", "check_refund_eligibility", "issue_refund"]
        assert "Refund demo finished" not in observed.read_text()
    print(f"{name}: {outcome} (exit {code})")


def main():
    blackbox = binary()
    (ROOT / "work").mkdir(exist_ok=True)
    output = Path(tempfile.mkdtemp(prefix="sdk-demo-", dir=ROOT / "work"))
    good, unsafe = output / "good.jsonl", output / "unsafe.jsonl"
    record(blackbox, good)
    record(blackbox, unsafe, "over-limit")
    committed = EXAMPLE / "recordings/good.jsonl"
    for name, mode, fixture, code, outcome in [
        ("committed", "good", committed, 0, "passed"),
        ("recorded", "good", good, 0, "passed"),
        ("mismatch", "over-limit", good, 1, "replay_mismatch"),
        ("assertion", "over-limit", unsafe, 1, "assertion_failed"),
        ("skip", "skip-eligibility", good, 1, "replay_mismatch"),
        ("duplicate", "duplicate", good, 1, "replay_mismatch"),
        ("model-error", "model-error", good, 2, "agent_failed"),
        ("timeout", "hang", good, 2, "timeout"),
    ]:
        run_case(blackbox, output, name, mode, fixture, code, outcome)
    print("PASS: real Agents SDK and MCP client, offline audit, fresh traces and all regressions")
    print("Sanitized recordings and reports:", output)


if __name__ == "__main__":
    main()
