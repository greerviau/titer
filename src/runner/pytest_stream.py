"""Appends each result to results.jsonl beside this file once pytest is done with the test.

The first line has the rootdir that the files are relative to. Every other line has the
fields that pytest's junit file has for a test. pytest writes that file only when the whole
run ends, so a run that titer stops has none. Every test that pytest collected has a
"pending" line first, since base can collect other parameters than head.
"""

import json
import os
import sys

import pytest

_DIR = os.path.dirname(os.path.abspath(__file__))

# titer put this directory first in PYTHONPATH. Only base runs load this file, so a test
# must not see it. An xdist worker finds the file through sys.path, which it gets from the
# main process. titer puts a line that defines PYTHONPATH_WAS_SET in front of this file.
_first, _, _rest = os.environ.get("PYTHONPATH", "").partition(os.pathsep)
if _first and os.path.abspath(_first) == _DIR:
    if _rest or PYTHONPATH_WAS_SET:
        os.environ["PYTHONPATH"] = _rest
    else:
        del os.environ["PYTHONPATH"]


def pytest_configure(config):
    sys.path[:] = [p for p in sys.path if os.path.abspath(p) != _DIR]
    # An xdist worker sends its reports to the main process, which writes them.
    if not hasattr(config, "workerinput"):
        # pytest before 6.1 has no rootpath.
        rootdir = getattr(config, "rootpath", None) or config.rootdir
        _write({"rootdir": str(rootdir)})
        config.pluginmanager.register(Stream(), "titer-stream")


def _append(nodeid, file, result):
    names, bracket, params = nodeid.partition("[")
    path, *names = names.split("::")
    module = path.replace("/", ".")
    names.insert(0, module[:-3] if module.endswith(".py") else module)
    case = {
        "classname": ".".join(names[:-1]),
        "name": names[-1] + bracket + params,
        "file": file,
        "result": result,
    }
    _write(case)


def _write(line):
    with open(os.path.join(_DIR, "results.jsonl"), "a", encoding="utf-8") as out:
        out.write(json.dumps(line) + "\n")


def _result(report):
    if report.skipped:
        return ["skipped", "", ""]
    crash = getattr(report.longrepr, "reprcrash", None)
    message = crash.message if crash else str(report.longrepr)
    if report.when != "call":
        message = f'failed on {report.when} with "{message}"'
    return ["failure", message, str(report.longrepr)]


class Stream:
    def __init__(self):
        self.results = {}
        self.retried = set()

    def pytest_collectreport(self, report):
        if report.failed:
            result = ["error", "collection failure", str(report.longrepr)]
            _append(report.nodeid, report.location[0], result)

    def pytest_collection_finish(self, session):
        for item in session.items:
            _append(item.nodeid, "", ["pending", "", ""])

    # With xdist, only the workers collect.
    @pytest.hookimpl(optionalhook=True)
    def pytest_xdist_node_collection_finished(self, ids):
        for nodeid in ids:
            _append(nodeid, "", ["pending", "", ""])

    def pytest_runtest_logreport(self, report):
        # pytest-rerunfailures reports an attempt that it will repeat as neither passed nor
        # failed.
        if report.outcome == "rerun":
            self.retried.add(report.nodeid)
        elif report.when == "setup":
            self.retried.discard(report.nodeid)
        if report.failed or report.skipped:
            self.results.setdefault(report.nodeid, _result(report))

    # A test's last report comes before this, and a teardown that never ends keeps pytest
    # from getting here.
    def pytest_runtest_logfinish(self, nodeid, location):
        if nodeid not in self.retried:
            _append(nodeid, location[0], self.results.pop(nodeid, None))
