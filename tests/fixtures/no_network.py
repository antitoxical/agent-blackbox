"""Regression tripwire for the offline SDK example, not an OS sandbox.

Run the target in this process so attempted network/process calls fail the
test even when a library catches the raised exception. Imports happen only
after installing the hook. Local asyncio socketpairs remain supported.
"""
import atexit
import os
import runpy
import sys

attempts = []


def audit(event, arguments):
    if event in {
        "socket.connect", "socket.getaddrinfo", "socket.bind", "socket.sendto", "socket.sendmsg",
        "subprocess.Popen", "os.system", "os.posix_spawn", "os.exec", "os.fork", "os.forkpty",
    }:
        attempts.append(event)
        raise RuntimeError("offline example attempted external I/O")


sys.addaudithook(audit)
# Register before SDK imports so their later atexit exporters run first. A late,
# caught telemetry attempt must still make an otherwise successful run fail.
atexit.register(lambda: os._exit(90) if attempts else None)
sys.argv = sys.argv[1:]
try:
    # Match normal `python /absolute/path/agent.py` module lookup.
    from pathlib import Path
    sys.path.insert(0, str(Path(sys.argv[0]).resolve().parent))
    runpy.run_path(sys.argv[0], run_name="__main__")
finally:
    if attempts:
        print("Offline SDK example attempted forbidden I/O", file=sys.stderr)
        raise SystemExit(90)
