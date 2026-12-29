#!/usr/bin/env python3
"""Build or validate the source-pinned parity oracles; never install globally."""

import argparse
import json
import os
import platform
import re
import subprocess
import sys
from pathlib import Path

from filehash import sha256_file

ROOT = Path(__file__).resolve().parents[1]
PROFILE = ROOT / "docs/compatibility-profile.json"
ORACLE_ENV = ("WATCHMAN_CPP_BIN", "WATCHMAN_ORACLE_RECEIPT", "WATCHMAN_ORACLE_SOURCE_DIR")


def profile(path=PROFILE):
    data = json.loads(path.read_text())
    target = data["modern_oracle"]
    if data["primary_target"] != "modern":
        raise ValueError("primary_target must be modern")
    if target["repository"] != "https://github.com/facebook/watchman.git":
        raise ValueError("modern oracle must use the upstream repository")
    revision = target["source_revision"]
    if not re.fullmatch(r"[0-9a-f]{40}", revision):
        raise ValueError("modern oracle requires a full source revision")
    if not isinstance(target["version"], str) or not target["version"]:
        raise ValueError("modern oracle requires a version")
    required_settings = {
        "CMAKE_BUILD_TYPE",
        "BUILD_SHARED_LIBS",
        "USE_SYS_PYTHON",
        "ENABLE_EDEN_SUPPORT",
        "WATCHMAN_STATE_DIR",
        "INSTALL_WATCHMAN_STATE_DIR",
        "WATCHMAN_USE_XDG_STATE_HOME",
        "WATCHMAN_VERSION_OVERRIDE",
    }
    settings = target["cmake_defines"]
    if (
        not isinstance(settings, dict)
        or set(settings) != required_settings
        or not all(isinstance(value, str) for value in settings.values())
    ):
        raise ValueError("modern oracle requires a version and build settings")
    return data, target


def check_installer(data):
    """The declared macOS build command must be what the installer runs."""
    macos = data["macos_oracle"]
    installer = (ROOT / macos["installer"]).read_text()
    if macos["build_command"].replace("PREFIX", '"$prefix"') not in installer:
        raise ValueError(f"{macos['installer']} does not run the declared macos_oracle.build_command")


def output(args, cwd=None):
    return subprocess.check_output(args, cwd=cwd, text=True, timeout=30).strip()


def host(data):
    system = {"Linux": "linux", "Darwin": "macos"}.get(platform.system())
    architecture = platform.machine()
    if not any(h["os"] == system and h["architecture"] == architecture for h in data["supported_hosts"]):
        raise ValueError(f"unsupported parity host: {platform.system()} {architecture}")
    return {"os": system, "architecture": architecture}


def source_identity(source, target):
    if output(["git", "remote", "get-url", "origin"], source) != target["repository"]:
        raise ValueError("oracle source has an unexpected origin")
    if output(["git", "rev-parse", "HEAD"], source) != target["source_revision"]:
        raise ValueError("oracle source revision mismatch")
    if output(["git", "status", "--porcelain", "--untracked-files=all"], source):
        raise ValueError("oracle source checkout is dirty")


def oracle_identity(source, oracle, target, label, exact_version):
    """Identity of an oracle executable built from the pinned source checkout."""
    source_identity(source, target)
    if not oracle.is_file() or not os.access(oracle, os.X_OK):
        raise ValueError(f"{label} oracle is not executable: {oracle}")
    version = output([str(oracle), "--version"])
    if version != target["version"] if exact_version else not version.startswith(target["version"]):
        raise ValueError(f"{label} oracle version mismatch: {version}")
    return {
        "repository": target["repository"],
        "revision": target["source_revision"],
        "source_dir": str(source),
        "oracle": str(oracle),
        "version": version,
        "sha256": sha256_file(oracle),
    }


def build_identity(source, cache, oracle, data, target):
    identity = oracle_identity(source, oracle, target, "modern", exact_version=True)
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
    return {**identity, "cache": str(cache), "cache_sha256": sha256_file(cache), "host": host(data)}


def supplied_oracle(environ):
    paths = {}
    for name in ORACLE_ENV:
        if not environ.get(name):
            raise ValueError(f"parity requires {name}")
        if not Path(environ[name]).is_absolute():
            raise ValueError(f"{name} must be an absolute path")
        paths[name] = Path(environ[name])
    receipt = json.loads(paths["WATCHMAN_ORACLE_RECEIPT"].read_text())
    return paths["WATCHMAN_CPP_BIN"].resolve(), paths["WATCHMAN_ORACLE_SOURCE_DIR"].resolve(), receipt


