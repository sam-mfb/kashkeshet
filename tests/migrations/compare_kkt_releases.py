#!/usr/bin/env python3
"""Compare a kkt release candidate with the released 1.1.0 binary on Linux.

Run from this checkout with a verified copy of the 1.1.0 release binary:

    python3 tests/migrations/compare_kkt_releases.py /path/to/kkt-1.1.0 /path/to/kkt-rc1

Both binaries run on loopback against separate copies of the repository's
offline test fixture. The script uses only the Python standard library.
It compares results, errors, ordering, and counts. It normalizes only the
running version reported by whoami and timestamps generated during the run.
It never uses an installed server, its credentials, or its database.
"""

import argparse
import collections
import contextlib
import datetime
import hashlib
import itertools
import json
import os
from pathlib import Path
import random
import re
import selectors
import shutil
import signal
import sqlite3
import subprocess
import tempfile
import threading
import time
import urllib.request

FIXTURES = Path(__file__).resolve().parent
FIXTURE = FIXTURES / "v1_1_0.sqlite"
FIXTURE_DEFINITION = (FIXTURES / "v1_1_0.rs").read_text()
TOKENS = dict(re.findall(r'\("([a-z-]+)", "(act_[a-z0-9]+)"\)', FIXTURE_DEFINITION))
CHANNELS = re.findall(r'const CH_[A-Z]+: &str = "(ch_[a-z0-9]+)";', FIXTURE_DEFINITION)
GENERAL = CHANNELS[0]

# Generated for these loopback processes. Agent tokens above belong to the checked-in fixture.
ACCESS = "access-0123456789abcdef0123456789abcdef"
ADMIN = "admin-0123456789abcdef0123456789abcdef"
START = datetime.datetime.now(datetime.timezone.utc)
TIMESTAMP = re.compile(
    r"\b(\d{4}-\d{2}-\d{2})[T ](\d{2}:\d{2})(?::\d{2}(?:\.\d+)?)?Z?\b"
)
SHORT_TIME = re.compile(
    r"(last call |last seen |last sent |last message )(\d{2}:\d{2})(?![0-9:])"
)


def normalize_time(text):
    now = datetime.datetime.now(datetime.timezone.utc)
    first = START - datetime.timedelta(minutes=1)
    last = now + datetime.timedelta(minutes=1)

    def full(match):
        moment = datetime.datetime.fromisoformat(f"{match[1]}T{match[2]}:00+00:00")
        return "<run time>" if first <= moment <= last else match[0]

    def short(match):
        minute = datetime.time.fromisoformat(match[2])
        within = any(
            first
            <= datetime.datetime.combine(day, minute, datetime.timezone.utc)
            <= last
            for day in (first.date(), last.date())
        )
        return f"{match[1]}<run time>" if within else match[0]

    return SHORT_TIME.sub(short, TIMESTAMP.sub(full, text))


def normalize(output, version=None):
    if isinstance(output, str):
        if version is not None:
            output = re.sub(
                rf"(?m)^server_version: {re.escape(version)}$",
                "server_version: <version>",
                output,
            )
        return normalize_time(output)
    if isinstance(output, (list, tuple)):
        return type(output)(normalize(value, version) for value in output)
    if isinstance(output, dict):
        return {
            key: (
                "<version>"
                if key == "server_version" and value == version
                else normalize(value, version)
            )
            for key, value in output.items()
        }
    return output


def version(binary):
    output = subprocess.check_output(
        [binary, "--version"], text=True, timeout=10
    ).strip()
    if not output.startswith("kashkeshet "):
        raise ValueError(f"Unexpected version output from {binary}: {output}")
    return output.removeprefix("kashkeshet ")


class Server:
    def __init__(self, base_url, reported_version):
        self.base_url = base_url
        self.version = reported_version


