#!/usr/bin/env python3
"""install.sh against local releases: channel, pinning, checksums and PATH state."""

import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
INSTALLER = ROOT / "scripts/install.sh"
SYSTEM_PATH = ["/usr/local/bin", "/usr/bin", "/bin"]
ASSET = {"x86_64": "dw-linux-x86_64", "aarch64": "dw-linux-aarch64"}.get(platform.machine())

# Serves files from $MOCK_ROOT, and records every URL.
CURL = """#!/bin/sh
set -eu
output=""
url=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o) output="$2"; shift 2 ;;
        -H|--retry) shift 2 ;;
        -*) shift ;;
        *) url="$1"; shift ;;
    esac
done
printf '%s\\n' "$url" >> "$MOCK_LOG"
source="$MOCK_ROOT/${url#https://releases.invalid/releases/}"
[ -f "$source" ] || exit 22
if [ -n "$output" ]; then cp "$source" "$output"; else cat "$source"; fi
"""


def binary(version):
    return f"#!/bin/sh\n[ \"${{1:-}}\" = --version ] || exit 2\nprintf 'dw %s\\n' '{version}'\n"


def quote(value):
    return "'" + str(value).replace("'", "'\\''") + "'"


@unittest.skipUnless(platform.system() == "Linux" and ASSET, "the fixtures are Linux binaries")
class ShellInstallerTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="dw-installer-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.addCleanup(self.unlock)
        self.releases = self.root / "releases"

    def unlock(self):
        for path in [self.root, *self.root.rglob("*")]:
            if path.is_dir():
                path.chmod(0o700)

    def release(self, path, version, checksum=None):
        directory = self.releases / path
        directory.mkdir(parents=True, exist_ok=True)
        content = binary(version)
        (directory / ASSET).write_text(content)
        checksum = checksum or hashlib.sha256(content.encode()).hexdigest()
        (directory / "SHA256SUMS").write_text(f"{checksum}  {ASSET}\n")
        return content

    def install(self, directory, path, **environment):
        return subprocess.run(
            ["/bin/sh", str(INSTALLER)], cwd=ROOT, capture_output=True, text=True, timeout=30,
            env={"DURABLE_WORKFLOW_INSTALL_DIR": str(directory), "HOME": str(self.root / "home"),
                 "PATH": ":".join(map(str, path)), **environment},
        )

    def mocked(self, **environment):
        tools = self.root / "tools"
        tools.mkdir(exist_ok=True)
        (tools / "curl").write_text(CURL)
        (tools / "curl").chmod(0o755)
        directory = self.root / "install"
        directory.mkdir(exist_ok=True)
        log = self.root / "curl.log"
        log.write_text("")
        result = self.install(
            directory, [directory, tools, *SYSTEM_PATH], DURABLE_WORKFLOW_BIN_NAME="dw-fixture",
            DURABLE_WORKFLOW_RELEASE_BASE_URL="https://releases.invalid/releases",
            MOCK_ROOT=str(self.releases), MOCK_LOG=str(log), **environment)
        return result, log.read_text().split(), directory / "dw-fixture"

    def test_an_unpinned_install_takes_the_latest_stable_release(self):
        self.release("latest/download", "2.1.1")
        for environment in ({}, {"VERSION": "stable"}, {"VERSION": "supported"}):
            with self.subTest(environment=environment):
                result, urls, installed = self.mocked(**environment)
                self.assertEqual(0, result.returncode, result.stderr)
                self.assertIn("dw 2.1.1", result.stdout)
                self.assertTrue(os.access(installed, os.X_OK))
                self.assertEqual({f"https://releases.invalid/releases/latest/download/{name}"
                                  for name in (ASSET, "SHA256SUMS")}, set(urls))

    def test_a_pinned_version_never_reads_the_channel(self):
        self.release("latest/download", "2.1.1")
        self.release("download/2.0.0-rc.999", "2.0.0-rc.999")
        for version in ("2.0.0-rc.999", "v2.0.0-rc.999"):
            with self.subTest(version=version):
                result, urls, _ = self.mocked(VERSION=version)
                self.assertEqual(0, result.returncode, result.stderr)
                self.assertIn("dw 2.0.0-rc.999", result.stdout)
                self.assertEqual({f"https://releases.invalid/releases/download/2.0.0-rc.999/{name}"
                                  for name in (ASSET, "SHA256SUMS")}, set(urls))

    def test_a_wrong_or_missing_checksum_installs_nothing(self):
        self.release("latest/download", "2.1.1", checksum="0" * 64)
        result, _, installed = self.mocked()
        self.assertNotEqual(0, result.returncode)
        self.assertIn("checksum verification failed", result.stderr)
        self.assertFalse(installed.exists())
        (self.releases / "latest/download/SHA256SUMS").write_text(f"{'0' * 64}  another-asset\n")
        result, _, installed = self.mocked()
        self.assertNotEqual(0, result.returncode)
        self.assertFalse(installed.exists())

    def shadowed(self, install_name):
        """An older read-only system dw, and the directory to install 2.0.0-rc.35 into."""
        system = self.root / "system-bin"
        system.mkdir()
        old = binary("2.0.0-rc.34")
        (system / "dw").write_text(old)
        (system / "dw").chmod(0o555)
        system.chmod(0o555)
        directory = self.root / install_name
        directory.mkdir()
        new = self.release("download/2.0.0-rc.35", "2.0.0-rc.35")
        environment = {"DURABLE_WORKFLOW_INSTALL_OUTPUT": "json", "VERSION": "2.0.0-rc.35",
                       "DURABLE_WORKFLOW_RELEASE_BASE_URL": f"file://{self.releases}"}
        return system, directory, old, new, environment

    def test_a_shadowed_install_is_reported_with_a_working_remediation(self):
        system, directory, old, new, environment = self.shadowed("user bin's\\path")
        path = [system, directory, *SYSTEM_PATH]
        result = self.install(directory, path, SHELL="/bin/bash", **environment)
        self.assertEqual(1, result.returncode, result.stderr)
        report = json.loads(result.stdout)
        self.assertEqual({
            "schema": "durable-workflow.cli.install.v1", "status": "path-shadowed",
            "installed_path": f"{directory}/dw", "active_path": f"{system}/dw",
            "installed_version": "dw 2.0.0-rc.35", "active_version": "dw 2.0.0-rc.34",
        }, {key: report[key] for key in ("schema", "status", "installed_path", "active_path",
                                         "installed_version", "active_version")})
        self.assertEqual(0o555, system.stat().st_mode & 0o777)
        self.assertEqual(old, (system / "dw").read_text())
        self.assertEqual(new, (directory / "dw").read_text())
        export = f'export PATH={quote(directory)}:"$PATH"'
        remediation = report["remediation"]
        self.assertEqual(f"{self.root}/home/.bashrc", remediation["shell_profile"])
        self.assertEqual(f"{export}; hash -d 'dw' 2>/dev/null || :", remediation["current_shell"])
        self.assertEqual(export, remediation["persistent_line"])
        self.assertNotIn(":".join(map(str, path)), result.stdout + result.stderr)

        remediated = subprocess.run(
            ["/bin/bash", "-c", remediation["current_shell"] + "; command -v dw; dw --version"],
            env={"PATH": ":".join(map(str, path))}, capture_output=True, text=True, check=True)
        self.assertEqual([f"{directory}/dw", "dw 2.0.0-rc.35"], remediated.stdout.splitlines())

        ready = self.install(directory, [directory, *path], SHELL="/bin/bash", **environment)
        self.assertEqual(0, ready.returncode, ready.stderr)
        report = json.loads(ready.stdout)
        self.assertEqual("ready", report["status"])
        self.assertEqual(report["installed_path"], report["active_path"])
        self.assertEqual("dw 2.0.0-rc.35", report["active_version"])
        self.assertIsNone(report["remediation"])

    def test_an_install_outside_path_says_what_to_run(self):
        self.release("latest/download", "2.0.0")
        for name in ("bin", "it's here"):
            with self.subTest(name):
                directory = self.root / name
                self.mocked()  # writes the fake curl
                result = self.install(
                    directory, [self.root / "tools", *SYSTEM_PATH],
                    DURABLE_WORKFLOW_RELEASE_BASE_URL="https://releases.invalid/releases",
                    MOCK_ROOT=str(self.releases), MOCK_LOG=str(self.root / "curl.log"))
                self.assertEqual(1, result.returncode)
                self.assertIn(f"dw 2.0.0 is installed: {directory}/dw", result.stdout)
                self.assertIn("One more step", result.stderr)
                for worrying in ("not found", "unavailable", "not ready", "warning"):
                    self.assertNotIn(worrying, result.stdout + result.stderr)
                commands = [line.strip() for line in result.stderr.splitlines() if line.startswith("    ")]
                self.assertEqual(2, len(commands))
                for command in commands:
                    shell = subprocess.run(["/bin/sh", "-c", f"{command}\ndw --version"], capture_output=True,
                                           text=True, env={"PATH": ":".join(SYSTEM_PATH)})
                    self.assertEqual("dw 2.0.0\n", shell.stdout, command)

    def test_a_stale_shell_hash_is_reported_and_fixed_in_the_invoking_shell(self):
        script = """
dw --version > "$OUT/before"
/bin/sh "$INSTALLER" > "$OUT/report" && code=0 || code=$?
echo "$code" > "$OUT/code"
dw --version > "$OUT/cached"
eval "$("$PYTHON" -c 'import json, sys; print(json.load(open(sys.argv[1]))["remediation"]["current_shell"])' "$OUT/report")"
command -v dw > "$OUT/path"
dw --version > "$OUT/after"
"""
        for shell, login_shell, remediation in (
            ("/bin/bash", "/bin/bash", "hash -d 'dw' 2>/dev/null || :"),
            ("/bin/dash", "/bin/dash", "hash 'dw'"),
            ("/bin/dash", "/bin/bash", "hash 'dw'"),
        ):
            with self.subTest(shell=shell, login_shell=login_shell):
                self.unlock()
                shutil.rmtree(self.root)
                self.root.mkdir()
                system, directory, _, _, environment = self.shadowed("user-bin")
                python = shutil.which("python3")
                subprocess.run([shell, "-c", script], cwd=ROOT, check=True, timeout=30, env={
                    "PATH": ":".join(map(str, [directory, system, *SYSTEM_PATH])), "HOME": str(self.root / "home"),
                    "OUT": str(self.root), "INSTALLER": str(INSTALLER), "PYTHON": python, "SHELL": login_shell,
                    "DURABLE_WORKFLOW_INSTALL_DIR": str(directory), **environment})
                read = {name: (self.root / name).read_text().strip()
                        for name in ("before", "code", "cached", "path", "after")}
                self.assertEqual({"before": "dw 2.0.0-rc.34", "code": "1", "cached": "dw 2.0.0-rc.34",
                                  "path": f"{directory}/dw", "after": "dw 2.0.0-rc.35"}, read)
                report = json.loads((self.root / "report").read_text())
                self.assertEqual("shell-cache-refresh-required", report["status"])
                self.assertEqual(f"{system}/dw", report["active_path"])
                self.assertEqual({"current_shell": remediation, "shell_profile": None, "persistent_line": None},
                                 {key: report["remediation"][key] for key in
                                  ("current_shell", "shell_profile", "persistent_line")})


