"""Observe real client calls without modifying requests, responses, or fallbacks."""

import json
import os
import subprocess
import sys


def clean(value):
    if isinstance(value, bytes):
        return value.decode("utf-8", "replace")
    if isinstance(value, dict):
        return {clean(k): clean(v) for k, v in value.items()}
    if isinstance(value, (tuple, list)):
        return [clean(v) for v in value]
    if type(value).__name__ == "bserobj_tuple":
        # Mercurial's immutable BSER objects expose fields as attributes.
        keys = ("version", "watch", "relative_path", "clock", "files", "error",
                "is_fresh_instance", "state-enter", "state-leave", "name", "mode",
                "mtime", "size", "exists")
        return {key: clean(getattr(value, key)) for key in keys if hasattr(value, key)}
    return value


def record(value):
    value["client_pid"] = os.getpid()
    with open(os.environ["WM_TRACE"], "a") as log:
        log.write(json.dumps(clean(value), default=repr) + "\n")


def observe(module):
    original = module.client.query

    def query(self, *args):
        try:
            response = original(self, *args)
        except Exception as error:
            record({"command": args, "error": str(error)})
            raise
        record({"command": args, "response": response})
        return response

    module.client.query = query
    receive = module.client.receive

    def received(self):
        response = receive(self)
        record({"received": response})
        return response

    module.client.receive = received


def observe_django():
    from django.core.signals import request_finished
    from django.utils.autoreload import WatchmanReloader

    original = WatchmanReloader.update_watches

    def update_watches(self):
        result = original(self)
        record({"django_watches_ready": True})
        return result

    def finished(**kwargs):
        record({"django_request_finished": True})

    WatchmanReloader.update_watches = update_watches
    request_finished.connect(finished, weak=False)


def uisetup(ui):
    # Mercurial uses its bundled client, rather than the PyPI pywatchman module.
    from hgext.fsmonitor import pywatchman
    observe(pywatchman)


if __name__ == "__main__":
    args = sys.argv[1:]
    request = sys.stdin.buffer.read() if any(a in {"-j", "--json-command"} for a in args) else None
    result = subprocess.run([os.environ["WM_BIN"], "--sockname=" + os.environ["WATCHMAN_SOCK"],
                             "--no-spawn", "--no-local", "--statefile=/work/runtime/daemon/state",
                             "--pidfile=/work/runtime/pid", "--logfile=/work/results/watchman.log",
                             "--no-save-state", "--output-encoding=json", *args],
                            input=request, stdout=subprocess.PIPE)
    try:
        response = json.loads(result.stdout)
    except (ValueError, UnicodeDecodeError):
        response = {"error": "Non-JSON CLI response"}
    record({"command": json.loads(request) if request else args, "response": response,
            "exit_code": result.returncode})
    sys.stdout.buffer.write(result.stdout)
    sys.exit(result.returncode)