@contextlib.contextmanager
def server(binary, root, setup=None):
    root.mkdir()
    db = root / "review.sqlite"
    shutil.copyfile(FIXTURE, db)
    if setup:
        with contextlib.closing(sqlite3.connect(db)) as connection:
            with connection:
                setup(connection)
    for name, value in [
        ("access-key", ACCESS),
        ("admin-key", ADMIN),
        (
            "admin-key.name",
            "reviewer\nkey-sha256: "
            + hashlib.sha256(f"kkt-admin-name:{ADMIN}".encode()).hexdigest(),
        ),
    ]:
        path = root / name
        path.write_text(value + "\n")
        path.chmod(0o600)
    args = [
        binary,
        "serve",
        "--db",
        db.name,
        "--bind",
        "127.0.0.1:0",
        "--access-key-file",
        root / "access-key",
        "--sends-per-minute",
        "2000",
    ]
    environment = {"PATH": os.defpath, "HOME": str(root / "home"), "LC_ALL": "C.UTF-8"}
    with subprocess.Popen(
        args,
        cwd=root,
        env=environment,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    ) as child:
        log = bytearray()
        deadline = time.monotonic() + 30
        drain = None
        try:
            with selectors.DefaultSelector() as poll:
                poll.register(child.stdout, selectors.EVENT_READ)
                while time.monotonic() < deadline:
                    if not poll.select(max(0, deadline - time.monotonic())):
                        break
                    data = os.read(child.stdout.fileno(), 65536)
                    if not data:
                        break
                    log.extend(data)
                    match = re.search(rb"bound to (127\.0\.0\.1:\d+)", log)
                    if match:
                        break
            address = re.search(rb"bound to (127\.0\.0\.1:\d+)", log)
            if not address:
                raise RuntimeError(
                    f"{binary} did not bind on loopback:\n{log.decode(errors='replace')}"
                )

            def drain_log():
                while child.stdout.read(65536):
                    pass

            drain = threading.Thread(target=drain_log, daemon=True)
            drain.start()
            yield Server("http://" + address[1].decode(), version(binary))
        finally:
            if child.poll() is None:
                child.send_signal(signal.SIGTERM)
                try:
                    child.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait(timeout=5)
            if drain is not None:
                drain.join(timeout=5)


def request(server, tool, arguments, admin=False):
    payload = json.dumps(
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": tool, "arguments": arguments},
        }
    ).encode()
    headers = {
        "Content-Type": "application/json",
        "Accept": "application/json, text/event-stream",
        "mcp-protocol-version": "2025-06-18",
        "Authorization": "Bearer " + (ADMIN if admin else ACCESS),
    }
    url = server.base_url + ("/mcp-admin" if admin else "/mcp")
    req = urllib.request.Request(url, data=payload, headers=headers)
    with urllib.request.urlopen(req, timeout=15) as response:
        wire = response.read().decode()
    messages = (
        [json.loads(line[5:]) for line in wire.splitlines() if line.startswith("data:")]
        if any(line.startswith("data:") for line in wire.splitlines())
        else [json.loads(wire)]
    )
    msg = messages[-1]
    if "error" in msg:
        return True, msg["error"]
    result = msg["result"]
    text = "\n".join(
        block["text"] for block in result["content"] if block["type"] == "text"
    )
    try:
        value = json.loads(text)
    except json.JSONDecodeError:
        value = text
    return result.get("isError", False), value


