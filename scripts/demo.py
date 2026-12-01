#!/usr/bin/env python3
"""Real stdio record -> inspect -> replay demo; only Python's standard library."""
import json
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]


def send(peer, message):
    peer.stdin.write(json.dumps(message) + "\n")
    peer.stdin.flush()


def receive(peer):
    line = peer.stdout.readline()
    if not line:
        raise RuntimeError("MCP process closed stdout unexpectedly")
    return json.loads(line)


def run_session(command, prefix):
    peer = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, text=True, cwd=ROOT)
    try:
        init_id = prefix + "-init"
        send(peer, {"jsonrpc": "2.0", "id": init_id, "method": "initialize",
                    "params": {"protocolVersion": "2025-11-25", "capabilities": {},
                               "clientInfo": {"name": "demo", "version": "1"}}})
        assert receive(peer)["id"] == init_id
        send(peer, {"jsonrpc": "2.0", "method": "notifications/initialized"})
        assert receive(peer)["method"] == "notifications/fixture/ready"
        send(peer, {"jsonrpc": "2.0", "id": prefix + "-list", "method": "tools/list"})
        assert receive(peer)["result"]["tools"][0]["name"] == "add"
        for label, a, delay in [("slow", 10, 160), ("fast", 20, 0)]:
            send(peer, {"jsonrpc": "2.0", "id": prefix + "-" + label, "method": "tools/call",
                        "params": {"name": "add", "arguments": {"a": a, "b": 2, "delay_ms": delay}}})
        responses = [receive(peer), receive(peer)]
        assert [response["id"] for response in responses] == [prefix + "-fast", prefix + "-slow"]
        assert [response["result"]["structuredContent"]["sum"] for response in responses] == [22, 12]
        peer.stdin.close()
        peer.stdin = None
        extra, error = peer.communicate(timeout=10)
        if peer.returncode != 0:
            raise RuntimeError(error)
        assert not extra, "Unexpected extra stdout"
        return [response["result"] for response in responses]
    finally:
        if peer.poll() is None:
            peer.kill()
            peer.communicate(timeout=5)


def main():
    subprocess.run(["cargo", "build", "--locked", "--bins"], cwd=ROOT, check=True)
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"], cwd=ROOT))
    binaries = Path(metadata["target_directory"]) / "debug"
    blackbox = str(binaries / "blackbox")
    fixture = str(binaries / "mcp-fixture")
    (ROOT / "work").mkdir(exist_ok=True)
    directory = Path(tempfile.mkdtemp(prefix="demo-", dir=ROOT / "work"))
    recording = str(directory / "session.jsonl")
    expected = run_session([blackbox, "record", "--out", recording, "--", fixture], "live")
    subprocess.run([blackbox, "inspect", "--recording", recording], check=True)
    replayed = run_session([blackbox, "replay", "--recording", recording], "replay")
    assert replayed == expected
    print("PASS: initialize, notifications, tools/list, concurrent calls, current IDs, strict replay")
    print("Recording:", recording)


if __name__ == "__main__":
    main()
