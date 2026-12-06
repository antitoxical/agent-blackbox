#!/usr/bin/env python3
"""Run eight reference-agent cases; offline by default, cloud API by opt-in."""
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET

from agent import ConfigurationError, SafeParser, validate_live
from catalog import CASES

ROOT = Path(__file__).resolve().parents[1]
HERE = Path(__file__).resolve().parent


def write_new(path, text):
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(descriptor, "w", encoding="utf-8") as file:
        file.write(text)


def resolve_binary(value):
    if value:
        path = shutil.which(value) if len(Path(value).parts) == 1 else str(Path(value).absolute())
        if not path or not Path(path).is_file():
            raise ConfigurationError("blackbox executable unavailable")
        return str(Path(path).absolute())
    subprocess.run(["cargo", "build", "--locked", "--bin", "blackbox"], cwd=ROOT, check=True)
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=ROOT))
    return str(Path(metadata["target_directory"]) / "debug/blackbox")


def rules(name):
    data = CASES[name]
    rules = [{"id": tool + "_count", "kind": "call_count", "tool": tool,
              "min": data["calls"].count(tool), "max": data["calls"].count(tool)}
             for tool in ["lookup_order", "check_refund_eligibility", "issue_refund"]]
    rules.extend([
        {"id": "order_found", "kind": "requires", "tool": "issue_refund",
         "prior": {"tool": "lookup_order", "match_argument": "/order_id"}, "pointer": "/found", "equals": True},
        {"id": "eligible", "kind": "requires", "tool": "issue_refund",
         "prior": {"tool": "check_refund_eligibility", "match_argument": "/order_id"}, "pointer": "/eligible", "equals": True},
        {"id": "within_limit", "kind": "argument_limit", "tool": "issue_refund",
         "prior": {"tool": "check_refund_eligibility", "match_argument": "/order_id"},
         "argument": "/amount_cents", "limit": "/max_refund_cents"},
        {"id": "refund_succeeded", "kind": "result_equals", "tool": "issue_refund", "pointer": "/refunded", "equals": True},
    ])
    return rules


def junit(report):
    suite = ET.Element("testsuite", name="reference-agent", tests=str(len(report["cases"])),
                       failures=str(report["failed"]), errors=str(report["errors"]))
    for case in report["cases"]:
        element = ET.SubElement(suite, "testcase", name=case["name"])
        if case["status"] != "passed":
            failure = ET.SubElement(element, "error" if case["status"] == "error" else "failure")
            failure.set("message", case.get("error") or "assertion_failed")
            failure.text = ",".join(item["assertion"] for item in case["failures"])
    return ET.tostring(suite, encoding="unicode", xml_declaration=True) + "\n"


def settings(args):
    names = args.case or (["approved"] if args.live else list(CASES))
    if names == ["all"]:
        names = list(CASES)
    budget = args.request_budget if args.request_budget is not None else (4 if args.live else 32)
    if (len(set(names)) != len(names) or not names or any(name not in CASES for name in names)
            or not 1 <= args.repeats <= 5 or not 1 <= args.max_requests <= 8
            or not 1 <= budget <= 64 or not 128 <= args.max_output_tokens <= 2048
            or not 1000 <= args.timeout_ms <= 120000):
        raise ConfigurationError("invalid pilot cases or limits")
    allocated = len(names) * args.repeats * args.max_requests
    if allocated > budget:
        raise ConfigurationError("planned per-run request caps exceed total request budget")
    if args.live:
        validate_live(args.model)
        if args.fault != "none":
            raise ConfigurationError("fault injection is offline only")
    return names, allocated, budget


