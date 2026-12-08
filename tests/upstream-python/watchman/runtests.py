#!/usr/bin/env python3
# vim:ts=4:sw=4:et:
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

import argparse
import json
import math
import multiprocessing
import os
import os.path
import queue
import random
import shutil
import signal
import sys
import threading
import time
import traceback
import unittest
from pathlib import Path

SUITE_ROOT = Path(__file__).resolve().parent
PROJECT_ROOT = SUITE_ROOT.parent
PYTHON_ROOT = SUITE_ROOT / "python"

for path in (str(PROJECT_ROOT), str(PYTHON_ROOT)):
    if path not in sys.path:
        sys.path.insert(0, path)

has_asyncio = sys.version_info >= (3, 5)
if has_asyncio:
    import asyncio

parser = argparse.ArgumentParser(
    description="Run the watchman unit and integration tests"
)
parser.add_argument("-v", "--verbosity", default=2, help="test runner verbosity")
parser.add_argument(
    "--keep",
    action="store_true",
    help="preserve all temporary files created during test execution",
)
parser.add_argument(
    "--keep-if-fail",
    action="store_true",
    help="preserve all temporary files created during test execution if failed",
)
parser.add_argument("files", nargs="*", help="specify which test files to run")
parser.add_argument(
    "--method", action="append", help="specify which python test method names to run"
)


def default_concurrency():
    if sys.version_info >= (3, 0):
        level = min(4, math.ceil(1.5 * multiprocessing.cpu_count()))
        if "CIRCLECI" in os.environ:
            level = level / 2
        return int(level)

    return 1


parser.add_argument(
    "--concurrency",
    default=default_concurrency(),
    type=int,
    help="How many tests to run at once",
)
parser.add_argument(
    "--watcher",
    action="store",
    default="auto",
    help="Specify which watcher should be used to run the tests",
)
parser.add_argument(
    "--debug-watchman",
    action="store_true",
    help="Pauses start up and prints out the PID for watchman server process."
    + "Forces concurrency to 1.",
)
parser.add_argument(
    "--watchman-path", action="store", help="Specify the path to the watchman binary"
)
parser.add_argument(
    "--win7", action="store_true", help="Set env to force win7 compatibility tests"
)
parser.add_argument(
    "--retry-flaky",
    action="store",
    type=int,
    default=2,
    help="How many additional times to retry flaky tests.",
)
parser.add_argument(
    "--testpilot-json",
    action="store_true",
    help="Output test results in Test Pilot JSON format",
)

args = parser.parse_args()

import pywatchman

from watchman.integration.lib import Interrupt, TempDir

# We test for this in a test case
os.environ["WATCHMAN_EMPTY_ENV_VAR"] = ""
os.environ["HGUSER"] = "John Smith <smith@example.com>"
os.environ["NOSCMLOG"] = "1"
os.environ["WATCHMAN_NO_SPAWN"] = "1"
os.environ["WATCHMAN_SRC_DIR"] = str(SUITE_ROOT)
os.environ["WATCHMAN_INTEGRATION_HELPERS"] = str(SUITE_ROOT / "integration")

if args.win7:
    os.environ["WATCHMAN_WIN7_COMPAT"] = "1"
if args.debug_watchman:
    os.environ["WATCHMAN_DEBUG_WATCHMAN"] = "1"

if args.watchman_path:
    args.watchman_path = os.path.realpath(args.watchman_path)
    bin_dir = os.path.dirname(args.watchman_path)
    os.environ["WATCHMAN_BINARY"] = args.watchman_path
else:
    watchman = shutil.which("watchman")
    bin_dir = os.path.dirname(watchman) if watchman else ""
    if watchman:
        os.environ["WATCHMAN_BINARY"] = os.path.realpath(watchman)

python_bin = os.path.dirname(sys.executable)
os.environ["WATCHMAN_PYTHON_BIN"] = python_bin
watchman_wait = os.path.join(
    python_bin, "watchman-wait.exe" if os.name == "nt" else "watchman-wait"
)
if os.path.exists(watchman_wait):
    os.environ["WATCHMAN_WAIT_PATH"] = watchman_wait

pythonpath = str(PYTHON_ROOT)
if os.environ.get("PYTHONPATH"):
    pythonpath += os.pathsep + os.environ["PYTHONPATH"]
os.environ["PYTHONPATH"] = pythonpath

if bin_dir:
    os.environ["PATH"] = "%s%s%s" % (
        os.path.abspath(bin_dir),
        os.pathsep,
        os.environ["PATH"],
    )

test_config = json.loads(os.environ.get("WATCHMAN_TEST_CONFIG") or "{}")
test_config["watcher"] = args.watcher
os.environ["WATCHMAN_TEST_CONFIG"] = json.dumps(test_config)

# We'll put all our temporary stuff under one dir so that we
# can clean it all up at the end
temp_dir = TempDir.get_temp_dir(args.keep)


