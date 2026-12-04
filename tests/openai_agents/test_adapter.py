"""Optional SDK tests: real pipe framing, MCP correlation and offline tripwire."""
import asyncio
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "examples/openai_agents"))

from stdio_mcp import AdapterError, BlackboxMCPServer, MAX_FRAME, inherited_stdio


class Peer:
    def __init__(self, handler):
        self.client_input, output = os.pipe()
        incoming, self.client_output = os.pipe()
        self.source = os.fdopen(incoming, "rb", buffering=0)
        self.destination = os.fdopen(output, "wb", buffering=0)
        self.error = None

        def run():
            try:
                handler(self)
            except BaseException as error:
                self.error = error

        self.thread = threading.Thread(target=run, daemon=True)
        self.thread.start()

    def read(self):
        return json.loads(self.source.readline())

    def send(self, message):
        self.destination.write(json.dumps(message).encode() + b"\n")

    def reply(self, request, result):
        self.send({"jsonrpc": "2.0", "id": request["id"], "result": result})

    def initialize(self):
        request = self.read()
        assert request["method"] == "initialize"
        self.reply(request, {"protocolVersion": "2025-11-25", "capabilities": {"tools": {}},
                             "serverInfo": {"name": "pipe-fixture", "version": "1"}})
        assert self.read()["method"] == "notifications/initialized"

    def close(self):
        os.close(self.client_input)
        os.close(self.client_output)
        self.destination.close()
        self.thread.join(timeout=2)
        self.source.close()
        assert not self.thread.is_alive(), "mock pipe peer did not stop"
        if self.error:
            raise self.error


TOOL = {"name": "add", "inputSchema": {"type": "object", "properties": {"a": {"type": "integer"}}}}


class AdapterTests(unittest.IsolatedAsyncioTestCase):
    async def test_parallel_ids_cache_invalidation_and_cleanup_with_open_stdin(self):
        def handler(peer):
            peer.initialize()
            request = peer.read()
            assert request["method"] == "tools/list"
            peer.reply(request, {"tools": [TOOL]})
            first, second = peer.read(), peer.read()
            assert first["id"] != second["id"]
            for request in [second, first]:
                peer.reply(request, {"content": [], "structuredContent": {
                    "a": request["params"]["arguments"]["a"]}, "isError": False})
            peer.send({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
            request = peer.read()
            assert request["method"] == "tools/list"
            peer.reply(request, {"tools": [TOOL]})
            # Deliberately keep destination open after the handler returns.

        peer = Peer(handler)

        async def scenario():
            async with BlackboxMCPServer(peer.client_input, peer.client_output) as server:
                tools = await server.list_tools()
                tools[0].inputSchema["properties"].clear()
                self.assertIn("a", (await server.list_tools())[0].inputSchema["properties"])
                results = await asyncio.gather(
                    server.call_tool("add", {"a": 11}), server.call_tool("add", {"a": 22}))
                self.assertEqual([r.structuredContent["a"] for r in results], [11, 22])
                while server.cached_tools is not None:
                    await asyncio.sleep(0)
                self.assertEqual((await server.list_tools())[0].name, "add")

        try:
            await asyncio.wait_for(scenario(), timeout=4)
        finally:
            peer.close()

    async def test_repeated_discovery_cursor_is_an_error(self):
        def handler(peer):
            peer.initialize()
            for _ in range(2):
                request = peer.read()
                assert request["method"] == "tools/list"
                peer.reply(request, {"tools": [TOOL], "nextCursor": "loop"})

        peer = Peer(handler)

        async def scenario():
            async with BlackboxMCPServer(peer.client_input, peer.client_output) as server:
                with self.assertRaisesRegex(AdapterError, "repeated tool discovery cursor"):
                    await server.list_tools()

        try:
            await asyncio.wait_for(scenario(), timeout=4)
        finally:
            peer.close()

    async def test_transport_refuses_ambiguous_truncated_and_oversized_frames(self):
        for data in [b'{"jsonrpc":"2.0","id":1,"id":2,"result":{}}\n',
                     b'{"jsonrpc":"2.0","id":1,"result":{"x":NaN}}\n',
                     b'{"jsonrpc":"2.0"}', b"x" * (MAX_FRAME + 1) + b"\n"]:
            with self.subTest(size=len(data)):
                def handler(peer):
                    try:
                        peer.destination.write(data)
                    except BrokenPipeError:
                        pass
                    peer.destination.close()

                peer = Peer(handler)

                async def scenario():
                    async with inherited_stdio(peer.client_input, peer.client_output) as (receive, _):
                        await receive.receive()

                try:
                    with self.assertRaises(ExceptionGroup) as error:
                        await asyncio.wait_for(scenario(), timeout=4)
                    self.assertNotIn("jsonrpc", str(error.exception))
                finally:
                    peer.close()


class OfflineGuardTests(unittest.TestCase):
    def test_caught_network_attempt_during_atexit_still_fails(self):
        with tempfile.TemporaryDirectory() as directory:
            target = Path(directory) / "target.py"
            target.write_text(
                "import atexit,socket\n"
                "def shutdown():\n"
                " try: socket.getaddrinfo('example.invalid',443)\n"
                " except RuntimeError: pass\n"
                "atexit.register(shutdown)\n")
            result = subprocess.run(
                [sys.executable, str(ROOT / "tests/fixtures/no_network.py"), str(target)],
                capture_output=True, timeout=5)
            self.assertEqual(result.returncode, 90)
            self.assertNotIn(b"example.invalid", result.stdout + result.stderr)

    def test_caught_network_or_process_attempt_still_fails_without_executing_it(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            marker = root / "launched"
            target = root / "target.py"
            target.write_text(
                "import socket,subprocess,sys\n"
                "try: socket.getaddrinfo('example.invalid',443)\n"
                "except RuntimeError: pass\n"
                "try: subprocess.run([sys.executable,'-c',"
                + repr(f"from pathlib import Path; Path({str(marker)!r}).touch()") + "])\n"
                "except RuntimeError: pass\n")
            result = subprocess.run(
                [sys.executable, str(ROOT / "tests/fixtures/no_network.py"), str(target)],
                capture_output=True, timeout=5)
            self.assertEqual(result.returncode, 90)
            self.assertFalse(marker.exists())
            self.assertNotIn(b"example.invalid", result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
