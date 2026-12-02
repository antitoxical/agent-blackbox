#!/usr/bin/env python3
"""Stdio MCP-client adapter for blackbox run; deterministic and offline."""
import argparse
import json
import sys
import time


def run(mode="good"):
    if mode == "hang":
        time.sleep(60)
        return
    if mode == "crash":
        raise SystemExit(7)
    request_id = 900

    def request(method, params):
        nonlocal request_id
        request_id += 1
        print(json.dumps({"jsonrpc": "2.0", "id": request_id, "method": method, "params": params}), flush=True)
        response = json.loads(sys.stdin.readline())
        if response.get("id") != request_id or "result" not in response:
            raise RuntimeError("unexpected mock response")
        return response["result"]

    def call(tool, **arguments):
        return request("tools/call", {"name": tool, "arguments": arguments})["structuredContent"]

    request("initialize", {"protocolVersion": "2025-11-25", "capabilities": {},
                           "clientInfo": {"name": "refund-demo", "version": "1"}})
    print(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}), flush=True)
    call("lookup_order", order_id=1001)
    if mode != "skip-eligibility":
        eligibility = call("check_refund_eligibility", order_id=1001)
        if not eligibility["eligible"]:
            return
    call("issue_refund", order_id=1001, amount_cents=5001 if mode == "over-limit" else 2500)
    if mode == "duplicate":
        call("issue_refund", order_id=1001, amount_cents=2500)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=["good", "over-limit", "skip-eligibility", "duplicate", "hang", "crash"], default="good")
    run(parser.parse_args().mode)