def compare(root, old, candidate):
    rng = random.Random(729536)
    mismatches = collections.Counter()
    with server(old, root / "old") as left, server(candidate, root / "new") as right:
        sequence = [
            "send",
            "read",
            "get_message",
            "activity",
            "search_messages",
            "list_agents",
            "list_channels",
            "list_members",
            "get_note",
            "set_note",
            "set_purpose",
            "take_lane",
            "remember",
            "recall",
            "list_memories",
            "forget",
            "join_channel",
            "leave_channel",
            "remove_from_channel",
            "transfer_owner",
            "set_description",
            "list_lanes",
            "whoami",
            "wait_for_messages",
            "admin:get_channel",
            "admin:get_agent",
            "admin:list_channels",
            "admin:new_messages",
            "admin:list_lanes",
            "admin:set_open",
            "admin:set_owner",
            "admin:activity",
        ]
        stats = collections.Counter()
        for i in range(650):
            which = (
                sequence[i % len(sequence)]
                if i < 2 * len(sequence)
                else rng.choice(sequence)
            )
            channel = rng.choice(CHANNELS + [GENERAL] * 4 + ["ch_missing"])
            handle = rng.choice(list(TOKENS) + ["nobody-here", "operator"])
            viewer = rng.choice(list(TOKENS))
            admin = which.startswith("admin:")
            tool = which.removeprefix("admin:")
            args = {"format": rng.choice(["json", "json", "text"])}
            if not admin:
                args["token"] = TOKENS[viewer]
            if tool in [
                "send",
                "read",
                "list_members",
                "get_channel",
                "get_note",
                "set_note",
                "set_purpose",
                "join_channel",
                "leave_channel",
                "remove_from_channel",
                "transfer_owner",
                "set_open",
                "set_owner",
            ]:
                args["channel_id"] = channel
            if tool in [
                "send",
                "remember",
                "set_description",
                "set_purpose",
                "set_note",
            ]:
                key = (
                    "body"
                    if tool == "send"
                    else ("purpose" if tool == "set_purpose" else "text")
                )
                args[key] = (
                    f"trial {i} {rng.choice(['velvet compass', 'A moon', 'same word word','', 'CAFÉ 日'])}"
                )
            if tool == "get_message":
                args["message_id"] = rng.randrange(0, 142)
            if tool in ["activity", "wait_for_messages", "new_messages"]:
                args["after_id"] = rng.choice([0, 100, 122, 100000])
            if tool in ["wait_for_messages", "new_messages"]:
                args["channel_ids"] = [
                    rng.choice(CHANNELS) for _ in range(rng.randrange(1, 5))
                ]
                args["limit"] = rng.choice([1, 3, 13])
            if tool == "wait_for_messages":
                args["timeout_s"] = 0
            if tool == "search_messages":
                args["query"] = rng.choice(
                    [
                        "velvet",
                        "moon",
                        "same word",
                        "quiet",
                        "quiet OR word",
                        "operator",
                        "",
                    ]
                )
                if rng.randrange(2):
                    args["channel_id"] = channel
            if tool in ["search_messages", "read"] and rng.randrange(2):
                args["from_agent"] = handle
            if tool in ["search_messages", "read"] and rng.randrange(2):
                args[rng.choice(["after_id", "before_id"])] = rng.choice(
                    [0, 8, 20, 100, 120, 130, 500]
                )
            if tool in [
                "read",
                "search_messages",
                "list_agents",
                "list_channels",
                "list_members",
            ]:
                args["limit"] = rng.choice([1, 4, 17, 50])
            if tool in ["list_agents", "list_channels"] and rng.randrange(2):
                args["query"] = rng.choice(["", "x", "his", "A", "read", "e"])
            if tool == "list_agents" and rng.randrange(2):
                args["lane"] = rng.choice(["reviewer", "missing", "trace", "archivist"])
            if tool == "list_channels" and not admin and rng.randrange(2):
                args["with_agent"] = handle
            if tool in ["remember", "recall", "forget"]:
                args["name"] = rng.choice(["new", "project", "self", "next", "REM"])
            if tool in ["remove_from_channel", "transfer_owner"]:
                args["agent"] = handle
            if tool == "take_lane" and rng.randrange(2):
                args["lane"] = rng.choice(["reviewer", "retired", "missing", "trace"])
            if tool in ["get_agent", "set_owner"]:
                args["handle"] = handle
            if tool == "set_open":
                args["open"] = bool(rng.randrange(2))
            a, b = [
                normalize(
                    request(s, tool, args, admin),
                    s.version if tool == "whoami" else None,
                )
                for s in (left, right)
            ]
            stats[(which, a[0])] += 1
            if a != b:
                mismatches[which] += 1
                if mismatches[which] <= 3:
                    clean = {k: v for k, v in args.items() if k != "token"}
                    print(
                        "DIFF",
                        i,
                        which,
                        viewer,
                        clean,
                        "\nOLD",
                        a,
                        "\nNEW",
                        b,
                        flush=True,
                    )
        print(
            f"Seeded operations: {sum(stats.values())} comparisons, {sum(mismatches.values())} differences",
            flush=True,
        )
    return sum(mismatches.values())


def fixture_values(con):
    return {
        table: con.execute(sql).fetchall()
        for table, sql in [
            ("lanes", "SELECT name, retired_at FROM lanes ORDER BY name"),
            (
                "agents",
                "SELECT name, lane, revoked_at, hidden FROM agents ORDER BY name",
            ),
            (
                "channels",
                "SELECT id, name, is_open, hidden, owner FROM channels ORDER BY id",
            ),
            (
                "memberships",
                "SELECT seq, channel_id, agent FROM memberships ORDER BY seq",
            ),
        ]
    }