class PowerShellInstallerTest(unittest.TestCase):
    """test-windows-installer-path.ps1 runs install.ps1; these pin what it can't observe."""

    def test_channel_and_checks(self):
        script = (ROOT / "scripts/install.ps1").read_text()
        for expected in (
            "else { 'stable' }", "if ($version -eq 'supported')", "$version.StartsWith('v')",
            "/latest/download/$asset", "Checksum verification failed",
            "DURABLE_WORKFLOW_INSTALL_VERIFY_ATTESTATIONS", "foreach ($subject in @($tmp, $sums))",
        ):
            self.assertIn(expected, script)
        self.assertLess(script.index("Checksum verification failed"),
                        script.index("Move-Item -Force -Path $tmp -Destination $dest"))


class ReleaseTagSourceTest(unittest.TestCase):
    def test_a_moved_tag_is_refused(self):
        with tempfile.TemporaryDirectory(prefix="dw-tag-source-") as directory:
            fake = Path(directory) / "gh"
            fake.write_text("#!/bin/sh\nprintf 'commit %s\\n' \"$FAKE_TAG_SHA\"\n")
            fake.chmod(0o755)
            for actual, code in (("a" * 40, 0), ("b" * 40, 1)):
                result = subprocess.run(
                    [str(ROOT / "scripts/ci/verify-release-tag-source.sh")], cwd=ROOT, capture_output=True, text=True,
                    env=dict(os.environ, GH_CLI=str(fake), GITHUB_REPOSITORY="durable-workflow/cli",
                             RELEASE_TAG="1.2.3-alpha.4", RELEASE_COMMIT="a" * 40, FAKE_TAG_SHA=actual))
                self.assertEqual(code, result.returncode, result.stderr)
                if code:
                    self.assertIn("a" * 40, result.stderr)
                    self.assertIn("b" * 40, result.stderr)


if __name__ == "__main__":
    unittest.main()
