#!/usr/bin/env python3
"""Build, smoke test and bundle the native CLI for continuous delivery."""
import hashlib
import json
from pathlib import Path
import subprocess
import tarfile
import tempfile

ROOT = Path(__file__).resolve().parents[1]


def main():
    subprocess.run(["cargo", "build", "--release", "--locked", "--bin", "blackbox"],
                   cwd=ROOT, check=True)
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=ROOT))
    version = next(package["version"] for package in metadata["packages"]
                   if package["name"] == "agent-blackbox")
    rust = subprocess.check_output(["rustc", "--version", "--verbose"], cwd=ROOT, text=True)
    host = next(line.removeprefix("host: ") for line in rust.splitlines() if line.startswith("host: "))
    binary = Path(metadata["target_directory"]) / "release" / "blackbox"
    expected_version = "blackbox " + version
    assert subprocess.check_output([str(binary), "--version"], text=True).strip() == expected_version
    output = ROOT / "dist"
    output.mkdir(exist_ok=True)
    archive = output / f"blackbox-{version}-{host}.tar.gz"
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
        assert subprocess.check_output([extracted, "--version"], text=True).strip() == expected_version
        subprocess.run([extracted, "inspect", "--recording", str(ROOT / "examples" / "session.jsonl")], check=True)
    print("Verified native package:", archive.name)
    print("SHA-256:", digest)


if __name__ == "__main__":
    main()