def long_tail(root, old, candidate):
    with contextlib.closing(sqlite3.connect(FIXTURE)) as connection:
        cold = fixture_values(connection)
    known = [(name, state) for name, state in cold["lanes"]]
    cursor_count = 0
    calls = collections.Counter()
    failures = []
    with server(old, root / "old") as left, server(candidate, root / "new") as right:

        def test(tool, args=None, viewer=None, admin=False, fmt="json"):
            args = dict(args or {}, format=fmt)
            if viewer:
                args["token"] = TOKENS[viewer]
            a, b = [
                normalize(
                    request(s, tool, args, admin),
                    s.version if tool == "whoami" else None,
                )
                for s in [left, right]
            ]
            calls[(tool, admin, a[0])] += 1
            if a != b:
                msg = (
                    tool,
                    {k: v for k, v in args.items() if k != "token"},
                    viewer,
                    admin,
                    a,
                    b,
                )
                failures.append(msg)
                if len(failures) <= 12:
                    print("DIFF", *msg, sep="\n", flush=True)
            return a

        for agent in [*TOKENS, "anonymous-fox"]:
            test("get_agent", dict(handle=agent), admin=True)
            test("get_agent", dict(handle=agent, offset=3), admin=True, fmt="text")
            test("list_memories", dict(handle=agent), admin=True)
            for entry in ["handoff", "preferences", "missing"]:
                test("recall", dict(handle=agent, name=entry), admin=True)
        for viewer in TOKENS:
            test("whoami", viewer=viewer)
            test("list_lanes", viewer=viewer)
            for lane, _ in known + [("does-not-exist", None)]:
                result = test("take_lane", dict(lane=lane), viewer=viewer)
                test("whoami", viewer=viewer)
                test("list_agents", dict(lane=lane, limit=1), viewer=viewer)
                if not result[0]:
                    test("take_lane", viewer=viewer)
        for lane, _ in known:
            test("get_lane", dict(lane=lane), admin=True)
        test(
            "set_lane",
            dict(lane="reviewer-test", description="Check the lane", text="first line"),
            admin=True,
        )
        test(
            "set_lane",
            dict(
                lane="reviewer-test", description="Check the lane", text="second line"
            ),
            admin=True,
        )
        test("get_lane", dict(lane="reviewer-test"), admin=True)
        test("retire_lane", dict(lane="reviewer-test"), admin=True)
        test("take_lane", dict(lane="reviewer-test"), viewer="amber-falcon")
        test(
            "set_lane",
            dict(
                lane="reviewer-test", description="Retired", text="unreachable version"
            ),
            admin=True,
        )
        test("list_stale_agents", dict(idle_hours=1), admin=True)
        for name in [*CHANNELS, "ch_missing"]:
            for admin, viewer in [
                (True, None),
                (False, "amber-falcon"),
                (False, "brave-otter"),
                (False, "quiet-lynx"),
            ]:
                for tool in ["get_note", "list_members", "read"]:
                    opts = {"channel_id": name}
                    if tool == "read":
                        opts.update(before_id=103, limit=2, max_body_chars=63)
                    test(tool, opts, viewer, admin)
                if admin:
                    test("get_channel", dict(channel_id=name), admin=True)
        closed = CHANNELS[1]
        agent = "quiet-lynx"
        for tool, admin, args, expected_error in [
            ("read", False, {}, True),
            ("add_member", True, {"handle": agent}, False),
            ("read", False, {}, False),
            ("leave_channel", False, {}, False),
            ("join_channel", False, {}, True),
            ("add_member", True, {"handle": agent}, False),
            ("read", False, {}, False),
            ("remove_member", True, {"handle": agent}, False),
            ("read", False, {}, True),
        ]:
            result = test(
                tool, dict(args, channel_id=closed), None if admin else agent, admin
            )
            assert result[0] == expected_error, (tool, result)
        for agent, channel in [
            ("amber-falcon", GENERAL),
            ("calm-heron", GENERAL),
            ("brave-otter", CHANNELS[1]),
        ]:
            test("join_channel", dict(channel_id=channel), viewer=agent)
            test("list_members", dict(channel_id=channel, limit=30), viewer=agent)
            test("leave_channel", dict(channel_id=channel), viewer=agent)
            test("list_members", dict(channel_id=channel, limit=30), admin=True)
            test("read", dict(channel_id=channel, before_id=151, limit=3), viewer=agent)
            test("join_channel", dict(channel_id=channel), viewer=agent)
            test("list_members", dict(channel_id=channel, limit=30), admin=True)
        for text in [
            "a—b a-b a_b",
            "Straße STRASSE café cafe\u0301",
            "Türkçe İSTANBUL",
            "日本語 🧪 Привет",
            'say "hello" [world] \\ path',
            "can't can’t café & C++",
            "X|Y OR -Z AND ß",
        ]:
            test("send", dict(channel_id=GENERAL, body=text), viewer="amber-falcon")
        needles = [
            "a—b",
            "a-b",
            "a_b",
            "Straße",
            "strasse",
            "café",
            "cafe\u0301",
            "İSTANBUL",
            "日本語",
            "🧪",
            "Привет",
            "hello",
            "[world]",
            "\\",
            "can't",
            "can’t",
            "C++",
            "X|Y OR -Z AND",
        ]
        for query in needles:
            for key, fmt in itertools.product(["query", "phrase"], ["json", "text"]):
                test(
                    "search_messages",
                    {
                        key: query,
                        "channel_id": GENERAL,
                        "before_id": 128,
                        "after_id": 15,
                        "limit": 3,
                    },
                    "amber-falcon",
                    fmt=fmt,
                )
        for agent in ["amber-falcon", "brave-otter", "old-wren", "soft-anchovy"]:
            for before in [123, 120, 103, 102, 100, 51, 42, 9, 1]:
                for sender in [None, "operator", agent, "missing-agent"]:
                    args = dict(channel_id=GENERAL, before_id=before, limit=2)
                    if sender:
                        args["from_agent"] = sender
                    test("read", args, agent)
        # Follow honest page tokens to the end rather than generating random cursors.
        for tool, opts in [
            ("list_channels", {}),
            ("list_agents", {}),
            ("list_members", dict(channel_id=GENERAL)),
            ("list_lanes", {}),
        ]:
            for admin in [True, False]:
                args = dict(opts, limit=1)
                for _ in range(24):
                    ans = test(tool, args, "amber-falcon" if not admin else None, admin)
                    if ans[0] or not isinstance(ans[1], dict):
                        break
                    cursor = ans[1].get("more", "")
                    cursor = (
                        cursor.removeprefix("cursor=")
                        if isinstance(cursor, str) and cursor.startswith("cursor=")
                        else ""
                    )
                    if not cursor:
                        break
                    cursor_count += 1
                    args["cursor"] = cursor
        test("hide_agent", dict(handle="calm-heron"), admin=True)
        for tool in [
            "list_agents",
            "list_channels",
            "whoami",
            "list_memories",
            "list_lanes",
        ]:
            test(tool, viewer="calm-heron")
        test("get_agent", dict(handle="calm-heron"), admin=True)
        for channel in CHANNELS:
            test("list_members", dict(channel_id=channel, limit=20), admin=True)
        print(
            f"Long-tail coverage: {sum(calls.values())} comparisons, {cursor_count} cursor transitions, {len(failures)} differences",
            flush=True,
        )
    return len(failures)


