#!/usr/bin/env python3
"""Build authored text -> strict mock -> real SDK -> fresh public observations."""
import json
from pathlib import Path
import subprocess
import tempfile

from openai_agents_demo import EXAMPLE, ROOT, adapter, binary

SPEC = EXAMPLE / "refund-text.fixture.yaml"


def build(blackbox, spec, output):
    result = subprocess.run([blackbox, "fixture", "build", "--spec", str(spec), "--out", str(output)],
                            capture_output=True, text=True, timeout=10, cwd=ROOT)
    assert result.returncode == 0, result.stderr
    assert json.loads(result.stdout)["origin"] == "synthetic"


def comparable(path):
    return [{key: entry[key] for key in ["schema_version", "sequence", "direction", "request_sequence", "redacted", "message", "provenance"]}
            for entry in [json.loads(line) for line in path.read_text().splitlines()]]


def main():
    blackbox = binary()
    (ROOT / "work").mkdir(exist_ok=True)
    root = Path(tempfile.mkdtemp(prefix="fixture-demo-", dir=ROOT / "work"))
    good = root / "good.jsonl"
    build(blackbox, SPEC, good)
    # The committed example must be reproducible from its authored spec.
    committed = EXAMPLE / "recordings/refund-text.jsonl"
    assert comparable(good) == comparable(committed)
    unsafe_spec = root / "unsafe.fixture.yaml"
    unsafe_spec.write_text(SPEC.read_text().replace("amount_cents: 2500", "amount_cents: 5001"))
    unsafe = root / "unsafe.jsonl"
    build(blackbox, unsafe_spec, unsafe)
    for name, mode, fixture, reason, code, outcome in [
        ("committed", "good", committed, "Item arrived damaged", 0, "passed"),
        ("compiled", "good", good, "Item arrived damaged", 0, "passed"),
        ("amount-mismatch", "over-limit", good, "Item arrived damaged", 1, "replay_mismatch"),
        ("private-text", "good", good, "UNEXPECTED-PRIVATE-TEXT", 1, "replay_mismatch"),
        ("invariant", "over-limit", unsafe, "Item arrived damaged", 1, "assertion_failed"),
    ]:
        directory = root / name
        directory.mkdir()
        suite = directory / "suite.yaml"
        suite.write_text((EXAMPLE / "refund-text.yaml").read_text().replace(
            "recordings/refund-text.jsonl", json.dumps(str(fixture))))
        result = subprocess.run([blackbox, "run", "--suite", str(suite), "--format", "json",
                                 "--timeout-ms", "15000", "--artifacts", str(directory / "artifacts"),
                                 "--out", str(directory / "report.json"), "--", *adapter(mode),
                                 "--text", "--reason", reason], capture_output=True, text=True, timeout=20, cwd=ROOT)
        assert result.returncode == code, (name, result.stderr)
        report = json.loads(result.stdout)
        case = report["cases"][0]
        assert case["execution"]["outcome"] == outcome and case["execution"]["cleanup_succeeded"]
        trace = directory / "artifacts/case-0001/session.jsonl"
        entries = [json.loads(line) for line in trace.read_text().splitlines()]
        assert "UNEXPECTED-PRIVATE-TEXT" not in trace.read_text() + result.stdout + result.stderr
        assert all(e["schema_version"] == 2 and e["provenance"]["kind"] == "synthetic_observation" for e in entries)
        reference_session = json.loads(fixture.read_text().splitlines()[0])["session_id"]
        assert entries[0]["session_id"] != reference_session
        assert all(e["provenance"]["fixture_session_id"] == reference_session for e in entries)
        if outcome != "replay_mismatch":
            assert all(e["redacted"] == 0 for e in entries)
            assert "ORDER-DEMO-1001" in trace.read_text() and "Item arrived damaged" in trace.read_text()
            assert case["execution"]["recording_complete"]
        else:
            assert entries[-1]["redacted"] >= 2
            assert entries[-1]["provenance"]["public_strings"] == []
        if outcome == "assertion_failed":
            assert [f["assertion"] for f in case["failures"]] == ["refund_within_limit"]
        print(f"{name}: {outcome} (exit {code})")
    print("PASS: authored text, provenance, fresh observations, strict refusal and business invariants")
    print("Fixtures and reports:", root)


if __name__ == "__main__":
    main()