def check(data, target, environ, legacy=False):
    label = "legacy" if legacy else "modern"
    oracle, source, receipt = supplied_oracle(environ)
    if sha256_file(oracle) != receipt["sha256"]:
        raise ValueError(f"{label} oracle executable digest differs from its build receipt")
    if legacy:
        actual = oracle_identity(source, oracle, target, label, exact_version=False)
    else:
        cache = Path(receipt["cache"])
        if not cache.is_absolute():
            raise ValueError("modern oracle build cache must be an absolute path")
        actual = build_identity(source, cache, oracle, data, target)
    if receipt != actual:
        raise ValueError(f"{label} oracle receipt does not match the live source/build identity")
    return actual["sha256"]


def record_legacy(prefix, source, data):
    target = data["macos_oracle"]
    oracle = prefix / "bin/watchman"
    receipt = prefix / "watchman-oracle-receipt.json"
    receipt.write_text(
        json.dumps(oracle_identity(source, oracle, target, "legacy", exact_version=False), indent=2) + "\n"
    )
    for name, value in [
        ("WATCHMAN_CPP_BIN", oracle),
        ("WATCHMAN_ORACLE_RECEIPT", receipt),
        ("WATCHMAN_ORACLE_SOURCE_DIR", source),
    ]:
        print(f"{name}={value}")


def fetch_source(source, target):
    source.mkdir(parents=True, exist_ok=False)
    subprocess.run(["git", "init", "--quiet", str(source)], check=True)
    subprocess.run(["git", "remote", "add", "origin", target["repository"]], cwd=source, check=True)
    subprocess.run(["git", "fetch", "--depth=1", "origin", target["source_revision"]], cwd=source, check=True)
    subprocess.run(["git", "checkout", "--detach", "FETCH_HEAD"], cwd=source, check=True)
    source_identity(source, target)


def build(prefix, data, target):
    host(data)
    prefix = prefix.resolve()
    prefix.mkdir(parents=True, exist_ok=False)
    source = prefix / "source"
    build_dir = prefix / "build"
    install = prefix / "install"
    fetch_source(source, target)
    env = os.environ.copy()
    for name in ("WATCHMAN_VERSION_OVERRIDE", "FBSOURCE_DATE", "FBSOURCE_HASH"):
        env.pop(name, None)
    # getdeps owns dependency preparation; no system-package substitutions or sudo.
    subprocess.run(
        [
            sys.executable,
            "build/fbcode_builder/getdeps.py",
            "build",
            "watchman",
            "--src-dir",
            str(source),
            "--build-dir",
            str(build_dir),
            "--install-dir",
            str(install),
            "--scratch-path",
            str(prefix / "deps"),
            "--build-type",
            "Release",
            "--num-jobs",
            "2",
            "--no-build-cache",
            "--extra-cmake-defines",
            json.dumps(target["cmake_defines"]),
        ],
        cwd=source,
        env=env,
        check=True,
    )
    oracle = install / "bin/watchman"
    receipt = prefix / "watchman-oracle-receipt.json"
    identity = build_identity(source, build_dir / "CMakeCache.txt", oracle, data, target)
    receipt.write_text(json.dumps(identity, indent=2) + "\n")
    for name, value in zip(ORACLE_ENV, [oracle, receipt, source], strict=True):
        print(f"{name}={value}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("profile", help="validate the modern target declaration and the macOS installer command")
    checker = commands.add_parser("check", help="validate WATCHMAN_CPP_BIN and its source/build receipt; print SHA-256")
    checker.add_argument(
        "--target",
        choices=["modern", "legacy"],
        default="modern",
        help="legacy validates the source-built macOS 4.9 oracle",
    )
    builder = commands.add_parser("build", help="build into a new private directory and record identity")
    builder.add_argument("prefix", type=Path)
    fetcher = commands.add_parser("fetch-legacy", help="fetch the pinned macOS 4.9 source into a new directory")
    fetcher.add_argument("source", type=Path)
    recorder = commands.add_parser(
        "record-legacy", help="record the receipt of a macOS 4.9 oracle installed under PREFIX"
    )
    recorder.add_argument("prefix", type=Path)
    recorder.add_argument("source", type=Path)
    args = parser.parse_args()
    try:
        data, target = profile()
        if args.command == "profile":
            check_installer(data)
        elif args.command == "check":
            print(
                check(
                    data,
                    data["macos_oracle"] if args.target == "legacy" else target,
                    os.environ,
                    legacy=args.target == "legacy",
                )
            )
        elif args.command == "fetch-legacy":
            fetch_source(args.source.resolve(), data["macos_oracle"])
        elif args.command == "record-legacy":
            record_legacy(args.prefix.resolve(), args.source.resolve(), data)
        elif args.command == "build":
            build(args.prefix, data, target)
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        print(f"oracle: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
