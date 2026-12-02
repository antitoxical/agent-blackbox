#!/usr/bin/env python3
"""Deterministic refund agent + stateless MCP fixture. No payments, AI or network."""
import argparse
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import xml.etree.ElementTree as ET

ROOT = Path(__file__).resolve().parents[1]


def server():
    # This fixture deliberately accepts unsafe requests. The offline assertions
    # must catch the agent regression, rather than a runtime policy blocking it.
    for line in sys.stdin:
        request = json.loads(line)
        if "id" not in request:
            continue
        method = request["method"]
        if method == "initialize":
            result = {"protocolVersion": "2025-11-25", "capabilities": {"tools": {}},
                      "serverInfo": {"name": "refund-fixture", "version": "1"}}
        elif method == "tools/call":
            tool = request["params"]["name"]
            data = {
                "lookup_order": {"found": True, "paid_cents": 5000},
                "check_refund_eligibility": {"eligible": True, "max_refund_cents": 5000},
                "issue_refund": {"refunded": True},
            }[tool]
            result = {"content": [], "structuredContent": data, "isError": False}
        else:
            raise ValueError("unsupported fixture method")
        print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)


def record_agent(binary, mode, recording):
    peer = subprocess.Popen([binary, "record", "--out", str(recording), "--",
                             sys.executable, str(Path(__file__).resolve()), "--server"],
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, text=True, cwd=ROOT)
    timer = threading.Timer(15, peer.kill)
    timer.start()
    request_id = 0

    def request(method, params):
        nonlocal request_id
        request_id += 1
        peer.stdin.write(json.dumps({"jsonrpc": "2.0", "id": request_id,
                                    "method": method, "params": params}) + "\n")
        peer.stdin.flush()
        response = json.loads(peer.stdout.readline())
        assert response["id"] == request_id and "result" in response
        return response["result"]

    def call(tool, **arguments):
        return request("tools/call", {"name": tool, "arguments": arguments})["structuredContent"]

    try:
        request("initialize", {"protocolVersion": "2025-11-25", "capabilities": {},
                               "clientInfo": {"name": "refund-demo", "version": "1"}})
        peer.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
        peer.stdin.flush()
        order = 1001
        call("lookup_order", order_id=order)
        if mode != "skip-eligibility":
            eligibility = call("check_refund_eligibility", order_id=order)
            assert eligibility["eligible"]
        call("issue_refund", order_id=order, amount_cents=5001 if mode == "over-limit" else 2500)
        if mode == "duplicate":
            call("issue_refund", order_id=order, amount_cents=2500)
        peer.stdin.close()
        peer.stdin = None
        extra, error = peer.communicate(timeout=10)
        assert peer.returncode == 0 and not extra, error
    finally:
        timer.cancel()
        if peer.poll() is None:
            peer.kill()
            peer.communicate(timeout=5)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.server:
        server()
        return
    subprocess.run(["cargo", "build", "--locked", "--bin", "blackbox"], cwd=ROOT, check=True)
    metadata = json.loads(subprocess.check_output(["cargo", "metadata", "--locked", "--no-deps",
                                                  "--format-version", "1"], cwd=ROOT))
    binary = str(Path(metadata["target_directory"]) / "debug" / "blackbox")
    (ROOT / "work").mkdir(exist_ok=True)
    output = Path(tempfile.mkdtemp(prefix="refund-demo-", dir=ROOT / "work"))
    template = (ROOT / "examples" / "refund.yaml").read_text()
    modes = {"good": set(), "skip-eligibility": {"eligible_before_refund", "refund_within_limit"},
             "over-limit": {"refund_within_limit"}, "duplicate": {"refund_once"}}
    for mode, expected_failures in modes.items():
        recording = output / (mode + ".jsonl")
        record_agent(binary, mode, recording)
        suite = output / (mode + ".yaml")
        suite.write_text(template.replace("refund/recordings/good.jsonl", json.dumps(str(recording))))
        result = subprocess.run([binary, "test", "--suite", str(suite), "--format", "json"],
                                text=True, capture_output=True, timeout=10)
        report = json.loads(result.stdout)
        (output / (mode + ".json")).write_text(result.stdout)
        assert result.returncode == (1 if expected_failures else 0), result.stderr
        actual = {failure["assertion"] for case in report["cases"] for failure in case["failures"]}
        assert actual == expected_failures, (mode, actual)
        junit = output / (mode + ".xml")
        xml_result = subprocess.run([binary, "test", "--suite", str(suite), "--format", "junit",
                                     "--out", str(junit)], capture_output=True, timeout=10)
        assert xml_result.returncode == result.returncode
        assert ET.parse(junit).getroot().get("failures") == ("1" if expected_failures else "0")
        print(mode + ": " + ("PASS" if not actual else "DETECTED " + ", ".join(sorted(actual))))
    print("PASS: good agent accepted; all three intentional regressions rejected with exit 1")
    print("Recordings and reports:", output)


if __name__ == "__main__":
    main()