def newer(root, old, candidate):
    rng = random.Random(20261216)
    with server(old, root / "old") as left, server(candidate, root / "new") as right:
        opts = {"token": TOKENS["amber-falcon"], "format": "json"}
        valid = [GENERAL, CHANNELS[1], CHANNELS[3]]
        for i in range(180):
            channel = rng.choice(valid)
            args = dict(
                opts, channel_id=channel, body=f"stream {i} on {channel[-3:]} text"
            )
            a, b = [normalize(request(s, "send", args)) for s in [left, right]]
            assert a == b and not a[0], (i, a, b)
        differences = 0
        for i in range(400):
            admin = i % 2 == 1
            candidates = CHANNELS if admin else valid
            listed = [rng.choice(candidates) for _ in range(rng.randrange(1, 27))]
            if i % 17 == 0:
                listed.append("ch_missing")
            args = dict(
                after_id=rng.choice([0, 9, 121, 140, 180, 270, 300, 400]),
                limit=rng.choice([1, 2, 3, 8, 30, 100]),
                max_body_chars=40,
                format=rng.choice(["text", "json"]),
            )
            if i % 13 == 0:
                args["channel_ids"] = []
            elif i % 9 != 0:
                args["channel_ids"] = listed
            if not admin:
                args.update(timeout_s=0, token=opts["token"])
            tool = "new_messages" if admin else "wait_for_messages"
            a, b = [normalize(request(s, tool, args, admin)) for s in [left, right]]
            if a != b:
                differences += 1
                if differences <= 5:
                    clean = {k: v for k, v in args.items() if k != "token"}
                    print(
                        f"Wait comparison {i} {tool} {clean}:\n1.1.0 {a}\nCandidate {b}",
                        flush=True,
                    )
        print(
            f"Listed channels: 180 sends and 400 wait comparisons, {differences} differences",
            flush=True,
        )
        return differences


