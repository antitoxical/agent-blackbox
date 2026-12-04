#!/usr/bin/env python3
"""Stateless, synthetic local server for recording the SDK example fixture.

    Never used by blackbox run/replay. No real orders, payments, network or text
    payloads; every saved field survives the existing redaction allowlist.
"""
import asyncio

from mcp import types
from mcp.server.lowlevel import Server
from mcp.server.stdio import stdio_server

server = Server("refund-sdk-fixture", version="1")


@server.list_tools()
async def list_tools():
    return [types.Tool(
        name=name,
        inputSchema={
            "type": "object", "additionalProperties": False,
            "properties": {argument: {"type": "integer"} for argument in arguments},
            "required": arguments,
        },
    ) for name, arguments in [
        ("lookup_order", ["order_id"]),
        ("check_refund_eligibility", ["order_id"]),
        ("issue_refund", ["order_id", "amount_cents"]),
    ]]


@server.call_tool()
async def call_tool(name, arguments):
    # Intentionally accepts an excessive refund: offline assertions must catch it.
    result = {
        "lookup_order": {"found": True, "paid_cents": 5000},
        "check_refund_eligibility": {"eligible": True, "max_refund_cents": 5000},
        "issue_refund": {"refunded": True},
    }[name]
    # Returning a bare dict would make the SDK duplicate it as text content,
    # which the conservative redactor would remove. Use typed structured output.
    return types.CallToolResult(content=[], structuredContent=result, isError=False)


async def main():
    async with stdio_server() as (receive, send):
        await server.run(receive, send, server.create_initialization_options())


if __name__ == "__main__":
    asyncio.run(main())
