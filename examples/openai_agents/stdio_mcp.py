"""Agents SDK MCPServer over inherited pipes; no subprocess or network transport.

The official MCP ClientSession owns request IDs, response correlation and typed
messages. The small transport below supplies its memory-stream pair using Unix
asyncio pipes, so cancellation does not leave a blocking stdin worker behind.
"""
import asyncio
from contextlib import AsyncExitStack, asynccontextmanager
from datetime import timedelta
import json
import os

import anyio
from agents.mcp import MCPServer
from mcp import ClientSession, types
from mcp.shared.message import SessionMessage

MAX_FRAME = 1024 * 1024


class AdapterError(RuntimeError):
    """Fixed diagnostics only: never include protocol payloads."""


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise AdapterError("ambiguous mock JSON")
        result[key] = value
    return result


def invalid_constant(value):
    raise AdapterError("non-finite mock JSON")


class PipeOutput(asyncio.Protocol):
    """Documented asyncio flow-control callbacks bound pending pipe writes."""

    def __init__(self):
        self.ready = asyncio.Event()
        self.ready.set()
        self.closed = False

    def connection_made(self, transport):
        self.transport = transport

    def pause_writing(self):
        self.ready.clear()

    def resume_writing(self):
        self.ready.set()

    def connection_lost(self, exc):
        self.closed = True
        self.ready.set()

    async def write(self, data):
        if self.closed:
            raise AdapterError("mock output closed")
        self.transport.write(data)
        await self.ready.wait()
        if self.closed:
            raise AdapterError("mock output closed")


@asynccontextmanager
async def inherited_stdio(input_fd, output_fd):
    loop = asyncio.get_running_loop()
    # Own duplicates, never the application's original standard handles.
    with os.fdopen(os.dup(input_fd), "rb", buffering=0) as source, os.fdopen(
        os.dup(output_fd), "wb", buffering=0
    ) as destination:
        reader = asyncio.StreamReader(limit=MAX_FRAME)
        incoming, _ = await loop.connect_read_pipe(
            lambda: asyncio.StreamReaderProtocol(reader), source
        )
        outgoing = None
        try:
            outgoing, writer = await loop.connect_write_pipe(PipeOutput, destination)
            receive_writer, receive = anyio.create_memory_object_stream(0)
            send, send_reader = anyio.create_memory_object_stream(0)

            async def read_messages():
                async with receive_writer:
                    while True:
                        try:
                            line = await reader.readline()
                            if not line:
                                return
                            if len(line) > MAX_FRAME or not line.endswith(b"\n"):
                                raise AdapterError("invalid mock frame")
                            value = json.loads(line, object_pairs_hook=unique_object,
                                               parse_constant=invalid_constant)
                            message = types.JSONRPCMessage.model_validate(value)
                        except Exception:
                            raise AdapterError("invalid mock frame") from None
                        await receive_writer.send(SessionMessage(message))

            async def write_messages():
                async with send_reader:
                    async for message in send_reader:
                        data = message.message.model_dump_json(
                            by_alias=True, exclude_none=True
                        ).encode("utf-8") + b"\n"
                        if len(data) > MAX_FRAME:
                            raise AdapterError("outgoing MCP frame exceeds limit")
                        await writer.write(data)

            async with receive, send, anyio.create_task_group() as tasks:
                tasks.start_soon(read_messages)
                tasks.start_soon(write_messages)
                try:
                    yield receive, send
                finally:
                    tasks.cancel_scope.cancel()
        finally:
            incoming.close()
            if outgoing is not None:
                outgoing.close()


class BlackboxMCPServer(MCPServer):
    """Use in Agent(mcp_servers=[server]) after entering its async context.

    Pipe descriptors must point to `blackbox run` (or a live `record` proxy).
    There is no server command, fixture path, URL, retry or live fallback here.
    Tool discovery is cached; tools/list_changed invalidates the cache.
    """

    def __init__(self, input_fd=0, output_fd=1):
        super().__init__(use_structured_content=True, failure_error_function=None)
        self.input_fd = input_fd
        self.output_fd = output_fd
        self.session = None
        self._stack = None
        self._tools = None
        self._tools_generation = 0

    @property
    def name(self):
        return "blackbox"

    @property
    def cached_tools(self):
        return None if self._tools is None else [t.model_copy(deep=True) for t in self._tools]

    async def _message(self, message):
        if isinstance(message, types.ServerNotification) and isinstance(
            message.root, types.ToolListChangedNotification
        ):
            self._tools_generation += 1
            self._tools = None

    async def connect(self):
        if self._stack is not None:
            raise AdapterError("adapter already connected")
        stack = AsyncExitStack()
        try:
            streams = await stack.enter_async_context(
                inherited_stdio(self.input_fd, self.output_fd)
            )
            self.session = await stack.enter_async_context(
                ClientSession(
                    *streams,
                    read_timeout_seconds=timedelta(seconds=30),
                    client_info=types.Implementation(name="blackbox-agents", version="1"),
                    message_handler=self._message,
                )
            )
            await self.session.initialize()
        except BaseException:
            await stack.aclose()
            self.session = None
            raise
        self._stack = stack

    async def cleanup(self):
        try:
            if self._stack is not None:
                await self._stack.aclose()
        finally:
            self._stack = self.session = self._tools = None

    async def __aenter__(self):
        await self.connect()
        return self

    async def __aexit__(self, *exc):
        await self.cleanup()

    def _connected(self):
        if self.session is None:
            raise AdapterError("adapter is not connected")
        return self.session

    async def list_tools(self, run_context=None, agent=None):
        session = self._connected()
        if self._tools is None:
            generation = self._tools_generation
            tools, seen, cursor = [], set(), None
            for _ in range(64):
                page = await session.list_tools(cursor=cursor)
                tools.extend(page.tools)
                if len(tools) > 1024:
                    raise AdapterError("tool discovery limit exceeded")
                cursor = page.nextCursor
                if cursor is None:
                    if generation == self._tools_generation:
                        self._tools = tools
                    return [t.model_copy(deep=True) for t in tools]
                if cursor in seen:
                    raise AdapterError("repeated tool discovery cursor")
                seen.add(cursor)
            else:
                raise AdapterError("tool discovery page limit exceeded")
        return self.cached_tools

    async def call_tool(self, tool_name, arguments, meta=None):
        return await self._connected().call_tool(tool_name, arguments, meta=meta)

    async def list_prompts(self):
        raise AdapterError("prompts are outside this adapter contract")

    async def get_prompt(self, name, arguments=None):
        raise AdapterError("prompts are outside this adapter contract")
