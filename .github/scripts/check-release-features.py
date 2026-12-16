#!/usr/bin/env python3
"""Check first-party features reported by Cargo for a release build of kkt."""

from collections import defaultdict
import json
from pathlib import Path
import sys

FORBIDDEN = {"multi_org", "testing"}
REQUIRED = {"kkt-mcp", "kkt-rules", "kkt-server", "kkt-web"}


def check(lines):
    built = set()
    forbidden = defaultdict(set)
    binary = False
    finished = False
    for line in lines:
        if not line.startswith("{"):
            continue
        message = json.loads(line)
        if message["reason"] == "build-finished":
            if not message["success"]:
                raise ValueError("Cargo reported a failed build")
            finished = True
        if message["reason"] != "compiler-artifact":
            continue
        if not message["package_id"].startswith("path+"):
            continue
        target = message["target"]
        built.add(target["name"].replace("_", "-"))
        binary |= target["name"] == "kkt" and "bin" in target["kind"] and bool(
            message["executable"]
        )
        active = FORBIDDEN.intersection(message["features"])
        if active:
            forbidden[message["package_id"]].update(active)

    if not finished or not binary or REQUIRED - built:
        raise ValueError("Cargo output does not include a complete kkt build")
    return forbidden


def main(path):
    try:
        with path.open(encoding="utf-8") as lines:
            forbidden = check(lines)
    except (OSError, ValueError, KeyError) as error:
        print(f"Cannot check release features: {error}", file=sys.stderr)
        return 1
    if forbidden:
        print("Forbidden features in the kkt release build:", file=sys.stderr)
        for package, features in sorted(forbidden.items()):
            print(f"  {package}: {', '.join(sorted(features))}", file=sys.stderr)
        return 1
    print("Cargo built kkt without multi_org or testing features")
    return 0


if __name__ == "__main__":
    sys.exit(main(Path(sys.argv[1])))