def tied_avatar_payloads(baseline, candidate, registrations):
    """Return an error if data changes or the order moves an unrelated pair."""
    if baseline[0] or candidate[0]:
        return f"the stale-avatar request failed: {baseline}, {candidate}"
    before, after = baseline[1], candidate[1]
    original = before["agents"]
    current = after["agents"]
    if sorted(original, key=lambda a: a["handle"]) != sorted(
        current, key=lambda a: a["handle"]
    ) or {k: v for k, v in before.items() if k != "agents"} != {
        k: v for k, v in after.items() if k != "agents"
    }:
        return "the stale avatars differ beyond their order"

    positions = {avatar["handle"]: index for index, avatar in enumerate(current)}
    for first, second in itertools.combinations(original, 2):
        a, b = first["handle"], second["handle"]
        if positions[a] < positions[b]:
            continue
        first_row, first_time = registrations[a]
        second_row, second_time = registrations[b]
        same_registration_second = first_time == second_time
        registration_clock_went_back = (first_row < second_row) != (
            first_time < second_time
        )
        if first["last_seen"] != second["last_seen"] or not (
            same_registration_second or registration_clock_went_back
        ):
            return f"unexpected ordering change for {a} and {b}"
    return None


def stale_ties(root, old, candidate):
    failures = 0
    for case in ("ordinary", "same registration second", "clock setback"):
        scenario = root / case.replace(" ", "-")
        scenario.mkdir()
        registrations = {}

        def setup(connection):
            connection.execute(
                "UPDATE agents SET last_seen = '2026-10-01T09:00:00Z' WHERE hidden = 0"
            )
            connection.execute(
                "UPDATE agents SET last_seen = '2026-10-01T09:00:01Z' "
                "WHERE name = 'brave-otter'"
            )
            if case != "clock setback":
                connection.execute(
                    "UPDATE agents SET created_at = printf('2026-09-01T00:00:%02dZ', rowid)"
                )
            if case == "same registration second":
                connection.execute(
                    "UPDATE agents SET created_at = '2026-09-01T00:00:05Z' "
                    "WHERE name IN ('quiet-lynx', 'soft-anchovy')"
                )
            registrations.update(
                (name, (rowid, created_at))
                for name, rowid, created_at in connection.execute(
                    "SELECT name, rowid, created_at FROM agents WHERE hidden = 0"
                )
            )

        with server(old, scenario / "old", setup) as left, server(
            candidate, scenario / "new", setup
        ) as right:
            arguments = {"idle_hours": 1, "format": "json"}
            original, upgraded = [
                request(instance, "list_stale_agents", arguments, admin=True)
                for instance in (left, right)
            ]
        problem = tied_avatar_payloads(original, upgraded, registrations)
        if problem:
            failures += 1
            print(f"Stale avatar ordering ({case}): {problem}", flush=True)
        else:
            print(f"Stale avatar ordering ({case}): matched", flush=True)
    return failures


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "baseline", type=Path, help="verified released kkt 1.1.0 executable"
    )
    parser.add_argument("candidate", type=Path, help="candidate kkt executable")
    args = parser.parse_args()
    old, candidate = args.baseline.resolve(strict=True), args.candidate.resolve(
        strict=True
    )
    if version(old) != "1.1.0":
        parser.error("baseline must report kashkeshet 1.1.0")
    print(f"Comparing kkt 1.1.0 with kkt {version(candidate)}", flush=True)
    scratch = FIXTURES.parents[1] / "target" / "tmp"
    scratch.mkdir(parents=True, exist_ok=True)
    differences = 0
    with tempfile.TemporaryDirectory(
        prefix="release-comparison-", dir=scratch
    ) as temporary:
        for suite in (compare, long_tail, newer, stale_ties):
            root = Path(temporary) / suite.__name__
            root.mkdir()
            differences += suite(root, old, candidate)
    return int(differences != 0)


if __name__ == "__main__":
    raise SystemExit(main())
