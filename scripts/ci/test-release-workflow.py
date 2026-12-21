#!/usr/bin/env python3
"""The 2.3.x release workflow publishes only 2.3.x tags of this branch, never as latest."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[2]
RESOLVER = ROOT / "scripts/ci/release-version.js"
GIT = ["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"]


class ReleaseWorkflowTest(unittest.TestCase):
    def setUp(self) -> None:
        self.workflow = yaml.safe_load((ROOT / ".github/workflows/release.yml").read_text())
        self.jobs = self.workflow["jobs"]
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.repository = self.root / "repository"
        (self.repository / "scripts/ci").mkdir(parents=True)
        (self.repository / "scripts/ci/release-version.js").write_bytes(RESOLVER.read_bytes())
        self.git("init", "-q", "-b", "work")
        self.git("add", ".")
        self.git("commit", "-q", "-m", "maintenance")
        self.maintained = self.git("rev-parse", "HEAD")
        self.git("update-ref", "refs/remotes/origin/2.3.x", self.maintained)
        self.git("commit", "-q", "--allow-empty", "-m", "elsewhere")
        self.elsewhere = self.git("rev-parse", "HEAD")

    def git(self, *arguments: str) -> str:
        return subprocess.run([*GIT, *arguments], cwd=self.repository, check=True,
                              capture_output=True, text=True).stdout.strip()

    def step(self, job: str, name: str) -> dict:
        return next(step for step in self.jobs[job]["steps"] if name in (step.get("id"), step.get("name")))

    def resolve(self, ref: str, commit: str | None = None) -> tuple[subprocess.CompletedProcess, dict]:
        output = self.root / "output"
        output.write_text("")
        result = subprocess.run(
            ["bash", "-c", self.step("resolve-release", "resolve")["run"]],
            cwd=self.repository, capture_output=True, text=True,
            env={"PATH": os.environ["PATH"], "GITHUB_OUTPUT": str(output), "RUN_NUMBER": "7",
                 "SOURCE_REF": ref, "SOURCE_COMMIT": commit or self.maintained},
        )
        return result, dict(line.split("=", 1) for line in output.read_text().splitlines())

    def test_a_tag_on_the_branch_releases(self) -> None:
        for tag, prerelease in (("2.3.10", "false"), ("2.3.10-rc.1", "true")):
            with self.subTest(tag=tag):
                result, values = self.resolve(f"refs/tags/{tag}")
                self.assertEqual(0, result.returncode, result.stdout + result.stderr)
                self.assertEqual({"tag": tag, "commit": self.maintained, "dry_run": "false",
                                  "prerelease": prerelease}, values)

    def test_a_branch_push_is_a_dry_run(self) -> None:
        for ref in ("refs/heads/2.3.x", "refs/heads/dry-run/2.3.x/openssl"):
            with self.subTest(ref=ref):
                result, values = self.resolve(ref, self.elsewhere)
                self.assertEqual(0, result.returncode, result.stdout + result.stderr)
                self.assertEqual("true", values["dry_run"])
                self.assertEqual("2.3.0-dry-run.7", values["tag"])

    def test_other_sources_are_refused(self) -> None:
        for ref, commit in (
            ("refs/tags/2.5.0", None), ("refs/tags/2.4.0", None), ("refs/tags/3.0.0", None),
            ("refs/tags/2.30.0", None), ("refs/tags/2.3", None), ("refs/tags/2.3.10", self.elsewhere),
            ("refs/heads/main", None), ("refs/heads/topic", None), ("refs/tags/2.3.10", "short"),
        ):
            with self.subTest(ref=ref, commit=commit):
                result, values = self.resolve(ref, commit)
                self.assertNotEqual(0, result.returncode)
                self.assertEqual({}, values)

    def test_only_the_tag_job_can_write(self) -> None:
        self.assertEqual({"contents": "read"}, self.workflow["permissions"])
        privileged = {name for name, job in self.jobs.items()
                      if "environment" in job or "write" in job.get("permissions", {}).values()}
        self.assertEqual({"release"}, privileged)
        condition = " ".join(self.jobs["release"]["if"].split())
        self.assertEqual("github.ref_type == 'tag' && needs.resolve-release.outputs.dry_run == 'false'", condition)
        self.assertEqual(["resolve-release", "release"], self.jobs["verify-release"]["needs"])
        self.assertNotIn("if", self.jobs["verify-release"])

    def test_only_2_3_x_refs_and_tags_start_it(self) -> None:
        # PyYAML reads the "on" key as the boolean True.
        self.assertEqual({"push": {"branches": ["2.3.x", "dry-run/2.3.x/**"],
                                   "tags": ["[0-9]+.[0-9]+.[0-9]+*"]}}, self.workflow[True])

    def test_publication_never_takes_the_latest_marker(self) -> None:
        run = self.step("release", "Create GitHub Release")["run"]
        for prerelease in ("false", "true"):
            with self.subTest(prerelease=prerelease):
                calls = self.root / "calls"
                fake = self.root / "gh"
                fake.write_text('#!/bin/sh\nprintf "%s\\n" "$@" > "$FAKE_CALLS"\n')
                fake.chmod(0o755)
                subprocess.run(["bash", "-c", run], cwd=self.root, check=True, env={
                    "PATH": f"{self.root}:{os.environ['PATH']}", "FAKE_CALLS": str(calls),
                    "GITHUB_REPOSITORY": "durable-workflow/cli", "RELEASE_TAG": "2.3.10", "PRERELEASE": prerelease})
                arguments = calls.read_text().splitlines()
                self.assertEqual(["release", "create", "2.3.10"], arguments[:3])
                self.assertIn("--latest=false", arguments)
                self.assertIn("--verify-tag", arguments)
                self.assertEqual(prerelease == "true", "--prerelease" in arguments)

    def test_only_the_api_rate_limit_is_excused_in_the_smoke_test(self) -> None:
        run = self.step("build-binary", "Smoke test binary")["run"].replace("${{ matrix.name }}", "x")
        url = "api.github.com/repos/durable-workflow/cli/releases/latest"
        (self.root / "build").mkdir()
        binary = self.root / "build/dw-x"
        for reply, failed, code in (
            ('{"status":"available"}', 0, 0),
            ('{"status":"error","reason":"HTTP/1.1 403 rate limit exceeded returned for %s"}' % url, 1, 0),
            ('{"status":"error","reason":"HTTP/1.1 500 returned for %s"}' % url, 1, 1),
            ('{"status":"error","reason":"SSL certificate problem"}', 1, 1),
            ("", 139, 1),
        ):
            with self.subTest(reply=reply):
                binary.write_text("#!/bin/sh\n[ \"$1\" = upgrade ] || exit 0\n"
                                  f"cat <<'REPLY'\n{reply}\nREPLY\nexit {failed}\n")
                result = subprocess.run(["bash", "-eo", "pipefail", "-c", run], cwd=self.root,
                                        capture_output=True, text=True)
                self.assertEqual(code, result.returncode, result.stdout)
                self.assertIn(reply, result.stdout)

    def test_the_dry_run_assembles_what_a_release_publishes(self) -> None:
        names = [step.get("name") for step in self.jobs["bundle-release"]["steps"]]
        for name in ("Add installer scripts", "Validate release artifacts", "Generate Homebrew formula",
                     "Generate checksums", "Verify the assembled release"):
            self.assertIn(name, names)
        self.assertNotIn("if", self.jobs["bundle-release"])
        published = "\n".join(str(step.get("run")) for step in self.jobs["release"]["steps"])
        self.assertIn("tar -xf isolated-cli-release/cli-release-handoff.tar -C dist", published)
        self.assertNotIn("SHA256SUMS\n", published.replace("SHA256SUMS for artifact", ""))


if __name__ == "__main__":
    unittest.main()
