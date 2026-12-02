"""Adversarial subprocess fixture for the runner integration tests."""
import json
import os
from pathlib import Path
import runpy
import signal
import subprocess
import sys
import time

mode = sys.argv[1]
marker = Path(sys.argv[2]) if len(sys.argv) > 2 else None
if mode == "descendant":
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    heartbeat = marker.with_suffix(".alive")
    heartbeat.write_text("0")
    marker.write_text(str(os.getpid()))
    for i in range(1, 3000):
        heartbeat.write_text(str(i))
        time.sleep(0.02)
    raise SystemExit(0)
if marker and mode not in {"hang-descendant", "exit-descendant", "fresh"}:
    marker.write_text(str(os.getpid()))
if mode in {"hang-descendant", "exit-descendant"}:
    subprocess.Popen([sys.executable, __file__, "descendant", str(marker)])
    # Wait until the descendant is ready, not a race with parent exit/timeout.
    while not marker.exists():
        time.sleep(0.005)
    if mode == "exit-descendant":
        raise SystemExit(0)
    time.sleep(60)
elif mode == "hang":
    time.sleep(60)
elif mode == "crash":
    print("SECRET-CHILD-DIAGNOSTIC", file=sys.stderr, flush=True)
    raise SystemExit(7)
elif mode == "malformed":
    print("SECRET-NON-PROTOCOL-LOG", flush=True)
elif mode == "early":
    pass
elif mode == "parallel":
    for i in ["slow", 42]:
        print(json.dumps({"jsonrpc": "2.0", "id": i, "method": "tools/call",
                          "params": {"name": "add", "arguments": {"a": 1}}}), flush=True)
    responses = [json.loads(sys.stdin.readline()), json.loads(sys.stdin.readline())]
    assert [r["id"] for r in responses] == [42, "slow"]
elif mode == "large":
    # More than a pipe buffer in BOTH directions, without reading responses
    # until all requests have been sent. Fixture size bounds the server queue.
    for i in range(12):
        print(json.dumps({"jsonrpc": "2.0", "id": i, "method": "tools/call",
                          "params": {"name": "add", "arguments": {"a": list(range(20000))}}}), flush=True)
    for i in range(12):
        response = json.loads(sys.stdin.readline())
        assert response["id"] == i and len(response["result"]["structuredContent"]["values"]) == 20000
else:
    if mode == "fresh":
        state = Path("state")
        assert not state.exists()
        state.write_text(os.getcwd())
        if marker:
            with marker.open("a") as log:
                log.write(os.getcwd() + "\n")
    if mode == "noisy":
        sys.stderr.write("SECRET-CHILD-DIAGNOSTIC" * 100000)
        sys.stderr.flush()
    agent = runpy.run_path(str(Path(__file__).resolve().parents[2] / "scripts" / "refund_agent.py"), run_name="adapter")
    agent["run"]("over-limit" if mode in {"over-limit", "tamper"} else "good")
    if mode in {"tamper", "tamper-good"}:
        (Path(os.environ["BLACKBOX_CASE_DIR"]).parent / "session.jsonl").write_text("")