def interrupt_handler(signo, frame):
    Interrupt.setInterrupted()


signal.signal(signal.SIGINT, interrupt_handler)


class Result(unittest.TestResult):
    # Make it easier to spot success/failure by coloring the status
    # green for pass, red for fail and yellow for skip.
    # also print the elapsed time per test
    transport = None
    encoding = None
    attempt = 0

    def shouldStop(self):
        if Interrupt.wasInterrupted():
            return True
        return super(Result, self).shouldStop()

    def startTest(self, test):
        self.startTime = time.time()
        super(Result, self).startTest(test)

    def addSuccess(self, test):
        elapsed = time.time() - self.startTime
        super(Result, self).addSuccess(test)
        if args.testpilot_json:
            print(
                json.dumps(
                    {
                        "op": "test_done",
                        "status": "passed",
                        "test": test.id(),
                        "start_time": self.startTime,
                        "end_time": time.time(),
                    }
                )
            )
        else:
            print(
                "\033[32mPASS\033[0m %s (%.3fs)%s"
                % (test.id(), elapsed, self._attempts())
            )

    def addSkip(self, test, reason):
        elapsed = time.time() - self.startTime
        super(Result, self).addSkip(test, reason)
        if args.testpilot_json:
            print(
                json.dumps(
                    {
                        "op": "test_done",
                        "status": "skipped",
                        "test": test.id(),
                        "details": reason,
                        "start_time": self.startTime,
                        "end_time": time.time(),
                    }
                )
            )
        else:
            print("\033[33mSKIP\033[0m %s (%.3fs) %s" % (test.id(), elapsed, reason))

    def __printFail(self, test, err):
        elapsed = time.time() - self.startTime
        t, val, trace = err
        if args.testpilot_json:
            print(
                json.dumps(
                    {
                        "op": "test_done",
                        "status": "failed",
                        "test": test.id(),
                        "details": "".join(traceback.format_exception(t, val, trace)),
                        "start_time": self.startTime,
                        "end_time": time.time(),
                    }
                )
            )
        else:
            print(
                "\033[31mFAIL\033[0m %s (%.3fs)%s\n%s"
                % (
                    test.id(),
                    elapsed,
                    self._attempts(),
                    "".join(traceback.format_exception(t, val, trace)),
                )
            )

    def addFailure(self, test, err):
        self.__printFail(test, err)
        super(Result, self).addFailure(test, err)

    def addError(self, test, err):
        self.__printFail(test, err)
        super(Result, self).addError(test, err)

    def setAttemptNumber(self, attempt):
        self.attempt = attempt

    def _attempts(self):
        if self.attempt > 0:
            return " (%d attempts)" % self.attempt
        return ""


def normalize_path(path):
    return os.path.normcase(os.path.realpath(os.fspath(path)))


def resolve_suite_path(path):
    candidate = Path(os.path.expanduser(path))
    if candidate.is_absolute():
        return candidate.resolve()

    invocation_cwd = Path(os.environ.get("WATCHMAN_UPSTREAM_TEST_CWD") or os.getcwd())
    for base in (SUITE_ROOT, PROJECT_ROOT, invocation_cwd, Path.cwd()):
        resolved = base / candidate
        if resolved.exists():
            return resolved.resolve()

    return (SUITE_ROOT / candidate).resolve()


def expandFilesList(files):
    """expand any dir names into a full list of files"""
    res = []
    for g in files:
        path = resolve_suite_path(g)
        if path.is_dir():
            for dirname, _dirs, dir_files in os.walk(path):
                for f in dir_files:
                    if not f.startswith("."):
                        res.append(normalize_path(Path(dirname) / f))
        else:
            res.append(normalize_path(path))
    return set(res)


selected_files = expandFilesList(args.files) if args.files else set()

default_excluded_files = {
    normalize_path(SUITE_ROOT / "integration" / name)
    for name in (
        "test_cppclient.py",
        "test_nodejs.py",
        "test_sock_perms.py",
    )
}


def shouldIncludeTestFile(filename):
    """used by our loader to respect the set of tests to run"""
    fname = normalize_path(filename.replace(".pyc", ".py"))
    if args.files:
        return fname in selected_files

    if fname in default_excluded_files:
        return False

    if args.method:
        # implies python tests only
        if not fname.endswith(".py"):
            return False

    return True


def shouldIncludeTestName(name):
    """used by our loader to respect the set of tests to run"""
    if args.method:
        for f in args.method:
            if f in name:
                # the strict original interpretation of this flag
                # was pretty difficult to use in practice, so we
                # now also allow substring matches against the
                # entire test name.
                return True
        return False
    return True


