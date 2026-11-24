"""Stand-in `watchman` CLI that records each invocation, then runs the real binary."""

import json
import os
import subprocess
import sys

from contract import cli_argv
from trace_clients import record

args = sys.argv[1:]
request = sys.stdin.buffer.read() if any(a in {"-j", "--json-command"} for a in args) else None
result = subprocess.run([os.environ["WM_BIN"], *cli_argv(os.environ["WATCHMAN_SOCK"], *args)],
                        input=request, stdout=subprocess.PIPE)
try:
    response = json.loads(result.stdout)
except (ValueError, UnicodeDecodeError):
    response = {"error": "Non-JSON CLI response"}
record({"command": json.loads(request) if request else args, "response": response,
        "exit_code": result.returncode})
sys.stdout.buffer.write(result.stdout)
sys.exit(result.returncode)
