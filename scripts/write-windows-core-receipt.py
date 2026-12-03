#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Write the Windows Core build receipt beside the Manual Build archive."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
from zipfile import ZipFile


TARGETS = {"x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"}


def digest(stream):
    hasher = hashlib.sha256()
    for block in iter(lambda: stream.read(1024 * 1024), b""):
        hasher.update(block)
    return hasher.hexdigest()


def positive_number(name):
    value = os.environ.get(name, "")
    if not re.fullmatch(r"[1-9][0-9]*", value):
        raise ValueError(f"{name} must be a positive integer")
    return value


def make_receipt(binary, archive, target):
    commit = subprocess.check_output(
        ["git", "rev-parse", "--verify", "HEAD"], text=True
    ).strip()
    if subprocess.run(["git", "diff", "--quiet", "HEAD", "--"], check=False).returncode:
        raise ValueError("Cannot record a Core receipt for modified tracked source files")
    if not re.fullmatch(r"[a-f0-9]{40}", commit):
        raise ValueError("Expected the full checked-out Core commit")
    if target not in TARGETS or binary.name != "aioncore.exe":
        raise ValueError("Expected a Windows target and aioncore.exe")
    match = re.fullmatch(rf"aioncore-([a-f0-9]{{7,40}})-{re.escape(target)}\.zip", archive.name)
    if not match or not commit.startswith(match[1]):
        raise ValueError("Archive filename does not match the checked-out Core commit/target")

    repository = os.environ.get("GITHUB_REPOSITORY", "").lower()
    if (
        not re.fullmatch(r"[a-z0-9][a-z0-9-]{0,38}/[a-z0-9_.-]{1,100}", repository)
        or repository.split("/")[1] in {".", ".."}
    ):
        raise ValueError("Expected the Core GitHub owner/repository")
    run_id = positive_number("GITHUB_RUN_ID")
    attempt = positive_number("GITHUB_RUN_ATTEMPT")
    if binary.stat().st_size == 0:
        raise ValueError("Core executable is empty")
    with binary.open("rb") as file:
        binary_hash = digest(file)
    # Bind the recorded binary digest to the actual archive contents, not just
    # to a file in the build directory which may not have been packaged.
    with ZipFile(archive) as zipped:
        if zipped.namelist() != ["aioncore.exe"]:
            raise ValueError("Core Windows archive must contain exactly one aioncore.exe")
        with zipped.open("aioncore.exe") as file:
            if digest(file) != binary_hash:
                raise ValueError("Packaged Core does not match the compiled executable")
    with archive.open("rb") as file:
        archive_hash = digest(file)
    return {
        "schemaVersion": 1,
        "repository": repository,
        "runId": run_id,
        "runAttempt": attempt,
        "commit": commit,
        "target": target,
        "archive": {"name": archive.name, "sha256": archive_hash},
        "binary": {"name": binary.name, "sha256": binary_hash},
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--archive", type=Path, required=True)
    parser.add_argument("--target", choices=sorted(TARGETS), required=True)
    args = parser.parse_args()
    receipt = make_receipt(args.binary, args.archive, args.target)
    output = args.archive.parent / "aioncore-build.json"
    output.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    print(f"Recorded Core {receipt['commit']} and Windows artifact digests in {output.name}")


if __name__ == "__main__":
    main()
