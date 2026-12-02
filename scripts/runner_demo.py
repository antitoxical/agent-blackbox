#!/usr/bin/env python3
"""Exercise the complete agent -> strict mock -> observed trace -> assertions path."""
import json
from pathlib import Path
import runpy
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]


def main():
    subprocess.run(["cargo", "build", "--locked", "--bin", "blackbox"], cwd=ROOT, check=True)
    metadata = json.loads(subprocess.check_output(["cargo", "metadata", "--locked", "--no-deps",
                                                  "--format-version", "1"], cwd=ROOT))
    binary = str(Path(metadata["target_directory"]) / "debug" / "blackbox")
    (ROOT / "work").mkdir(exist_ok=True)
    output = Path(tempfile.mkdtemp(prefix="run-demo-", dir=ROOT / "work"))
    template = (ROOT / "examples" / "refund.yaml").read_text()
    # Deliberately unsafe LOCAL reference data makes replay match but must NOT
    # make the business assertion pass. No live server is started by run.
    bad = output / "unsafe-fixture.jsonl"
    runpy.run_path(str(ROOT / "scripts" / "refund_demo.py"), run_name="fixture")["record_agent"](binary, "over-limit", bad)
    for name, mode, fixture, code, reason in [
        ("good", "good", ROOT / "examples/refund/recordings/good.jsonl", 0, "passed"),
        ("mismatch", "over-limit", ROOT / "examples/refund/recordings/good.jsonl", 1, "replay_mismatch"),
        ("assertion", "over-limit", bad, 1, "assertion_failed"),
        ("timeout", "hang", ROOT / "examples/refund/recordings/good.jsonl", 2, "timeout"),
        ("crash", "crash", ROOT / "examples/refund/recordings/good.jsonl", 2, "agent_failed"),
    ]:
        directory = output / name
        directory.mkdir()
        suite = directory / "suite.yaml"
        suite.write_text(template.replace("refund/recordings/good.jsonl", json.dumps(str(fixture))))
        result = subprocess.run([binary, "run", "--suite", str(suite), "--format", "json",
                                 "--timeout-ms", "300" if mode == "hang" else "10000",
                                 "--artifacts", str(directory / "artifacts"), "--out", str(directory / "report.json"),
                                 "--", str(ROOT / "scripts" / "refund_agent.py"), "--mode", mode],
                                text=True, capture_output=True, timeout=15, cwd=ROOT)
        assert result.returncode == code, result.stderr
        report = json.loads(result.stdout)
        case = report["cases"][0]
        assert case["execution"]["outcome"] == reason
        assert case["execution"]["cleanup_succeeded"]
        if reason == "assertion_failed":
            assert case["failures"][0]["assertion"] == "refund_within_limit"
        print(f"{name}: {reason} (exit {code})")
    print("PASS: standalone agents, fresh traces, invariant failure, mismatch, crash and timeout verified")
    print("Reports and sanitized observations:", output)


if __name__ == "__main__":
    main()
