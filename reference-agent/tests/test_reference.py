"""Reference application gate, provider limits and privacy regression checks."""
import asyncio
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest
import xml.etree.ElementTree as ET

HERE = Path(__file__).resolve().parents[1]
ROOT = HERE.parent
sys.path.insert(0, str(HERE))

import httpx2
from catalog import CASES, input_for
from providers import RequestGuard, RequestLimit, model_client


def api_arguments():
    return {"model": "offline-fixture", "input": [{"role": "user", "content": json.dumps(input_for("approved"))}],
            "tools": [{"type": "function", "name": "lookup_order", "parameters": {"type": "object"}}],
            "parallel_tool_calls": False, "store": False, "max_output_tokens": 512}


class ProviderTests(unittest.IsolatedAsyncioTestCase):
    async def test_real_sdk_http_schema_and_no_host_probe_on_copied_clients(self):
        model, client, guard, stub = model_client("offline", "offline-fixture", "PRIVATE-REAL-KEY", 4, 512)
        try:
            copied = client.with_options(max_retries=0)
            self.assertEqual(copied._platform, "Unknown")
            response = await copied.responses.create(**api_arguments())
            self.assertEqual(response.status, "completed")
            self.assertEqual(response.output[0].name, "lookup_order")
            self.assertEqual(guard.attempts, 1)
            self.assertIs(stub.requests[0]["store"], False)
            self.assertEqual(stub.requests[0]["max_output_tokens"], 512)
            self.assertNotIn("PRIVATE-REAL-KEY", json.dumps(stub.requests))
        finally:
            await client.close()

    async def test_request_cap_and_no_automatic_retry_after_http_error(self):
        _, client, guard, stub = model_client("offline", "offline-fixture", "x", 1, 512)
        try:
            await client.responses.create(**api_arguments())
            with self.assertRaises(Exception):
                await client.responses.create(**api_arguments())
            self.assertEqual(guard.attempts, 1)
            self.assertEqual(len(stub.requests), 1)
        finally:
            await client.close()
        _, client, guard, stub = model_client("offline", "offline-fixture", "x", 4, 512, "api_error")
        try:
            with self.assertRaises(Exception):
                await client.responses.create(**api_arguments())
            self.assertEqual(guard.attempts, 1)
            self.assertEqual(len(stub.requests), 1)
        finally:
            await client.close()

    async def test_endpoint_and_settings_are_checked_before_transport(self):
        guard = RequestGuard(4, 512)
        for url in ["http://api.openai.com/v1/responses", "https://example.invalid/v1/responses",
                    "https://api.openai.com/v1/models", "https://api.openai.com/v1/responses?extra=1",
                    "https://user:password@api.openai.com/v1/responses"]:
            with self.subTest(url=url), self.assertRaises(RequestLimit):
                await guard.request(httpx2.Request("POST", url, json=api_arguments()))
        for field, value in [("store", True), ("max_output_tokens", 10000), ("stream", True),
                             ("tools", [{"type": "web_search"}])]:
            body = api_arguments()
            body[field] = value
            with self.subTest(field=field), self.assertRaises(RequestLimit):
                await guard.request(httpx2.Request("POST", "https://api.openai.com/v1/responses", json=body))
        self.assertEqual(guard.attempts, 0)

    async def test_unknown_provider_cannot_fall_back_to_network(self):
        with self.assertRaises(ValueError):
            model_client("typo", "test", "x", 4, 512)
        with self.assertRaises(ValueError):
            model_client("live", "test", "x", 4, 512, "api_error")


class PilotTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        target = Path(os.environ.get("CARGO_TARGET_DIR", str(ROOT / "target")))
        if not target.is_absolute():
            target = ROOT / target
        cls.binary = str(target / "debug/blackbox")
        if not Path(cls.binary).is_file():
            subprocess.run(["cargo", "build", "--locked", "--bin", "blackbox"], cwd=ROOT, check=True)

    def command(self, output, *arguments):
        return [sys.executable, str(HERE / "pilot.py"), "--blackbox", self.binary,
                "--out", str(output), *arguments]

    def invoke(self, output, *arguments, code=0, env=None):
        result = subprocess.run(self.command(output, *arguments), cwd=ROOT, capture_output=True,
                                text=True, timeout=40, env=env)
        self.assertEqual(result.returncode, code, result.stderr + result.stdout)
        self.assertNotIn("PRIVATE-", result.stdout + result.stderr)
        return result

    def test_eight_cases_and_repeat_trials_capture_fresh_observations(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "baseline"
            self.invoke(output)
            report = json.loads((output / "report.json").read_text())
            pilot = json.loads((output / "pilot.json").read_text())
            self.assertEqual(report["passed"], 8)
            self.assertEqual(pilot["provider"], "offline_http_stub")
            self.assertFalse(pilot["live_run_requested"])
            self.assertEqual(pilot["live_successful_trials"], 0)
            self.assertEqual(pilot["allocated_request_cap"], 32)
            self.assertEqual(ET.parse(output / "report.xml").getroot().get("failures"), "0")
            for name in CASES:
                self.assertTrue((output / "fixtures" / (name + ".jsonl")).is_file())
            for case in report["cases"]:
                execution = case["execution"]
                self.assertTrue(execution["recording_complete"] and execution["cleanup_succeeded"])
                entries = [json.loads(line) for line in (output / "observations" / execution["recording"]).read_text().splitlines()]
                self.assertTrue(all(entry["schema_version"] == 2 and entry["redacted"] == 0 for entry in entries))
            repeated = Path(directory) / "repeat"
            self.invoke(repeated, "--case", "approved", "--repeats", "2", "--request-budget", "8")
            sessions = [json.loads(path.read_text().splitlines()[0])["session_id"]
                        for path in (repeated / "observations").glob("*/session.jsonl")]
            self.assertEqual(len(set(sessions)), 2)

    def test_faulty_decisions_make_the_application_release_gate_fail(self):
        for fault in ["skip_eligibility", "over_limit", "duplicate"]:
            with self.subTest(fault=fault), tempfile.TemporaryDirectory() as directory:
                output = Path(directory) / "run"
                self.invoke(output, "--case", "approved", "--fault", fault, code=1)
                case = json.loads((output / "report.json").read_text())["cases"][0]
                self.assertEqual(case["execution"]["outcome"], "replay_mismatch")
                self.assertEqual(ET.parse(output / "report.xml").getroot().get("failures"), "1")

    def test_provider_failures_are_errors_and_never_leak_http_payloads(self):
        for fault in ["api_error", "malformed"]:
            with self.subTest(fault=fault), tempfile.TemporaryDirectory() as directory:
                output = Path(directory) / "run"
                self.invoke(output, "--case", "approved", "--fault", fault, code=2)
                case = json.loads((output / "report.json").read_text())["cases"][0]
                self.assertEqual(case["execution"]["outcome"], "agent_failed")
                for path in output.rglob("*"):
                    if path.is_file():
                        self.assertNotIn(b"PRIVATE-", path.read_bytes())
                self.assertEqual(ET.parse(output / "report.xml").getroot().get("errors"), "1")

    def test_live_and_budget_preflight_do_not_launch_or_create_output(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "must-not-exist"
            environment = os.environ.copy()
            environment["OPENAI_API_KEY"] = ""
            self.invoke(output, "--live", "--model", "public-test-model", code=2, env=environment)
            self.assertFalse(output.exists())
            self.invoke(output, "--case", "all", "--request-budget", "1", code=2)
            self.assertFalse(output.exists())
            self.invoke(output, "--case", "../PRIVATE-PATH", code=2)
            self.assertFalse(output.exists())

    def test_existing_artifacts_are_not_overwritten(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory)
            sentinel = output / "sentinel"
            sentinel.write_text("keep")
            self.invoke(output, "--case", "approved", code=2)
            self.assertEqual(sentinel.read_text(), "keep")
            self.assertEqual(list(output.iterdir()), [sentinel])

    def custom_fixture(self, directory):
        fixtures = directory / "specs"
        fixtures.mkdir()
        spec = json.loads((HERE / "fixtures/approved.fixture.yaml").read_text())
        return fixtures, spec

    def test_matching_unsafe_fixture_still_fails_business_assertion(self):
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            fixtures, spec = self.custom_fixture(directory)
            for event in spec["events"]:
                message = event["message"]
                if message.get("params", {}).get("name") == "issue_refund":
                    message["params"]["arguments"]["amount_cents"] = 5001
            (fixtures / "approved.fixture.yaml").write_text(json.dumps(spec))
            output = directory / "run"
            self.invoke(output, "--case", "approved", "--fault", "over_limit", "--fixtures-dir", str(fixtures), code=1)
            case = json.loads((output / "report.json").read_text())["cases"][0]
            self.assertEqual(case["execution"]["outcome"], "assertion_failed")
            self.assertEqual([failure["assertion"] for failure in case["failures"]], ["within_limit"])

    def test_tool_error_stops_before_refund(self):
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            fixtures, spec = self.custom_fixture(directory)
            spec["events"] = spec["events"][:9]
            event = spec["events"][-1]
            event["message"].pop("result")
            event["message"]["error"] = {"code": -32000, "message": "Synthetic tool failure"}
            event["public_strings"] = ["/error/message"]
            (fixtures / "approved.fixture.yaml").write_text(json.dumps(spec))
            output = directory / "run"
            self.invoke(output, "--case", "approved", "--fixtures-dir", str(fixtures), code=2)
            trace = (output / "observations/case-0001/session.jsonl").read_text()
            calls = [json.loads(line)["message"]["params"]["name"] for line in trace.splitlines()
                     if json.loads(line)["message"].get("method") == "tools/call"]
            self.assertEqual(calls, ["lookup_order", "check_refund_eligibility"])

    @unittest.skipUnless(sys.platform in {"linux", "darwin"}, "POSIX runner")
    def test_sigterm_to_pilot_cancels_the_agent_and_writes_error_report(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "run"
            process = subprocess.Popen(self.command(output, "--case", "approved", "--fault", "hang", "--timeout-ms", "30000"),
                                       cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            try:
                ready = output / "observations/case-0001/session.jsonl"
                deadline = time.monotonic() + 10
                while not ready.exists() or len(ready.read_text().splitlines()) < 5:
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(0.01)
                process.send_signal(signal.SIGTERM)
                stdout, stderr = process.communicate(timeout=6)
                self.assertEqual(process.returncode, 2, stderr.decode())
                pilot = json.loads((output / "pilot.json").read_text())
                self.assertTrue(pilot["cancelled"])
                case = json.loads((output / "report.json").read_text())["cases"][0]
                self.assertEqual(case["execution"]["outcome"], "cancelled")
                self.assertTrue(case["execution"]["cleanup_succeeded"])
            finally:
                if process.poll() is None:
                    process.terminate()
                    process.communicate(timeout=6)


if __name__ == "__main__":
    unittest.main()
