#!/usr/bin/env python3
"""Validate and package the exact ARM64 build produced by the trusted main workflow."""

import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tarfile
from pathlib import Path

BINARIES = [
    "llmux-server",
    "llmux-import",
    "llmux2-deploy",
    "llmux2-guard",
    "llmux2-probe",
    "llmux2-alert",
    "llmux2-autodeploy",
    "llmux2-reload",
]

SYSTEMD_UNITS = [
    "llmux2-autodeploy.service",
    "llmux2-autodeploy.timer",
    "llmux2-discovery.service",
    "llmux2-discovery.timer",
]

# Repo-owned shell entry points that ship beside the binaries and are
# installed where their systemd units run them. They are checked into the
# release like a binary, so the installed copy and the reviewed source are the
# same bytes.
SCRIPTS = [("llmux2-prune.sh", "deploy/prune.sh")]

# Reviewed data the release installs beside the tools. The parked-legs list is
# read by the prune wrapper (which refuses a copy that does not match its
# released hash) and by the deploy inventory guard, so it ships like a binary:
# the installed file and the reviewed source are the same bytes. The retire
# declaration is read the same way by that guard, and it explains a whole
# credential's supply leaving the candidate. The export filter's rules are read
# by `llmux2-deploy export-filter` from bin/, so the producer step a site
# writes needs no path argument.
DATA = [
    ("parked-legs.toml", "deploy/parked-legs.toml"),
    ("retire-credentials.toml", "deploy/retire-credentials.toml"),
    ("export-filter.toml", "deploy/export-filter.toml"),
    ("site-patch.toml", "deploy/site-patch.toml"),
    ("dump-omniroute.js", "deploy/producer/dump-omniroute.js"),
    ("refresh-export.conf", "deploy/producer/refresh-export.conf"),
    # The host-side producer and its drop-in: same contract, no container step.
    # The APSW wheel itself is site data (see deploy/producer/HOST.md).
    ("dump-omniroute.py", "deploy/producer/dump-omniroute.py"),
    ("refresh-export-host.conf", "deploy/producer/refresh-export-host.conf"),
]

# The retire declaration is the one optional entry: a release that clears it is
# the normal end of a completed retirement, so its absence is not a missing build
# input. The autodeploy removes the installed copy when a release omits it.
OPTIONAL_DATA = {"retire-credentials.toml"}


def run(args, **kwargs):
    return subprocess.run(args, check=True, text=True, capture_output=True, **kwargs)


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def glibc_versions(binary):
    output = run(["readelf", "-V", str(binary)]).stdout
    versions = set()
    for major, minor in re.findall(r"GLIBC_(\d+)\.(\d+)", output):
        versions.add((int(major), int(minor)))
    return versions


def main():
    if len(sys.argv) != 4:
        raise SystemExit("usage: package-arm64-release.py SHA RUN_ID RUN_ATTEMPT")
    sha, run_id, run_attempt = sys.argv[1:]
    if not re.fullmatch(r"[0-9a-f]{40}", sha):
        raise SystemExit("SHA must be a full lowercase commit id")

    target = Path("target/aarch64-unknown-linux-gnu/release")
    package = Path("dist") / f"llmux2-{sha}-aarch64-linux-gnu"
    package.mkdir(parents=True, exist_ok=True)

    files = []
    for name in BINARIES:
        source = target / name
        if not source.is_file():
            raise SystemExit(f"missing build output: {source}")
        header = run(["readelf", "-h", str(source)]).stdout
        if "AArch64" not in header or "ELF64" not in header:
            raise SystemExit(f"{name} is not an ELF64 AArch64 binary")
        versions = glibc_versions(source)
        if versions and max(versions) > (2, 34):
            raise SystemExit(
                f"{name} requires glibc {max(versions)}, newer than the production floor 2.34"
            )
        dest = package / name
        shutil.copy2(source, dest)
        dest.chmod(dest.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        files.append(
            {
                "name": name,
                "size": dest.stat().st_size,
                "sha256": sha256(dest),
            }
        )

    for name, relative in SCRIPTS:
        source = Path(relative)
        if not source.is_file():
            raise SystemExit(f"missing release script: {source}")
        dest = package / name
        shutil.copy2(source, dest)
        dest.chmod(0o700)
        files.append(
            {
                "name": name,
                "size": dest.stat().st_size,
                "sha256": sha256(dest),
            }
        )

    for name, relative in DATA:
        source = Path(relative)
        if not source.is_file():
            if name in OPTIONAL_DATA:
                continue
            raise SystemExit(f"missing release data: {source}")
        dest = package / name
        shutil.copy2(source, dest)
        dest.chmod(0o600)
        files.append(
            {
                "name": name,
                "size": dest.stat().st_size,
                "sha256": sha256(dest),
            }
        )

    systemd = package / "systemd"
    systemd.mkdir()
    systemd_files = []
    for unit in SYSTEMD_UNITS:
        dest = systemd / unit
        shutil.copy2(Path("deploy/systemd") / unit, dest)
        dest.chmod(0o600)
        systemd_files.append(
            {
                "name": unit,
                "size": dest.stat().st_size,
                "sha256": sha256(dest),
            }
        )

    version = run([str(package / "llmux-server"), "--version"]).stdout.strip()
    if sha not in version:
        raise SystemExit(f"llmux-server --version does not embed {sha}: {version}")

    sums = "".join(f"{entry['sha256']}  {entry['name']}\n" for entry in files)
    (package / "SHA256SUMS").write_text(sums)
    manifest = {
        "schema_version": 1,
        "commit_sha": sha,
        "target": "aarch64-unknown-linux-gnu",
        "glibc_max": [2, 34],
        "workflow_run_id": int(run_id),
        "workflow_run_attempt": int(run_attempt),
        "server_version": version,
        "files": files,
        "systemd_files": systemd_files,
    }
    (package / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")

    tar_path = Path("dist") / f"llmux2-{sha}-aarch64-linux-gnu.tar.gz"
    with tarfile.open(tar_path, "w:gz") as archive:
        archive.add(package, arcname=package.name)
    print(f"packaged {tar_path} sha256={sha256(tar_path)}")


if __name__ == "__main__":
    main()
