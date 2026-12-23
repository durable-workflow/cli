#!/usr/bin/env python3
"""Run dw against the current published Server and the release before it.

A Server can be one release older than the dw that talks to it. This test starts
each image with Docker, then runs the everyday commands and the batch commands.

  python3 scripts/ci/test_published_servers.py --dw target/debug/dw [--server VERSION ...] [unittest options]

The current version is the Server release in Cargo.toml. PREVIOUS is the one before.
"""
import argparse
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[2]
IMAGE = "ghcr.io/durable-workflow/server"
TOKEN = "dev-token"
PREVIOUS = "3.75.1"
OPTIONS = argparse.Namespace(dw=None, server=None)

def current():
    return re.search(r'^release = "(.+)"$', (ROOT / "Cargo.toml").read_text(), re.M)[1]

def docker(*args):
    return subprocess.run(["docker", *args], check=True, capture_output=True, text=True).stdout.strip()

class PublishedServer:
    """The tests. One subclass per Server version is made in main()."""

    version = None

    @classmethod
    def setUpClass(cls):
        cls.config = tempfile.mkdtemp(prefix="dw-published-server-")
        cls.addClassCleanup(shutil.rmtree, cls.config, ignore_errors=True)
        cls.container = docker("run", "-d", "-p", "127.0.0.1::8080", "-e", f"DW_AUTH_TOKEN={TOKEN}",
                               f"{IMAGE}:{cls.version}")
        cls.addClassCleanup(docker, "rm", "-fv", cls.container)
        cls.url = "http://" + docker("port", cls.container, "8080/tcp").splitlines()[0]
        kept = {name: value for name, value in os.environ.items()
                if not name.startswith(("DURABLE_WORKFLOW_", "DW_"))}
        cls.env = {**kept, "DW_CONFIG_HOME": cls.config, "DURABLE_WORKFLOW_SERVER_URL": cls.url,
                   "DURABLE_WORKFLOW_AUTH_TOKEN": TOKEN}
        deadline = time.monotonic() + 120
        while cls.run_dw("server:health").returncode != 0:
            if time.monotonic() > deadline:
                raise RuntimeError(f"Server {cls.version} did not get ready:\n"
                                   + subprocess.run(["docker", "logs", "--tail=40", cls.container],
                                                    capture_output=True, text=True).stderr)
            time.sleep(1)

    @classmethod
    def run_dw(cls, *args):
        return subprocess.run([OPTIONS.dw, *args], env=cls.env, stdin=subprocess.DEVNULL,
                              capture_output=True, text=True, timeout=180)

    def dw(self, *args, code=0):
        done = self.run_dw(*args)
        self.assertEqual(done.returncode, code, f"dw {' '.join(args)}\n{done.stdout}\n{done.stderr}")
        return done.stdout

    def json(self, *args, code=0):
        return json.loads(self.dw(*args, "--json", code=code))

    def start(self, count=1):
        """Start workflows of a type nobody else uses. No worker takes them."""
        kind = f"check.t{secrets.token_hex(6)}"
        for index in range(count):
            started = self.json("workflow:start", f"--type={kind}", "--task-queue=check",
                                f"--workflow-id={kind}-{index}", '--input=["a", 1]')
            self.assertEqual(started["workflow_id"], f"{kind}-{index}")
        return kind

    def batch(self, command, kind, *args, code=0):
        manifest = os.path.join(self.config, f"{kind}.jsonl")
        summary = self.json(*command, f"--query=WorkflowType = '{kind}'", f"--type={kind}",
                            f"--manifest={manifest}", "--yes", *args, code=code)
        return manifest, summary

    def test_server_commands(self):
        self.assertEqual(self.json("server:info")["version"], self.version)
        self.assertIn(self.version, self.dw("server:info"))
        self.assertIn("default", [each["name"] for each in self.json("namespace:list")["namespaces"]])
        self.assertEqual(self.json("namespace:describe", "default")["name"], "default")
        self.json("search-attribute:list")
        self.json("worker:list")

    def test_a_workflow_from_start_to_cancel(self):
        kind = self.start()
        name = f"{kind}-0"
        shown = self.json("workflow:describe", name)
        self.assertEqual((shown["workflow_id"], shown["workflow_type"]), (name, kind))
        self.assertIn(name, self.dw("workflow:describe", name))
        self.assertEqual([each["workflow_id"] for each in self.json("workflow:list", f"--type={kind}")["workflows"]],
                         [name])
        self.assertIn(name, self.dw("workflow:list", f"--type={kind}"))
        self.assertEqual(len(self.json("workflow:list-runs", name)["runs"]), 1)
        self.json("workflow:signal", name, "go", '--input=["x"]')
        # No worker runs here, so the Server closes the workflow when its time to clean up is over.
        asked = self.json("workflow:cancel", name, "--reason=check", "--cleanup-timeout=1")
        self.assertEqual((asked["outcome"], asked["duplicate"]), ("cancellation_requested", False))
        for _ in range(60):
            if (status := self.json("workflow:describe", name)["status"]) == "cancelled":
                break
            time.sleep(1)
        self.assertEqual(status, "cancelled")

    def test_terminate(self):
        name = f"{self.start()}-0"
        self.json("workflow:terminate", name, "--reason=check")
        self.assertEqual(self.json("workflow:describe", name)["status"], "terminated")

    def test_a_missing_workflow_is_an_error(self):
        self.assertNotEqual(self.run_dw("workflow:describe", "nobody-started-this").returncode, 0)

    def test_batch_cancel_show_and_resume(self):
        manifest, summary = self.batch(["batch:cancel"], self.start(5), "--reason=check")
        self.assertTrue(summary["complete"], summary)
        self.assertEqual(summary["counts"]["acknowledged"], 5)
        self.assertEqual(os.stat(manifest).st_mode & 0o777, 0o600)
        self.assertEqual(self.json("batch:show", manifest)["counts"], summary["counts"])
        resumed = self.json("batch:resume", manifest, "--yes")
        self.assertEqual((resumed["counts"], resumed["stopped"]), (summary["counts"], None))

    def test_batch_signal(self):
        _, summary = self.batch(["batch:signal", "go"], self.start(3), '--input=["x"]')
        self.assertEqual(summary["counts"]["acknowledged"], 3)

    def test_a_batch_stopped_by_its_deadline_can_be_resumed(self):
        manifest, summary = self.batch(["batch:cancel"], self.start(6), "--rate=1", "--deadline=2", code=1)
        counts = summary["counts"]
        self.assertEqual((summary["stopped"]["reason"], counts["unknown"]), ("deadline", 0), summary)
        self.assertTrue(counts["acknowledged"] >= 1 and counts["pending"] >= 1, counts)
        resumed = self.json("batch:resume", manifest, "--yes")
        self.assertEqual((resumed["complete"], resumed["counts"]["acknowledged"]), (True, 6))

def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--dw", required=True)
    parser.add_argument("--server", action="append", metavar="VERSION")
    parser.parse_known_args(namespace=OPTIONS)
    _, rest = parser.parse_known_args()
    OPTIONS.dw = os.path.abspath(OPTIONS.dw)
    for version in OPTIONS.server or [PREVIOUS, current()]:
        name = "Server_" + version.replace(".", "_")
        globals()[name] = type(name, (PublishedServer, unittest.TestCase), {"version": version, "__module__": __name__})
    unittest.main(argv=[sys.argv[0], *rest])

if __name__ == "__main__":
    main()
