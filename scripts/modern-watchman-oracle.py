#!/usr/bin/env python3
"""Build or validate the source-pinned modern parity oracle; never install globally."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
PROFILE = ROOT / "docs/compatibility-profile.json"


def profile():
    data = json.loads(PROFILE.read_text())
    target = data["modern_oracle"]
    if data["primary_target"] != "modern":
        raise ValueError("primary_target must be modern")
    if target["repository"] != "https://github.com/facebook/watchman.git":
        raise ValueError("modern oracle must use the upstream repository")
    revision = target["source_revision"]
    if len(revision) != 40 or any(c not in "0123456789abcdef" for c in revision):
        raise ValueError("modern oracle requires a full source revision")
    if not isinstance(target["version"], str) or not target["version"]:
        raise ValueError("modern oracle requires a version")
    required_settings = {
        "CMAKE_BUILD_TYPE", "BUILD_SHARED_LIBS", "USE_SYS_PYTHON", "ENABLE_EDEN_SUPPORT",
        "WATCHMAN_STATE_DIR", "INSTALL_WATCHMAN_STATE_DIR", "WATCHMAN_USE_XDG_STATE_HOME",
        "WATCHMAN_VERSION_OVERRIDE",
    }
    settings = target["cmake_defines"]
    if (not isinstance(settings, dict) or set(settings) != required_settings
            or not all(isinstance(value, str) for value in settings.values())):
        raise ValueError("modern oracle requires a version and build settings")
    return data, target


def output(args, cwd=None):
    return subprocess.check_output(args, cwd=cwd, text=True, timeout=30).strip()


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def host(data):
    system = {"Linux": "linux", "Darwin": "macos"}.get(platform.system())
    architecture = platform.machine()
    if not any(h["os"] == system and h["architecture"] == architecture
               for h in data["supported_hosts"]):
        raise ValueError(f"unsupported parity host: {platform.system()} {architecture}")
    return {"os": system, "architecture": architecture}


def source_identity(source, target):
    if output(["git", "remote", "get-url", "origin"], source) != target["repository"]:
        raise ValueError("modern oracle source has an unexpected origin")
    if output(["git", "rev-parse", "HEAD"], source) != target["source_revision"]:
        raise ValueError("modern oracle source revision mismatch")
    if output(["git", "status", "--porcelain", "--untracked-files=all"], source):
        raise ValueError("modern oracle source checkout is dirty")


def build_identity(source, cache, oracle, data, target):
    source_identity(source, target)
    settings = {}
    for line in cache.read_text().splitlines():
        if line and not line.startswith(("#", "//")) and "=" in line and ":" in line:
            name, value = line.split("=", 1)
            settings[name.split(":", 1)[0]] = value
    for name, expected in target["cmake_defines"].items():
        if settings.get(name) != expected:
            raise ValueError(f"modern oracle build setting mismatch: {name}")
    if Path(settings.get("CMAKE_HOME_DIRECTORY", "")).resolve() != source:
        raise ValueError("modern oracle build cache belongs to a different source directory")
    if not oracle.is_file() or not os.access(oracle, os.X_OK):
        raise ValueError(f"modern oracle is not executable: {oracle}")
    version = output([str(oracle), "--version"])
    if version != target["version"]:
        raise ValueError(f"modern oracle version mismatch: {version}")
    return {
        "repository": target["repository"],
        "revision": target["source_revision"],
        "source_dir": str(source),
        "cache": str(cache),
        "cache_sha256": sha256(cache),
        "oracle": str(oracle),
        "version": version,
        "sha256": sha256(oracle),
        "host": host(data),
    }


def check(data, target, environ):
    required = ["WATCHMAN_CPP_BIN", "WATCHMAN_ORACLE_RECEIPT", "WATCHMAN_ORACLE_SOURCE_DIR"]
    for name in required:
        if not environ.get(name):
            raise ValueError(f"modern parity requires {name}")
        if not Path(environ[name]).is_absolute():
            raise ValueError(f"{name} must be an absolute path")
    oracle = Path(environ["WATCHMAN_CPP_BIN"]).resolve()
    source = Path(environ["WATCHMAN_ORACLE_SOURCE_DIR"]).resolve()
    receipt = json.loads(Path(environ["WATCHMAN_ORACLE_RECEIPT"]).read_text())
    cache = Path(receipt["cache"])
    if not cache.is_absolute():
        raise ValueError("modern oracle build cache must be an absolute path")
    # Compare bytes before executing even --version on a supplied oracle.
    if sha256(oracle) != receipt["sha256"]:
        raise ValueError("modern oracle executable digest differs from its build receipt")
    actual = build_identity(source, cache, oracle, data, target)
    if receipt != actual:
        raise ValueError("modern oracle receipt does not match the live source/build identity")
    return actual["sha256"]


def build(prefix, data, target):
    host(data)
    prefix = prefix.resolve()
    prefix.mkdir(parents=True, exist_ok=False)
    source = prefix / "source"
    build_dir = prefix / "build"
    install = prefix / "install"
    subprocess.run(["git", "init", "--quiet", str(source)], check=True)
    subprocess.run(["git", "remote", "add", "origin", target["repository"]], cwd=source, check=True)
    subprocess.run(["git", "fetch", "--depth=1", "origin", target["source_revision"]], cwd=source, check=True)
    subprocess.run(["git", "checkout", "--detach", "FETCH_HEAD"], cwd=source, check=True)
    source_identity(source, target)
    env = os.environ.copy()
    for name in ("WATCHMAN_VERSION_OVERRIDE", "FBSOURCE_DATE", "FBSOURCE_HASH"):
        env.pop(name, None)
    # getdeps owns dependency preparation; no system-package substitutions or sudo.
    subprocess.run([
        sys.executable, "build/fbcode_builder/getdeps.py", "build", "watchman",
        "--src-dir", str(source), "--build-dir", str(build_dir),
        "--install-dir", str(install), "--scratch-path", str(prefix / "deps"),
        "--build-type", "Release", "--num-jobs", "2", "--no-build-cache",
        "--extra-cmake-defines", json.dumps(target["cmake_defines"]),
    ], cwd=source, env=env, check=True)
    oracle = install / "bin/watchman"
    receipt = prefix / "watchman-oracle-receipt.json"
    identity = build_identity(source, build_dir / "CMakeCache.txt", oracle, data, target)
    receipt.write_text(json.dumps(identity, indent=2) + "\n")
    for name, value in [("WATCHMAN_CPP_BIN", oracle), ("WATCHMAN_ORACLE_RECEIPT", receipt),
                        ("WATCHMAN_ORACLE_SOURCE_DIR", source)]:
        print(f"{name}={value}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("profile", help="validate the modern target declaration")
    commands.add_parser("check", help="validate WATCHMAN_CPP_BIN and its source/build receipt; print SHA-256")
    builder = commands.add_parser("build", help="build into a new private directory and record identity")
    builder.add_argument("prefix", type=Path)
    args = parser.parse_args()
    try:
        data, target = profile()
        if args.command == "check":
            print(check(data, target, os.environ))
        elif args.command == "build":
            build(args.prefix, data, target)
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        print(f"modern oracle: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
