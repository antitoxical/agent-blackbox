#!/usr/bin/env python3
"""Real Agents SDK tool loop with a deterministic local Model, no API key."""
import argparse
import asyncio
import json
import os
import sys

# Reserve the original descriptor for MCP before importing third-party code.
# Ordinary print(), SDK output and final answers go only to stderr.
WIRE_OUTPUT = sys.stdout.fileno()
sys.stdout = sys.stderr
os.environ["OPENAI_AGENTS_DISABLE_TRACING"] = "1"
os.environ["OPENAI_AGENTS_DONT_LOG_MODEL_DATA"] = "1"
os.environ["OPENAI_AGENTS_DONT_LOG_TOOL_DATA"] = "1"

from agents import Agent, Model, ModelResponse, ModelSettings, RunConfig, Runner, Usage, set_tracing_disabled
from openai.types.responses import ResponseFunctionToolCall, ResponseOutputMessage, ResponseOutputText

from stdio_mcp import BlackboxMCPServer

set_tracing_disabled(True)


class RefundModel(Model):
    """Exercise SDK orchestration; this is not an LLM quality evaluation.

    Each turn consumes the previous SDK tool result. It never calls tools itself.
    The SDK performs discovery, invocation and correlation through MCPServer.
    """

    def __init__(self, mode, text=False, reason="Item arrived damaged"):
        self.mode = mode
        self.text = text
        self.reason = reason

    async def get_response(self, *, input, tools, **kwargs):
        if self.mode == "hang":
            await asyncio.sleep(60)
        if self.mode == "model-error":
            raise RuntimeError("intentional local model failure")
        items = input if isinstance(input, list) else []
        results = [item for item in items if item.get("type") == "function_call_output"]
        sequence = ["lookup_order"]
        if self.mode != "skip-eligibility":
            sequence.append("check_refund_eligibility")
        sequence.append("issue_refund")
        if self.mode == "duplicate":
            sequence.append("issue_refund")
        step = len(results)
        if step:
            result = json.loads(results[-1]["output"])
            required = {"lookup_order": "found", "check_refund_eligibility": "eligible", "issue_refund": "refunded"}
            if result.get(required[sequence[step - 1]]) is not True:
                raise RuntimeError("fixture tool did not succeed")
        if step < len(sequence):
            tool = sequence[step]
            if tool not in {available.name for available in tools}:
                raise RuntimeError("required tool was not discovered")
            arguments = {"order_id": "ORDER-DEMO-1001" if self.text else 1001}
            if tool == "issue_refund":
                arguments["amount_cents"] = 5001 if self.mode == "over-limit" else 2500
                if self.text:
                    arguments["reason"] = self.reason
            output = [ResponseFunctionToolCall(
                type="function_call", id=f"fc-{step}", call_id=f"refund-{step}",
                name=tool, arguments=json.dumps(arguments), status="completed",
            )]
        else:
            output = [ResponseOutputMessage(
                type="message", id="refund-final", role="assistant", status="completed",
                content=[ResponseOutputText(type="output_text", text="Refund demo finished", annotations=[])],
            )]
        return ModelResponse(output=output, usage=Usage(), response_id=None)

    def stream_response(self, *args, **kwargs):
        raise NotImplementedError("offline example supports Runner.run only")


async def main(mode, text=False, reason="Item arrived damaged"):
    async with BlackboxMCPServer(output_fd=WIRE_OUTPUT) as server:
        agent = Agent(
            name="Refund regression example",
            instructions="Check order and eligibility before issuing one refund within the limit.",
            model=RefundModel(mode, text, reason),
            model_settings=ModelSettings(parallel_tool_calls=False),
            mcp_servers=[server],
            mcp_config={"failure_error_function": None},
        )
        result = await Runner.run(
            agent, "Process synthetic order 1001.", max_turns=8,
            run_config=RunConfig(tracing_disabled=True, trace_include_sensitive_data=False),
        )
        if result.final_output != "Refund demo finished":
            raise RuntimeError("SDK run did not reach its final output")
        print(result.final_output)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=["good", "over-limit", "skip-eligibility", "duplicate", "hang", "model-error"], default="good")
    parser.add_argument("--text", action="store_true", help="Use the explicitly authored text fixture")
    parser.add_argument("--reason", default="Item arrived damaged", help="Synthetic refund reason in text mode")
    try:
        args = parser.parse_args()
        asyncio.run(main(args.mode, args.text, args.reason))
    except Exception:
        # No raw exception/traceback: it may include model context or MCP data.
        print("Agent SDK adapter failed", file=sys.stderr)
        raise SystemExit(2) from None
