#!/usr/bin/env python3
"""Build CLI packages; execution smoke tests are limited to the native host."""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import tarfile
import tempfile

ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", choices=["aarch64-apple-darwin", "x86_64-apple-darwin", "x86_64-unknown-linux-gnu"])
    args = parser.parse_args()
    command = ["cargo", "build", "--release", "--locked", "--bin", "blackbox"]
    if args.target:
        command.extend(["--target", args.target])
    subprocess.run(command, cwd=ROOT, check=True)
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=ROOT))
    version = next(package["version"] for package in metadata["packages"]
                   if package["name"] == "agent-blackbox")
    rust = subprocess.check_output(["rustc", "--version", "--verbose"], cwd=ROOT, text=True)
    host = next(line.removeprefix("host: ") for line in rust.splitlines() if line.startswith("host: "))
    target = args.target or host
    target_directory = Path(metadata["target_directory"])
    if args.target:
        target_directory /= args.target
    binary = target_directory / "release" / "blackbox"
    expected_version = "blackbox " + version
    if target == host:
        assert subprocess.check_output([str(binary), "--version"], text=True).strip() == expected_version
    output = ROOT / "dist"
    output.mkdir(exist_ok=True)
    archive = output / f"blackbox-{version}-{target}.tar.gz"
    with tarfile.open(archive, "w:gz") as bundle:
        bundle.add(binary, arcname="blackbox")
        for name in ["LICENSE", "README.md"]:
            bundle.add(ROOT / name, arcname=name)
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    archive.with_suffix(archive.suffix + ".sha256").write_text(f"{digest}  {archive.name}\n")
    with tempfile.TemporaryDirectory() as directory:
        with tarfile.open(archive) as bundle:
            bundle.extractall(directory, filter="data")
        extracted = str(Path(directory) / "blackbox")
        if target == host:
            assert subprocess.check_output([extracted, "--version"], text=True).strip() == expected_version
            subprocess.run([extracted, "inspect", "--recording", str(ROOT / "examples" / "session.jsonl")], check=True)
    if target == host:
        print("Verified native package:", archive.name)
    else:
        print("Cross-compiled package (NOT execution-tested on this host):", archive.name)
    print("SHA-256:", digest)


if __name__ == "__main__":
    main()