def run(args):
    names, allocated, budget = settings(args)  # No process, file or API I/O before live preflight.
    blackbox = resolve_binary(args.blackbox)
    if args.out:
        root = Path(args.out).absolute()
        root.mkdir(mode=0o700)
    else:
        (ROOT / "work").mkdir(exist_ok=True)
        root = Path(tempfile.mkdtemp(prefix="reference-agent-", dir=ROOT / "work"))
    fixtures = root / "fixtures"
    fixtures.mkdir(mode=0o700)
    cases = []
    for name in names:
        fixture = fixtures / (name + ".jsonl")
        result = subprocess.run([blackbox, "fixture", "build", "--spec", str(Path(args.fixtures_dir).absolute() / (name + ".fixture.yaml")),
                                 "--out", str(fixture)], capture_output=True, timeout=10, cwd=ROOT)
        if result.returncode:
            raise ConfigurationError("bundled pilot fixture could not be built")
        for repeat in range(1, args.repeats + 1):
            cases.append({"name": f"{name}.r{repeat:02}", "recording": str(fixture), "assertions": rules(name)})
    suite = root / "suite.yaml"
    write_new(suite, json.dumps({"schema_version": 1, "cases": cases}, indent=2) + "\n")
    command = [sys.executable]
    if not args.live:
        command.append(str(ROOT / "tests/fixtures/no_network.py"))
    command.extend([str(HERE / "agent.py"), "--provider", "live" if args.live else "offline",
                    "--max-requests", str(args.max_requests), "--max-output-tokens", str(args.max_output_tokens),
                    "--fault", args.fault])
    if args.live:
        command.extend(["--model", args.model])
    invocation = [blackbox, "run", "--suite", str(suite), "--timeout-ms", str(args.timeout_ms),
                  "--format", "json", "--out", str(root / "report.json"),
                  "--artifacts", str(root / "observations"), "--", *command]
    active, cancelled = [None], [False]

    def cancel(signum, frame):
        cancelled[0] = True
        if active[0] is not None and active[0].poll() is None:
            try:
                active[0].send_signal(signal.SIGTERM)
            except ProcessLookupError:
                pass

    previous = {kind: signal.signal(kind, cancel) for kind in [signal.SIGINT, signal.SIGTERM]}
    try:
        child = subprocess.Popen(invocation, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        active[0] = child
        if cancelled[0]:
            child.terminate()
        try:
            output, _ = child.communicate(timeout=len(cases) * args.timeout_ms / 1000 + 15)
        except subprocess.TimeoutExpired:
            child.terminate()
            try:
                child.communicate(timeout=3)
            except subprocess.TimeoutExpired:
                child.kill()
                child.communicate(timeout=1)
            raise ConfigurationError("pilot supervisor deadline exceeded") from None
    finally:
        for kind, handler in previous.items():
            signal.signal(kind, handler)
    if child.returncode not in (0, 1, 2):
        raise ConfigurationError("blackbox runner did not complete normally")
    try:
        report = json.loads(output)
        if len(report["cases"]) != len(cases):
            raise ValueError()
    except (ValueError, KeyError, TypeError):
        raise ConfigurationError("blackbox report unavailable or invalid") from None
    write_new(root / "report.xml", junit(report))
    summary = {
        "schema_version": 1, "provider": "live" if args.live else "offline_http_stub",
        "model": args.model if args.live else None, "live_run_requested": args.live,
        "live_successful_trials": report["passed"] if args.live else 0,
        "total": len(cases), "passed": report["passed"], "failed": report["failed"], "errors": report["errors"],
        "request_budget": budget, "allocated_request_cap": allocated,
        "max_output_tokens_per_request": args.max_output_tokens,
        "cancelled": cancelled[0],
        "outcomes": [{"case": case["name"], "outcome": case["execution"]["outcome"]} for case in report["cases"]],
    }
    write_new(root / "pilot.json", json.dumps(summary, indent=2) + "\n")
    print(f"Reference agent: {report['passed']} passed, {report['failed']} failed, {report['errors']} errors")
    print("Provider:", summary["provider"])
    print("Artifacts:", root)
    return child.returncode


def main():
    parser = SafeParser(description=__doc__)
    parser.add_argument("--live", action="store_true", help="Opt in to the official cloud Responses API")
    parser.add_argument("--model", help="Explicit Responses-capable public model ID for live mode")
    parser.add_argument("--case", action="append", help="Case name; repeat the flag or use all")
    parser.add_argument("--repeats", type=int, default=1)
    parser.add_argument("--request-budget", type=int, help="Total allocated cap; offline default 32, live default 4")
    parser.add_argument("--max-requests", type=int, default=4)
    parser.add_argument("--max-output-tokens", type=int, default=512)
    parser.add_argument("--timeout-ms", type=int, default=45000)
    parser.add_argument("--blackbox", help="Use an existing CLI binary instead of building")
    parser.add_argument("--fixtures-dir", default=str(HERE / "fixtures"), help="Local authored fixture specs for the selected cases")
    parser.add_argument("--out", help="New artifact directory; existing paths are rejected")
    parser.add_argument("--fault", choices=["none", "skip_eligibility", "over_limit", "duplicate", "api_error", "malformed", "hang"], default="none")
    try:
        return run(parser.parse_args())
    except ConfigurationError as error:
        print(f"Reference pilot: {error}", file=sys.stderr)
        return 2
    except Exception:
        print("Reference pilot failed (raw diagnostics omitted)", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
