"""Exercise the CI base image fetch with stand-ins for Docker and sleep."""

import io
import os
import shlex
import subprocess
import tarfile
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name("prepare-docker-bases.sh")
ROOT = SCRIPT.parents[2]
SCRATCH = ROOT / "target" / "tmp"
PLATFORM = "linux/amd64"
BASES = ["debian:bookworm-slim", "python:3.12-alpine", "rust:1-bookworm"]

FAKE_DOCKER = """#!/bin/bash
set -eu
printf '%s\\n' "$*" >> "$CALLS"
case "$1 $2" in
  'pull --platform')
    count=$(grep -Fxc "pull --platform $3 $4" "$CALLS")
    if (( count <= REFUSALS )); then
      echo '429 Too Many Requests' >&2
      exit 1
    fi
    ;;
  'image save')
    cat "$LAYOUT"
    ;;
  *)
    exit 99
    ;;
esac
"""

FAKE_SLEEP = """#!/bin/bash
printf 'sleep %s\\n' "$1" >> "$CALLS"
"""


def fetch(refusals):
    SCRATCH.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="docker-bases-", dir=SCRATCH) as directory:
        work = Path(directory)
        for name, source in [("docker", FAKE_DOCKER), ("sleep", FAKE_SLEEP)]:
            executable = work / name
            executable.write_text(source)
            executable.chmod(0o700)

        archive = work / "layout.tar"
        index = b'{"manifests":[{"digest":"sha256:example"}]}'
        with tarfile.open(archive, "w") as tar:
            entry = tarfile.TarInfo("index.json")
            entry.size = len(index)
            tar.addfile(entry, io.BytesIO(index))

        calls = work / "calls"
        env = {
            **os.environ,
            "PATH": os.pathsep.join([str(work), os.environ["PATH"]]),
            "CALLS": str(calls),
            "LAYOUT": str(archive),
            "REFUSALS": str(refusals),
        }
        result = subprocess.run(
            ["bash", str(SCRIPT), PLATFORM, str(work / "bases")],
            cwd=ROOT, env=env, capture_output=True, text=True, timeout=10,
        )
        return result, [shlex.split(line) for line in calls.read_text().splitlines()]


def pull(image):
    return ["pull", "--platform", PLATFORM, image]


def save(image):
    return ["image", "save", "--platform", PLATFORM, image]


class PrepareDockerBases(unittest.TestCase):
    def test_recovers_after_two_refusals(self):
        result, calls = fetch(refusals=2)
        self.assertEqual(result.returncode, 0, result.stderr)
        first = pull(BASES[0])
        self.assertEqual(calls[:6], [
            first, ["sleep", "15"], first, ["sleep", "30"], first, save(BASES[0]),
        ])
        self.assertEqual(result.stderr.count("429 Too Many Requests"), 2 * len(BASES))

    def test_fails_after_four_refusals(self):
        result, calls = fetch(refusals=4)
        self.assertEqual(result.returncode, 1)
        first = pull(BASES[0])
        self.assertEqual(calls, [
            first, ["sleep", "15"], first, ["sleep", "30"], first, ["sleep", "60"], first,
        ])
        self.assertEqual(result.stdout, "")
        self.assertIn(
            f"Docker Hub did not provide {BASES[0]} ({PLATFORM}) after four attempts.",
            result.stderr,
        )
        self.assertIn("The registry or network failed before the code was built.", result.stderr)
        self.assertIn("Rerun this job later.", result.stderr)

    def test_fetches_and_exports_the_bases_from_the_dockerfile(self):
        result, calls = fetch(refusals=0)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls, [call for image in BASES for call in (pull(image), save(image))])
        contexts = result.stdout.splitlines()
        self.assertEqual([line.split("=", 1)[0] for line in contexts], BASES)
        for context in contexts:
            layout = context.split("=", 1)[1]
            self.assertTrue(layout.startswith("oci-layout:///"), layout)
            self.assertTrue(layout.endswith("@sha256:example"), layout)


if __name__ == "__main__":
    unittest.main()
