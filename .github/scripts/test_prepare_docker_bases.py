"""Exercise the CI base image fetch with stand-ins for Docker and sleep."""

import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().with_name("prepare-docker-bases.sh")
ROOT = SCRIPT.parents[2]
SCRATCH = ROOT / "target" / "tmp"
PLATFORM = "linux/amd64"
BASES = ["debian:bookworm-slim", "python:3.12-alpine", "rust:1-bookworm"]
DEBIAN_PIN = (
    "public.ecr.aws/docker/library/debian"
    "@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e"
)

FAKE_DOCKER = """#!/bin/bash
set -eu
printf '%s\\n' "$*" >> "$CALLS"
[[ "$#" == 4 && "$1 $2" == "pull --platform" ]] || exit 99
if [[ "$4" == public.ecr.aws/* ]]; then
  if (( MIRROR_FAILS )); then
    echo 'Public ECR pull refused' >&2
    exit 1
  fi
elif [[ "$4" == "$REFUSED_IMAGE" ]]; then
  count=$(grep -Fxc "pull --platform $3 $4" "$CALLS")
  if (( count <= REFUSALS )); then
    echo '429 Too Many Requests' >&2
    exit 1
  fi
fi
"""

FAKE_SLEEP = """#!/bin/bash
printf 'sleep %s\\n' "$1" >> "$CALLS"
"""


def fetch(refusals=0, *, refused_image=BASES[0], mirror_fails=False):
    SCRATCH.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="docker-bases-", dir=SCRATCH) as directory:
        work = Path(directory)
        for name, source in [("docker", FAKE_DOCKER), ("sleep", FAKE_SLEEP)]:
            executable = work / name
            executable.write_text(source)
            executable.chmod(0o700)

        calls = work / "calls"
        env = {
            **os.environ,
            "PATH": os.pathsep.join([str(work), os.environ["PATH"]]),
            "CALLS": str(calls),
            "REFUSED_IMAGE": refused_image,
            "REFUSALS": str(refusals),
            "MIRROR_FAILS": str(int(mirror_fails)),
        }
        result = subprocess.run(
            ["bash", str(SCRIPT), PLATFORM],
            cwd=ROOT, env=env, capture_output=True, text=True, timeout=10,
        )
        return result, calls.read_text().splitlines()


def pull(image):
    return f"pull --platform {PLATFORM} {image}"


class PrepareDockerBases(unittest.TestCase):
    def assert_mirror_contexts(self, result, calls):
        self.assertEqual(result.returncode, 0, result.stderr)
        contexts = [line.split("=docker-image://") for line in result.stdout.splitlines()]
        self.assertEqual([name for name, _ in contexts], BASES)
        for name, pinned in contexts:
            mirror = f"public.ecr.aws/docker/library/{name.split(':')[0]}"
            self.assertRegex(pinned, rf"^{re.escape(mirror)}@sha256:[0-9a-f]{{64}}$")
            self.assertIn(f"Using {pinned} for {name}.", result.stderr)
        self.assertEqual(contexts[0][1], DEBIAN_PIN)
        self.assertEqual(calls, [pull(pinned) for _, pinned in contexts])

    def test_fetches_real_dockerfile_bases_from_hub_without_overrides(self):
        result, calls = fetch()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls, [pull(image) for image in BASES])
        self.assertEqual(result.stdout, "")
        self.assertIn("Using Docker Hub for all base images.", result.stderr)

    def test_retries_the_first_base_once(self):
        result, calls = fetch(refusals=1)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls, [pull(BASES[0]), "sleep 5", *map(pull, BASES)])
        self.assertEqual(result.stdout, "")

    def test_first_base_failing_twice_switches_every_base_to_the_mirror(self):
        result, calls = fetch(refusals=2)
        self.assertEqual(calls[:3], [pull(BASES[0]), "sleep 5", pull(BASES[0])])
        self.assert_mirror_contexts(result, calls[3:])

    def test_a_later_refusal_switches_every_base_to_the_mirror_without_waiting(self):
        result, calls = fetch(refusals=1, refused_image=BASES[1])
        self.assertEqual(calls[:2], [pull(BASES[0]), pull(BASES[1])])
        self.assert_mirror_contexts(result, calls[2:])

    def test_fails_when_both_sources_refuse(self):
        result, calls = fetch(refusals=2, mirror_fails=True)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(calls, [pull(BASES[0]), "sleep 5", pull(BASES[0]), pull(DEBIAN_PIN)])
        self.assertEqual(result.stdout, "")
        self.assertIn(f"Could not fetch {DEBIAN_PIN} ({PLATFORM}).", result.stderr)
        self.assertIn("The base image fetch failed before the code was built.", result.stderr)
        self.assertIn("Rerun this job later.", result.stderr)


if __name__ == "__main__":
    unittest.main()
