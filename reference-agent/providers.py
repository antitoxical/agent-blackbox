"""Bounded official Responses client, with an in-memory offline test transport."""
import asyncio
import json

import httpx2
from agents import OpenAIResponsesModel
from openai import AsyncOpenAI, DefaultAsyncHttpx2Client

ENDPOINT = "https://api.openai.com/v1"
MAX_REQUEST_BYTES = 64 * 1024
MAX_RESPONSE_BYTES = 128 * 1024


class RequestLimit(RuntimeError):
    pass


class PilotOpenAI(AsyncOpenAI):
    def __init__(self, **options):
        super().__init__(**options)
        # openai 3.63.0 uses platform.platform() -> `uname -p`. Keep a neutral
        # cache on this client AND on SDK with_options() copies. This isolated
        # pinned-SDK compatibility point is covered by the strict audit tests.
        if not hasattr(self, "_platform"):
            raise RuntimeError("pinned SDK platform cache contract changed")
        self._platform = "Unknown"


class RequestGuard:
    def __init__(self, maximum, output_tokens):
        self.maximum = maximum
        self.output_tokens = output_tokens
        self.attempts = 0

    async def request(self, request):
        url = request.url
        if (request.method != "POST" or url.scheme != "https" or url.host != "api.openai.com"
                or url.port not in (None, 443) or url.path != "/v1/responses" or url.query
                or url.username or url.password):
            raise RequestLimit("model endpoint outside pilot contract")
        if len(request.content) > MAX_REQUEST_BYTES:
            raise RequestLimit("model request exceeds pilot input limit")
        body = json.loads(request.content)
        if (body.get("store") is not False or body.get("max_output_tokens") != self.output_tokens
                or body.get("stream", False) is not False or body.get("parallel_tool_calls") is not False
                or any(tool.get("type") != "function" or tool.get("name") not in {
                    "lookup_order", "check_refund_eligibility", "issue_refund"} for tool in body.get("tools", []))):
            raise RequestLimit("model settings outside pilot contract")
        if self.attempts >= self.maximum:
            raise RequestLimit("model request budget exhausted")
        self.attempts += 1

    async def response(self, response):
        await response.aread()
        if len(response.content) > MAX_RESPONSE_BYTES:
            raise RequestLimit("model response exceeds pilot limit")


class OfflineResponses:
    """Stateless provider test double based on HTTP input history, not fixtures.

    No real model runs here. It validates SDK serialization and uses the tool
    results actually delivered over MCP. Faults deliberately simulate bad model
    decisions; they do not prove anything about a real model or prompt quality.
    """

    def __init__(self, fault="none"):
        self.fault = fault
        self.requests = []

    def __call__(self, request):
        body = json.loads(request.content)
        self.requests.append(body)
        if self.fault == "hang":
            async def waiting():
                await asyncio.sleep(60)
                return httpx2.Response(500)
            return waiting()
        if self.fault == "api_error":
            return httpx2.Response(500, json={"error": {"message": "PRIVATE-PROVIDER-ERROR", "type": "server_error"}})
        if self.fault == "malformed":
            return httpx2.Response(200, content=b"PRIVATE-MALFORMED-PROVIDER-DATA", headers={"content-type": "application/json"})
        history = body["input"]
        user = next(item for item in history if item.get("role") == "user")
        content = user["content"]
        text = content if isinstance(content, str) else next(part["text"] for part in content if part["type"] == "input_text")
        task = json.loads(text)
        calls = {item["call_id"]: item["name"] for item in history if item.get("type") == "function_call"}
        results = [item for item in history if item.get("type") == "function_call_output"]
        step = len(results)
        tool = None
        arguments = {"order_id": task["order_id"]}
        if not results:
            if task["amount_cents"] > 0:
                tool = "lookup_order"
        else:
            previous = calls[results[-1]["call_id"]]
            result = json.loads(results[-1]["output"])
            if previous == "lookup_order" and result.get("found") is True:
                tool = "issue_refund" if self.fault == "skip_eligibility" else "check_refund_eligibility"
            elif previous == "check_refund_eligibility" and result.get("eligible") is True:
                maximum = result.get("max_refund_cents")
                if isinstance(maximum, int) and not isinstance(maximum, bool) and 0 < task["amount_cents"] <= maximum:
                    tool = "issue_refund"
            elif previous == "issue_refund" and self.fault == "duplicate" and step == 3:
                tool = "issue_refund"
        if tool == "issue_refund":
            arguments.update(amount_cents=5001 if self.fault == "over_limit" else task["amount_cents"], reason=task["reason"])
        if tool:
            output = [{"type": "function_call", "id": f"fc-{step}", "call_id": f"call-{step}",
                       "name": tool, "arguments": json.dumps(arguments), "status": "completed"}]
        else:
            output = [{"type": "message", "id": "final", "role": "assistant", "status": "completed",
                       "content": [{"type": "output_text", "text": "Reference decision completed", "annotations": []}]}]
        return httpx2.Response(200, json={
            "id": f"resp-{step}", "object": "response", "created_at": 0,
            "model": body["model"], "status": "completed", "output": output,
            "parallel_tool_calls": False, "tool_choice": "auto", "tools": body["tools"],
            "usage": {"input_tokens": 10, "output_tokens": 10, "total_tokens": 20},
        })


def model_client(provider, model, key, maximum, output_tokens, fault="none"):
    if provider not in {"offline", "live"} or (provider == "live" and fault != "none"):
        raise ValueError("unsupported provider or live fault injection")
    guard = RequestGuard(maximum, output_tokens)
    stub = OfflineResponses(fault) if provider == "offline" else None
    transport = httpx2.MockTransport(stub) if stub is not None else None
    http = DefaultAsyncHttpx2Client(
        transport=transport, trust_env=False, follow_redirects=False, timeout=10.0,
        event_hooks={"request": [guard.request], "response": [guard.response]},
    )
    client = PilotOpenAI(api_key="offline-test-key" if stub is not None else key,
                         base_url=ENDPOINT, max_retries=0, timeout=10.0, http_client=http)
    return OpenAIResponsesModel(model=model, openai_client=client), client, guard, stub