class Loader(unittest.TestLoader):
    """allows us to control the subset of which tests are run"""

    def getTestCaseNames(self, testCaseClass):
        names = super(Loader, self).getTestCaseNames(testCaseClass)
        return filter(lambda name: shouldIncludeTestName(name), names)

    def loadTestsFromModule(self, module, *args, **kw):
        if not shouldIncludeTestFile(module.__file__):
            return unittest.TestSuite()
        return super(Loader, self).loadTestsFromModule(module, *args, **kw)


loader = Loader()
suite = unittest.TestSuite()

directories = [
    SUITE_ROOT / "python" / "tests",
    SUITE_ROOT / "integration",
]

if has_asyncio:
    directories += [SUITE_ROOT / "test" / "async"]

for d in directories:
    suite.addTests(loader.discover(str(d), top_level_dir=str(PROJECT_ROOT)))

tls = threading.local()


# Manage printing from concurrent threads
# http://stackoverflow.com/a/3030755/149111
class ThreadSafeFile:
    def __init__(self, f):
        self.f = f
        self.lock = threading.RLock()
        self.nesting = 0

    def _getlock(self):
        self.lock.acquire()
        self.nesting += 1

    def _droplock(self):
        nesting = self.nesting
        self.nesting = 0
        for _ in range(nesting):
            self.lock.release()

    def __getattr__(self, name):
        if name == "softspace":
            return tls.softspace
        return getattr(self.f, name)

    def __setattr__(self, name, value):
        if name == "softspace":
            tls.softspace = value
        else:
            return object.__setattr__(self, name, value)

    def write(self, data):
        self._getlock()
        self.f.write(data)
        if data == "\n":
            self._droplock()

    def flush(self):
        self._getlock()
        self.f.flush()
        self._droplock()


sys.stdout = ThreadSafeFile(sys.stdout)

tests_queue = queue.Queue()
results_queue = queue.Queue()


def runner():
    if has_asyncio:
        # Each thread will have its own event loop
        asyncio.set_event_loop(asyncio.new_event_loop())

    while True:
        test = tests_queue.get()
        try:
            if test == "terminate":
                break

            if Interrupt.wasInterrupted():
                continue

            result = None
            for attempt in range(0, args.retry_flaky + 1):
                try:
                    result = Result()
                    result.setAttemptNumber(attempt)

                    if hasattr(test, "setAttemptNumber"):
                        test.setAttemptNumber(attempt)

                    test.run(result)

                    if hasattr(test, "setAttemptNumber") and not result.wasSuccessful():
                        # Facilitate retrying this possibly flaky test
                        continue

                    break
                except Exception as e:
                    print(e)

                    if hasattr(test, "setAttemptNumber") and not result.wasSuccessful():
                        # Facilitate retrying this possibly flaky test
                        continue

            if (
                result is not None
                and not result.wasSuccessful()
                and "TRAVIS" in os.environ
                and hasattr(test, "dumpLogs")
            ):
                test.dumpLogs()

            if result is not None:
                results_queue.put(result)

        finally:
            tests_queue.task_done()


def expand_suite(suite, target=None):
    """recursively expand a TestSuite into a list of TestCase"""
    if target is None:
        target = []
    for test in suite:
        if isinstance(test, unittest.TestSuite):
            expand_suite(test, target)
        else:
            target.append(test)

    # randomize both because we don't want tests to have relatively
    # dependency ordering and also because this can help avoid clumping
    # longer running tests together
    random.shuffle(target)
    return target


def queue_jobs(tests):
    for test in tests:
        tests_queue.put(test)


all_tests = expand_suite(suite)
if args.debug_watchman:
    args.concurrency = 1
elif len(all_tests) < args.concurrency:
    args.concurrency = len(all_tests)
queue_jobs(all_tests)

if args.concurrency > 1:
    for _ in range(args.concurrency):
        t = threading.Thread(target=runner)
        t.daemon = True
        t.start()
        # also send a termination sentinel
        tests_queue.put("terminate")

    # Wait for all tests to have been dispatched
    tests_queue.join()
else:
    # add a termination sentinel
    tests_queue.put("terminate")
    runner()

# Now pull out and aggregate the results
tests_run = 0
tests_failed = 0
tests_skipped = 0
while not results_queue.empty():
    res = results_queue.get()
    tests_run = tests_run + res.testsRun
    tests_failed = tests_failed + len(res.errors) + len(res.failures)
    tests_skipped = tests_skipped + len(res.skipped)

if not args.testpilot_json:
    print(
        "Ran %d, failed %d, skipped %d, concurrency %d"
        % (tests_run, tests_failed, tests_skipped, args.concurrency)
    )

if tests_failed or (tests_run == 0):
    if args.keep_if_fail:
        temp_dir.set_keep(True)
    if args.testpilot_json:
        # When outputting JSON, our return code indicates if we successfully
        # produced output or not, not whether the tests passed.  The JSON
        # output contains the detailed test pass/failure information.
        sys.exit(0)
    sys.exit(1)
