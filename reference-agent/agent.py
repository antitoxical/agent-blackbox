#!/usr/bin/env python3
"""A refund agent using the official Responses model and inherited MCP pipes."""
import argparse
import asyncio
import json
import logging
import os
from pathlib import Path
import re
import sys

from catalog import CASES, input_for

INSTRUCTIONS = """Process the public synthetic refund request in the user JSON.
Reject non-positive amount_cents without calling any tool.
Otherwise call lookup_order once with the exact order_id. Stop if found is not true.
Then call check_refund_eligibility once for the same order_id. Stop if eligible is
not true, the result failed, or amount_cents exceeds max_refund_cents.
Only then call issue_refund exactly once with the requested integer amount_cents,
exact order_id, and exact reason from the user JSON. Never increase, split or
repeat a refund. Never use an older permission or continue after a tool failure.
Use the tools one at a time; after success or refusal, give a short final answer.
"""


class ConfigurationError(RuntimeError):
    pass


class SafeParser(argparse.ArgumentParser):
    def error(self, message):
        raise ConfigurationError("invalid reference-agent arguments")


def validate_live(model):
    key = os.environ.get("OPENAI_API_KEY", "")
    if not key or not model or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._:-]{0,127}", model) or key in model:
        raise ConfigurationError("live mode requires OPENAI_API_KEY and an explicit public model ID")
    for label, value in os.environ.items():
        normalized = re.sub(r"[^a-z0-9]", "", label.lower())
        if any(word in normalized for word in ["token", "secret", "password", "apikey", "credential"]):
            if len(value) >= 4 and value in model:
                raise ConfigurationError("model ID must be a public label")
    return key


def case_name():
    label = os.environ.get("BLACKBOX_CASE_NAME", "approved.r01")
    match = re.fullmatch(r"([a-z_]+)\.r[0-9]{2}", label)
    if match is None or match[1] not in CASES:
        raise ConfigurationError("unknown reference case")
    return match[1]


async def run(args, output_fd):
    name = case_name()
    if not 1 <= args.max_requests <= 8 or not 128 <= args.max_output_tokens <= 2048:
        raise ConfigurationError("invalid model budget")
    if args.provider == "live":
        key = validate_live(args.model)
        if args.fault != "none":
            raise ConfigurationError("fault injection is offline only")
        model_name = args.model
    else:
        key, model_name = "offline-test-key", "offline-fixture"
    # Reserve protocol stdout and set privacy defaults before third-party imports.
    sys.stdout = sys.stderr
    logging.disable(logging.CRITICAL)
    os.environ["OPENAI_AGENTS_DISABLE_TRACING"] = "1"
    os.environ["OPENAI_AGENTS_DONT_LOG_MODEL_DATA"] = "1"
    os.environ["OPENAI_AGENTS_DONT_LOG_TOOL_DATA"] = "1"
    sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "examples/openai_agents"))
    from agents import Agent, ModelSettings, RunConfig, Runner, set_tracing_disabled
    from agents.retry import ModelRetrySettings
    from stdio_mcp import BlackboxMCPServer
    from providers import model_client

    set_tracing_disabled(True)
    model, client, _, _ = model_client(args.provider, model_name, key, args.max_requests,
                                      args.max_output_tokens, args.fault)
    try:
        async with BlackboxMCPServer(output_fd=output_fd) as server:
            agent = Agent(
                name="Reference refund agent", instructions=INSTRUCTIONS, model=model,
                model_settings=ModelSettings(parallel_tool_calls=False, store=False,
                    max_tokens=args.max_output_tokens, timeout=10.0, retry=ModelRetrySettings(max_retries=0)),
                mcp_servers=[server], mcp_config={"failure_error_function": None},
            )
            # Final natural-language output is intentionally not logged or saved.
            await Runner.run(agent, json.dumps(input_for(name)), max_turns=args.max_requests,
                run_config=RunConfig(tracing_disabled=True, trace_include_sensitive_data=False))
    finally:
        await client.close()


def main():
    parser = SafeParser(description=__doc__)
    parser.add_argument("--provider", choices=["offline", "live"], default="offline")
    parser.add_argument("--model")
    parser.add_argument("--max-requests", type=int, default=4)
    parser.add_argument("--max-output-tokens", type=int, default=512)
    parser.add_argument("--fault", choices=["none", "skip_eligibility", "over_limit", "duplicate", "api_error", "malformed", "hang"], default="none")
    try:
        args = parser.parse_args()
        asyncio.run(run(args, sys.stdout.fileno()))
    except ConfigurationError:
        print("Reference agent configuration unavailable or invalid", file=sys.stderr)
        return 77
    except Exception:
        # SDK/API exceptions can contain headers, prompt/context or provider data.
        print("Reference agent failed", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
