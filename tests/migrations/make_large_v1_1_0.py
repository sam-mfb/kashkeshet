#!/usr/bin/env python3
"""Build a large kkt 1.1.0 database (default: 1,000,000 messages) for timing runs.

Run by hand, never in CI; the generated database file is for local before/after
startup, search, posting and upgrade timings and must never be committed.

Example:
    python3 tests/migrations/make_large_v1_1_0.py target/tmp/large-v1.1.0.db
"""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import os
import platform
import random
import re
import shutil
import signal
import sqlite3
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.request
from pathlib import Path

RELEASE_VERSION = "v1.1.0"
RELEASE_REPO = "sam-mfb/kashkeshet"
EXPECTED_VERSION_LINE = "kashkeshet 1.1.0"
EXPECTED_RELEASE_NUMBER = "1.1.0"
EXPECTED_RELEASE_COMMIT = "5f25c5b24bb53a95f72d93599efbcb18eaf55cdb"
SQLITE_SIDECAR_SUFFIXES = ("-wal", "-shm", "-journal")

# Offline-only test token for authenticating as `amber-falcon` in local timing runs.
BENCH_AGENT = "amber-falcon"
BENCH_TOKEN = "act_benchamberfalcon0000000000"
BENCH_RECOVERY = "arc_benchamberfalcon0000000000"

ADJECTIVES = [
    "amber",
    "brisk",
    "calm",
    "clever",
    "cobalt",
    "crisp",
    "daring",
    "eager",
    "faint",
    "gentle",
]
ANIMALS = [
    "falcon",
    "otter",
    "heron",
    "wren",
    "lynx",
    "badger",
    "finch",
    "kestrel",
    "martin",
    "plover",
]

SUBJECTS = [
    "scheduler loop",
    "config loader",
    "frame decoder",
    "snapshot reader",
    "cursor tracker",
    "session router",
    "worker pool",
    "index builder",
    "stream buffer",
    "retry timer",
    "header parser",
    "queue drainer",
    "batch writer",
    "socket listener",
    "state watcher",
    "cache warmer",
]

VERBS = [
    "finished cleanly on",
    "validated invariants for",
    "cleared pending work in",
    "recorded steady latency across",
    "checked boundary cases on",
    "confirmed ordering for",
    "replayed synthetic load against",
    "trimmed idle handles in",
    "verified recovery steps on",
    "measured throughput across",
    "completed smoke checks for",
    "inspected memory bounds in",
]

COMPONENTS = [
    "shard-01",
    "shard-02",
    "shard-03",
    "shard-04",
    "stage-alpha",
    "stage-beta",
    "node-east",
    "node-west",
    "runner-a",
    "runner-b",
    "lane-worker",
    "edge-gateway",
]

COMMON_CLAUSES = [
    "parser checks and release builds look green after review",
    "channel summary and review notes match the release checklist",
    "builds stayed green across the parser test matrix",
    "review pass confirmed channel ordering and parser limits",
    "ordinary status update with steady queue depth and clean logs",
    "routine health check reported nominal latency on loopback",
    "incremental pass completed with zero warnings on all targets",
    "periodic sweep finished within the expected window",
]

MEDIUM_TOKENS = [
    "long-poll",
    "PDF.js",
    "backpressure",
    "checkpoint",
    "raft-quorum",
]

FILLER_WORDS = [
    "adapter",
    "archive",
    "balance",
    "barrier",
    "beacons",
    "bracket",
    "buckets",
    "bundle",
    "cadence",
    "catalog",
    "circuit",
    "cluster",
    "compact",
    "context",
    "counter",
    "courier",
    "credits",
    "current",
    "dataset",
    "decoder",
    "default",
    "deliver",
    "diagram",
    "digest",
    "dispatch",
    "durable",
    "element",
    "emitter",
    "entries",
    "excerpt",
    "fixture",
    "folding",
    "framing",
    "gateway",
    "grammar",
    "guarded",
    "handler",
    "harvest",
    "headers",
    "history",
    "horizon",
    "inbound",
    "indexed",
    "journal",
    "keyset",
    "lantern",
    "lattice",
    "leaflet",
    "limiter",
    "locator",
    "logical",
    "markers",
    "marshal",
    "metrics",
    "mirrors",
    "modular",
    "monitor",
    "network",
    "nominal",
    "notices",
    "offsets",
    "operand",
    "options",
    "ordered",
    "outcome",
    "outline",
    "package",
    "packets",
    "payload",
    "pending",
    "pointer",
    "polling",
    "profile",
    "project",
    "prompts",
    "publish",
    "queries",
    "quorum",
    "receipt",
    "records",
    "reducer",
    "refresh",
    "regular",
    "relayed",
    "replica",
    "request",
    "resolve",
    "restore",
    "results",
    "routing",
    "runtime",
    "samples",
    "scanner",
    "schemas",
    "section",
    "segment",
    "service",
    "session",
    "signals",
    "sockets",
    "sources",
    "sponsor",
    "staging",
    "started",
    "storage",
    "streams",
    "summary",
    "surface",
    "switch",
    "tablets",
    "targets",
    "threads",
    "tickets",
    "timeout",
    "tracker",
    "traffic",
    "transit",
    "trigger",
    "tupelo",
    "uniform",
    "updates",
    "upgrade",
    "ventana",
    "version",
    "visible",
    "voucher",
    "waiting",
    "watcher",
    "weights",
    "window",
    "workers",
    "wrapper",
]


def sha256_bytes(text: str) -> bytes:
    return hashlib.sha256(text.encode("utf-8")).digest()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while chunk := handle.read(1024 * 1024):
            digest.update(chunk)
    return digest.hexdigest()


def native_archive_name() -> str:
    sys_name = sys.platform
    machine = platform.machine().lower()
    if sys_name.startswith("linux"):
        if machine in ("aarch64", "arm64"):
            return "kashkeshet-aarch64-unknown-linux-gnu.tar.xz"
        if machine in ("x86_64", "amd64"):
            return "kashkeshet-x86_64-unknown-linux-gnu.tar.xz"
    elif sys_name == "darwin":
        if machine in ("arm64", "aarch64"):
            return "kashkeshet-aarch64-apple-darwin.tar.xz"
        if machine in ("x86_64", "amd64"):
            return "kashkeshet-x86_64-apple-darwin.tar.xz"
    raise SystemExit(f"unsupported platform for prebuilt {RELEASE_VERSION}: {sys_name} / {machine}")


def verify_kkt_1_1_0(binary: Path, home_dir: Path) -> None:
    proc = subprocess.run(
        [str(binary), "--version"],
        env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": str(home_dir)},
        text=True,
        capture_output=True,
        check=True,
    )
    actual = proc.stdout.strip()
    if actual != EXPECTED_VERSION_LINE:
        raise SystemExit(f"expected `{EXPECTED_VERSION_LINE}`, got `{actual}` from {binary}")


def download_kkt_1_1_0(dest_dir: Path, home_dir: Path) -> Path:
    archive = native_archive_name()
    checksum_name = f"{archive}.sha256"
    archive_path = dest_dir / archive
    checksum_path = dest_dir / checksum_name

    if shutil.which("gh"):
        proc = subprocess.run(
            [
                "gh",
                "release",
                "download",
                RELEASE_VERSION,
                "-R",
                RELEASE_REPO,
                "--pattern",
                archive,
                "--pattern",
                checksum_name,
            ],
            cwd=str(dest_dir),
            text=True,
            capture_output=True,
        )
        if proc.returncode != 0:
            raise SystemExit(f"gh release download failed:\n{proc.stderr}")
    else:
        base = f"https://github.com/{RELEASE_REPO}/releases/download/{RELEASE_VERSION}"
        for name, target in [(archive, archive_path), (checksum_name, checksum_path)]:
            urllib.request.urlretrieve(f"{base}/{name}", target)

    expected = checksum_path.read_text(encoding="utf-8").strip().split()[0].lower()
    actual = sha256_file(archive_path).lower()
    if actual != expected:
        raise SystemExit(
            f"SHA-256 mismatch for {archive}: expected {expected}, got {actual}"
        )

    with tarfile.open(archive_path, "r:xz") as tar:
        for member in tar.getmembers():
            if Path(member.name).name == "kkt" and member.isfile():
                extracted = tar.extractfile(member)
                assert extracted is not None
                out_bin = dest_dir / "kkt-1.1.0"
                with out_bin.open("wb") as out_f:
                    shutil.copyfileobj(extracted, out_f)
                out_bin.chmod(0o755)
                verify_kkt_1_1_0(out_bin, home_dir)
                return out_bin
    raise SystemExit(f"kkt executable not found in {archive}")


def sqlite_sidecars(db_path: Path) -> tuple[Path, ...]:
    return tuple(db_path.parent / f"{db_path.name}{suffix}" for suffix in SQLITE_SIDECAR_SUFFIXES)


def normalized_entry(path: Path) -> Path:
    expanded = Path(os.path.abspath(os.fspath(path)))
    return expanded.parent.resolve(strict=False) / expanded.name


def paths_alias(first: Path, second: Path) -> bool:
    if normalized_entry(first) == normalized_entry(second):
        return True
    if first.resolve(strict=False) == second.resolve(strict=False):
        return True
    if os.path.exists(first) and os.path.exists(second) and os.path.samefile(first, second):
        return True
    return False


def ensure_output_not_tracked(repo_root: Path, output: Path) -> None:
    resolved_repo = repo_root.resolve()
    for candidate in (normalized_entry(output), output.resolve(strict=False)):
        try:
            candidate.relative_to(resolved_repo)
        except ValueError:
            continue
        proc = subprocess.run(
            ["git", "check-ignore", "-q", str(candidate)],
            cwd=str(resolved_repo),
        )
        if proc.returncode != 0:
            raise SystemExit(
                f"refusing to write large database or summary inside repository at non-ignored path {output}; "
                "use target/tmp/... or a path outside the repository (or ending in .db)"
            )


def check_destinations(output: Path, summary_json: Path | None, force: bool) -> None:
    db_targets = (output, *sqlite_sidecars(output))
    all_targets = (*db_targets, summary_json) if summary_json is not None else db_targets

    for target in all_targets:
        if os.path.lexists(target) and target.is_dir() and not target.is_symlink():
            raise SystemExit(f"refusing to overwrite directory {target}")

    if summary_json is not None:
        for db_target in db_targets:
            if paths_alias(summary_json, db_target):
                raise SystemExit(
                    f"--summary-json ({summary_json}) must not alias output or its SQLite sidecars ({db_target})"
                )

    for sidecar in sqlite_sidecars(output):
        if os.path.lexists(sidecar):
            raise SystemExit(
                f"refusing destination SQLite sidecar {sidecar}; "
                "checkpoint or close the existing database so no -wal, -shm or -journal file is present"
            )

    if not force:
        replaceable = (output, summary_json) if summary_json is not None else (output,)
        for target in replaceable:
            if os.path.lexists(target):
                raise SystemExit(f"{target} already exists; pass --force to replace it")


def publish_file_no_clobber(staged: Path, destination: Path) -> None:
    try:
        os.link(staged, destination)
    except FileExistsError as exc:
        raise SystemExit(f"{destination} already exists; pass --force to replace it") from exc
    staged.unlink()


def write_text_destination(destination: Path, text: str, force: bool) -> None:
    destination.parent.mkdir(parents=True, exist_ok=True)
    data = text.encode("utf-8")
    if not force:
        flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL
        if hasattr(os, "O_NOFOLLOW"):
            flags |= os.O_NOFOLLOW
        try:
            fd = os.open(destination, flags, 0o666)
        except FileExistsError as exc:
            raise SystemExit(f"{destination} already exists; pass --force to replace it") from exc
        except OSError as exc:
            raise SystemExit(f"refusing to write {destination}: {exc}") from exc
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
        return

    fd, tmp_name = tempfile.mkstemp(
        prefix=f".{destination.name}.tmp-", dir=str(destination.parent)
    )
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
        os.replace(tmp_path, destination)
    finally:
        if os.path.lexists(tmp_path):
            tmp_path.unlink()


class RunningKkt:
    def __init__(self, binary: Path, work_dir: Path, args: list[str]) -> None:
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": str(work_dir / "home"),
            "LC_ALL": "C.UTF-8",
        }
        self.proc = subprocess.Popen(
            [str(binary), *args],
            cwd=str(work_dir),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            bufsize=1,
        )
        self.base_url = ""
        lines: list[str] = []
        deadline = time.monotonic() + 20.0
        assert self.proc.stdout is not None
        while time.monotonic() < deadline:
            line = self.proc.stdout.readline()
            if not line:
                if self.proc.poll() is not None:
                    break
                time.sleep(0.02)
                continue
            lines.append(line.rstrip())
            match = re.search(r"bound to (127\.0\.0\.1:\d+)", line)
            if match:
                self.base_url = f"http://{match.group(1)}"
                break
        if not self.base_url:
            self.stop()
            raise RuntimeError("kkt serve did not bind:\n" + "\n".join(lines))

    def stop(self) -> None:
        if self.proc.poll() is None:
            self.proc.send_signal(signal.SIGTERM)
            try:
                self.proc.wait(timeout=15)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)
        if self.proc.stdout:
            self.proc.stdout.close()


def mcp_call(base_url: str, tool: str, arguments: dict) -> dict:
    payload = json.dumps(
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": tool, "arguments": arguments},
        }
    ).encode("utf-8")
    req = urllib.request.Request(
        f"{base_url}/mcp",
        data=payload,
        headers={
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
            "mcp-protocol-version": "2025-06-18",
        },
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=30) as resp:
        raw = resp.read().decode("utf-8")
    for line in raw.splitlines():
        if line.startswith("data:"):
            data = line[len("data:") :].strip()
            if data:
                msg = json.loads(data)
                if "result" in msg:
                    result = msg["result"]
                    if result.get("isError"):
                        raise RuntimeError(f"{tool} returned error: {result}")
                    return json.loads(result["content"][0]["text"])
    raise RuntimeError(f"no MCP result for {tool}: {raw!r}")


def probe_1_1_0_server_run(kkt_bin: Path, work_dir: Path) -> tuple[str, str, str, str]:
    srv = RunningKkt(
        kkt_bin,
        work_dir,
        ["serve", "--db", "probe.sqlite", "--bind", "127.0.0.1:0", "--no-access-key"],
    )
    srv.stop()
    conn = sqlite3.connect(work_dir / "probe.sqlite")
    row = conn.execute(
        "SELECT version, git_commit, settings, instructions_sha256 FROM server_runs WHERE id = 1"
    ).fetchone()
    conn.close()
    assert row is not None
    for probe_file in (work_dir / "probe.sqlite", *sqlite_sidecars(work_dir / "probe.sqlite")):
        if os.path.lexists(probe_file):
            probe_file.unlink()
    version, git_commit, settings, instructions_sha256 = row
    if version != EXPECTED_RELEASE_NUMBER or git_commit != EXPECTED_RELEASE_COMMIT:
        raise SystemExit(
            f"expected released kkt {EXPECTED_RELEASE_NUMBER} at commit {EXPECTED_RELEASE_COMMIT}, "
            f"got version={version!r} git_commit={git_commit!r} from {kkt_bin}"
        )
    return version, git_commit, settings, instructions_sha256


def format_utc(epoch_seconds: int) -> str:
    return dt.datetime.fromtimestamp(epoch_seconds, tz=dt.timezone.utc).strftime(
        "%Y-%m-%dT%H:%M:%SZ"
    )


def populate_legacy_22(
    db_path: Path,
    sql_dir: Path,
    run_meta: tuple[str, str, str, str],
    bulk_messages: int,
    seed: int,
) -> dict:
    rng = random.Random(seed)
    sql_files = sorted(sql_dir.glob("*.sql"))
    if len(sql_files) != 22:
        raise SystemExit(f"expected 22 SQL migrations in {sql_dir}, found {len(sql_files)}")

    conn = sqlite3.connect(db_path)
    conn.execute("PRAGMA foreign_keys = OFF")
    conn.execute("PRAGMA journal_mode = MEMORY")
    conn.execute("PRAGMA synchronous = OFF")
    conn.execute("PRAGMA temp_store = MEMORY")
    conn.execute("PRAGMA cache_size = -131072")

    for sql_file in sql_files:
        conn.executescript(sql_file.read_text(encoding="utf-8"))
    conn.execute("PRAGMA user_version = 22")
    # `kkt` 1.1.0's adopter rebuilds `kkt_search_messages` with `kkt-search` itself.
    conn.execute("DROP TRIGGER IF EXISTS messages_fts_insert")

    conn.execute("BEGIN")
    version, git_commit, settings, instructions_sha256 = run_meta
    conn.execute(
        "INSERT INTO server_runs (id, started_at, version, git_commit, settings, instructions_sha256) "
        "VALUES (1, '2026-06-01T00:00:00Z', ?, ?, ?, ?)",
        (version, git_commit, settings, instructions_sha256),
    )

    conn.executemany(
        "INSERT INTO operator_instructions (version, text, saved_at, run_id, saved_by_admin) "
        "VALUES (?, ?, ?, 1, ?)",
        [
            (1, "Keep messages concise and synthetic.", "2026-06-01T00:01:00Z", None),
            (
                2,
                "Synthetic benchmark server announcement for timing checks.",
                "2026-06-01T00:02:00Z",
                "admin-sentinel",
            ),
        ],
    )

    conn.executemany(
        "INSERT INTO lanes (name, created_at, run_id, retired_at, retired_by_admin, retired_run_id) "
        "VALUES (?, '2026-06-01T00:03:00Z', 1, ?, ?, ?)",
        [
            ("reviewer", None, None, None),
            ("old-lane", "2026-07-01T00:00:00Z", "admin-sentinel", 1),
            ("writer", None, None, None),
        ],
    )
    conn.executemany(
        "INSERT INTO lane_versions (lane, version, description, text, saved_at, run_id, "
        "saved_by_admin, source_folder, source_commit) VALUES (?, ?, ?, ?, '2026-06-01T00:04:00Z', 1, ?, ?, ?)",
        [
            ("reviewer", 1, "Reviews changes", "Check every invariant.", None, None, None),
            (
                "reviewer",
                2,
                "Reviews changes closely",
                "Check every invariant and timing.",
                "admin-sentinel",
                None,
                None,
            ),
            ("old-lane", 1, "Retired work", "Legacy instructions.", None, None, None),
            ("writer", 1, "Writes summaries", "Keep notes clear.", None, "/srv/lanes", "abcdef0"),
        ],
    )

    handles: list[str] = [
        BENCH_AGENT,
        "brave-otter",
        "calm-heron",
        "old-wren",
        "quiet-lynx",
    ]
    for adj in ADJECTIVES:
        for animal in ANIMALS:
            candidate = f"{adj}-{animal}"
            if candidate not in handles and len(handles) < 40:
                handles.append(candidate)

    active_handles: list[str] = []
    for idx, handle in enumerate(handles):
        if handle == BENCH_AGENT:
            tok_hash = sha256_bytes(BENCH_TOKEN)
            rec_hash = sha256_bytes(BENCH_RECOVERY)
            lane = "reviewer"
            lane_ver = 1
        else:
            tok_hash = sha256_bytes(f"synthetic-token-{seed}-{handle}")
            rec_hash = sha256_bytes(f"synthetic-recovery-{seed}-{handle}") if idx % 2 == 0 else None
            lane = "writer" if idx % 7 == 0 else ("old-lane" if handle == "quiet-lynx" else None)
            lane_ver = 1 if lane else None
        revoked_at = "2026-09-01T00:00:00Z" if handle in ("brave-otter", "calm-heron") else None
        hidden = 1 if handle == "calm-heron" else 0
        if revoked_at is None and hidden == 0:
            active_handles.append(handle)
        desc = f"Synthetic worker #{idx + 1} for benchmark corpus" if idx % 3 != 2 else None
        created_at = f"2026-06-01T00:{5 + idx:02d}:00Z"
        last_seen = None if handle == "old-wren" else f"2026-11-30T12:{idx:02d}:00Z"
        agent_run = None if handle == "old-wren" else 1
        client_name = "kashkeshet" if idx % 2 == 0 and handle != "old-wren" else None
        client_ver = "1.1.0" if client_name else None
        client_at = f"2026-06-02T01:{idx:02d}:00Z" if client_name else None
        client_run = 1 if client_name else None
        lane_at = f"2026-06-03T02:{idx:02d}:00Z" if lane else None
        lane_run = 1 if lane else None
        conn.execute(
            "INSERT INTO agents (name, token_hash, created_at, last_seen, run_id, revoked_at, "
            "recovery_hash, description, handoff_note, handoff_note_set_at, hidden, "
            "client_name, client_version, client_recorded_at, client_run_id, "
            "lane, lane_version, lane_taken_at, lane_run_id, swarm) "
            "VALUES (?, ?, ?, ?, ?, ?, ?, ?, '', NULL, ?, "
            "?, ?, ?, ?, ?, ?, ?, ?, 'sw_main')",
            (
                handle,
                tok_hash,
                created_at,
                last_seen,
                agent_run,
                revoked_at,
                rec_hash,
                desc,
                hidden,
                client_name,
                client_ver,
                client_at,
                client_run,
                lane,
                lane_ver,
                lane_at,
                lane_run,
            ),
        )

    for idx, handle in enumerate(handles[:15]):
        conn.execute(
            "INSERT INTO memory_entries (agent, name, text, saved_at, run_id) "
            "VALUES (?, 'handoff', ?, ?, ?)",
            (
                handle,
                f"Synthetic handoff state for {handle}.",
                f"2026-08-01T00:{idx:02d}:00Z",
                None if idx == 0 else 1,
            ),
        )

    open_channels: list[str] = []
    member_closed_channels: list[str] = []
    other_closed_channels: list[str] = []
    hidden_channels: list[str] = []

    for i in range(15):
        cid = f"ch_open{i:02d}b0"
        open_channels.append(cid)
        name = "general" if i == 0 else f"workstream-{i:02d}"
        creator = BENCH_AGENT if i == 0 else active_handles[i % len(active_handles)]
        owner = "quiet-lynx" if i == 0 else creator
        ch_run = None if i == 0 else 1
        conn.execute(
            "INSERT INTO channels (id, name, purpose, is_open, created_by, created_at, note, "
            "note_edited_by, note_edited_at, hidden, owner, run_id, note_run_id, swarm) "
            "VALUES (?, ?, ?, 1, ?, ?, ?, ?, ?, 0, ?, ?, 1, 'sw_main')",
            (
                cid,
                name,
                f"Synthetic open channel {i}",
                creator,
                f"2026-06-01T01:{i:02d}:00Z",
                f"Pinned note for {name}.",
                creator,
                f"2026-06-01T02:{i:02d}:00Z",
                owner,
                ch_run,
            ),
        )
        members = {BENCH_AGENT, creator, owner}
        while len(members) < 8:
            members.add(rng.choice(active_handles))
        for m_idx, member in enumerate(sorted(members)):
            conn.execute(
                "INSERT INTO memberships (channel_id, agent, joined_at) VALUES (?, ?, ?)",
                (cid, member, f"2026-06-01T03:{i:02d}:{m_idx:02d}Z"),
            )

    for i in range(3):
        cid = f"ch_clsm{i:02d}b0"
        member_closed_channels.append(cid)
        conn.execute(
            "INSERT INTO channels (id, name, purpose, is_open, created_by, created_at, note, "
            "note_edited_by, note_edited_at, hidden, owner, run_id, note_run_id, swarm) "
            "VALUES (?, ?, 'Closed team channel', 0, ?, '2026-06-01T00:15:00Z', '', NULL, NULL, 0, ?, 1, NULL, 'sw_main')",
            (cid, f"team-closed-{i:02d}", BENCH_AGENT, BENCH_AGENT),
        )
        for member in [BENCH_AGENT, active_handles[(i + 1) % len(active_handles)], active_handles[(i + 2) % len(active_handles)]]:
            conn.execute(
                "INSERT INTO memberships (channel_id, agent, joined_at) VALUES (?, ?, '2026-06-01T00:16:00Z')",
                (cid, member),
            )

    for i in range(3):
        cid = f"ch_clso{i:02d}b0"
        other_closed_channels.append(cid)
        owner = active_handles[(i + 5) % len(active_handles)]
        assert owner != BENCH_AGENT
        conn.execute(
            "INSERT INTO channels (id, name, purpose, is_open, created_by, created_at, note, "
            "note_edited_by, note_edited_at, hidden, owner, run_id, note_run_id, swarm) "
            "VALUES (?, ?, 'Private channel outside bench agent', 0, ?, '2026-06-01T00:17:00Z', '', NULL, NULL, 0, ?, 1, NULL, 'sw_main')",
            (cid, f"other-closed-{i:02d}", owner, owner),
        )
        peer = active_handles[(i + 6) % len(active_handles)]
        if peer == BENCH_AGENT:
            peer = active_handles[(i + 7) % len(active_handles)]
        for member in {owner, peer}:
            conn.execute(
                "INSERT INTO memberships (channel_id, agent, joined_at) VALUES (?, ?, '2026-06-01T00:18:00Z')",
                (cid, member),
            )

    for i in range(2):
        cid = f"ch_hidn{i:02d}b0"
        hidden_channels.append(cid)
        conn.execute(
            "INSERT INTO channels (id, name, purpose, is_open, created_by, created_at, note, "
            "note_edited_by, note_edited_at, hidden, owner, run_id, note_run_id, swarm) "
            "VALUES (?, ?, 'Archived channel', 0, ?, '2026-06-01T00:19:00Z', '', NULL, NULL, 1, ?, 1, NULL, 'sw_main')",
            (cid, f"archived-{i:02d}", BENCH_AGENT, BENCH_AGENT),
        )

    empty_cid = "ch_empt00b0"
    conn.execute(
        "INSERT INTO channels (id, name, purpose, is_open, created_by, created_at, note, "
        "note_edited_by, note_edited_at, hidden, owner, run_id, note_run_id, swarm) "
        "VALUES (?, 'quiet-room', 'Empty channel', 0, ?, '2026-06-01T00:20:00Z', '', NULL, NULL, 0, ?, 1, NULL, 'sw_main')",
        (empty_cid, "quiet-lynx", "quiet-lynx"),
    )
    conn.execute(
        "INSERT INTO memberships (channel_id, agent, joined_at) VALUES (?, 'quiet-lynx', '2026-06-01T00:20:00Z')",
        (empty_cid,),
    )

    # Exact needle placements across `1..=bulk_messages` so search correctness and timings
    # have known hit counts for visible vs non-member closed channels.
    visible_quartz = 24
    hidden_from_bench_quartz = 6
    velvet_count = 5
    phrase_count = 12

    all_slots = rng.sample(
        range(1, bulk_messages + 1),
        visible_quartz + hidden_from_bench_quartz + velvet_count + phrase_count,
    )
    quartz_open_ids = set(all_slots[:visible_quartz])
    quartz_other_closed_ids = set(
        all_slots[visible_quartz : visible_quartz + hidden_from_bench_quartz]
    )
    velvet_ids = set(
        all_slots[
            visible_quartz
            + hidden_from_bench_quartz : visible_quartz
            + hidden_from_bench_quartz
            + velvet_count
        ]
    )
    phrase_ids = set(all_slots[-phrase_count:])

    posting_channels = (
        open_channels * 4 + member_closed_channels + other_closed_channels + hidden_channels[:1]
    )

    start_epoch = int(dt.datetime(2026, 6, 2, 0, 0, 0, tzinfo=dt.timezone.utc).timestamp())
    end_epoch = int(dt.datetime(2026, 12, 1, 0, 0, 0, tzinfo=dt.timezone.utc).timestamp())
    span_seconds = max(1, end_epoch - start_epoch)

    # Pre-build 4,096 varied base templates and combine them with per-message counters/words
    # so bulk generation of 1,000,000 rows finishes in a few seconds while keeping varied text.
    templates: list[str] = []
    for _ in range(4096):
        subj = rng.choice(SUBJECTS)
        verb = rng.choice(VERBS)
        comp = rng.choice(COMPONENTS)
        clause = rng.choice(COMMON_CLAUSES)
        w1, w2, w3, w4 = (
            rng.choice(FILLER_WORDS),
            rng.choice(FILLER_WORDS),
            rng.choice(FILLER_WORDS),
            rng.choice(FILLER_WORDS),
        )
        if rng.random() < 0.08:
            # Longer multi-line note
            extra = " ".join(rng.choices(FILLER_WORDS, k=24))
            templates.append(
                f"{subj} {verb} {comp}: {clause}.\n"
                f"details: {w1} {w2} {w3} {w4}; {extra}."
            )
        else:
            templates.append(f"{subj} {verb} {comp} ({w1} {w2} {w3}): {clause}.")

    insert_sql = (
        "INSERT INTO messages (id, channel_id, agent, body, created_at, run_id) "
        "VALUES (?, ?, ?, ?, ?, ?)"
    )
    batch: list[tuple[int, str, str, str, str, int | None]] = []
    batch_size = 20_000
    n_templates = len(templates)
    n_channels = len(posting_channels)
    n_agents = len(handles)
    n_medium = len(MEDIUM_TOKENS)

    cur_minute = -1
    cur_ts = ""

    for msg_id in range(1, bulk_messages + 1):
        sec = start_epoch + (msg_id * span_seconds) // bulk_messages
        if sec // 10 != cur_minute:
            cur_minute = sec // 10
            cur_ts = format_utc(sec)

        author = handles[(msg_id * 13 + 7) % n_agents]
        base = templates[(msg_id * 2654435761) & (n_templates - 1)]

        if msg_id in quartz_open_ids:
            ch = open_channels[msg_id % len(open_channels)]
            body = f"[item-{msg_id}] quartz-beacon marker observed: {base}"
        elif msg_id in quartz_other_closed_ids:
            ch = other_closed_channels[msg_id % len(other_closed_channels)]
            body = f"[item-{msg_id}] quartz-beacon private marker: {base}"
        elif msg_id in velvet_ids:
            ch = open_channels[msg_id % len(open_channels)]
            body = f"[item-{msg_id}] velvet-compass rare signal: {base}"
        elif msg_id in phrase_ids:
            ch = open_channels[msg_id % len(open_channels)]
            body = f"[item-{msg_id}] verified monotonic cursor handoff during check: {base}"
        elif msg_id % 200 == 0:
            ch = posting_channels[(msg_id * 7) % n_channels]
            med = MEDIUM_TOKENS[(msg_id // 200) % n_medium]
            body = f"[item-{msg_id}] {med} observation: {base}"
        else:
            ch = posting_channels[(msg_id * 7 + 3) % n_channels]
            body = f"[item-{msg_id}] {base}"

        msg_run = None if msg_id <= 10 else 1
        batch.append((msg_id, ch, author, body, cur_ts, msg_run))
        if len(batch) >= batch_size:
            conn.executemany(insert_sql, batch)
            batch.clear()

    if batch:
        conn.executemany(insert_sql, batch)
        batch.clear()

    conn.commit()
    conn.execute("PRAGMA journal_mode = WAL")
    conn.execute("PRAGMA synchronous = NORMAL")
    conn.close()

    return {
        "general_channel": open_channels[0],
        "open_channels": open_channels,
        "member_closed_channels": member_closed_channels,
        "other_closed_channels": other_closed_channels,
        "hidden_channels": hidden_channels,
        "empty_channel": empty_cid,
        "expected_bench_hits": {
            "quartz-beacon": visible_quartz,
            "velvet-compass": velvet_count,
            "phrase:monotonic cursor handoff": phrase_count,
        },
    }


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Build a large kkt 1.1.0 database (default: 1,000,000 messages) for local timings."
    )
    parser.add_argument(
        "output",
        type=Path,
        help="Destination path for the 1.1.0 SQLite database (must not be a git-tracked path).",
    )
    parser.add_argument(
        "--messages",
        type=int,
        default=1_000_000,
        help="Total messages in the database (default: 1000000, minimum: 100).",
    )
    parser.add_argument(
        "--seed",
        type=int,
        default=1,
        help="Deterministic seed for synthetic message generation (default: 1).",
    )
    parser.add_argument(
        "--kkt-1-1-0",
        type=Path,
        default=None,
        help="Path to a kkt 1.1.0 executable; downloaded and SHA-256 verified if omitted.",
    )
    parser.add_argument(
        "--summary-json",
        type=Path,
        default=None,
        help="Optional path to write a JSON summary (channels, test token, expected search counts).",
    )
    parser.add_argument(
        "--force",
        action="store_true",
        help="Overwrite existing output database and summary file if present (destination SQLite sidecars are always refused).",
    )
    args = parser.parse_args()

    if args.messages < 100:
        raise SystemExit("--messages must be at least 100")

    script_dir = Path(__file__).resolve().parent
    repo_root = script_dir.parent.parent
    sql_dir = script_dir / "sql"

    output = args.output
    ensure_output_not_tracked(repo_root, output)
    if args.summary_json is not None:
        ensure_output_not_tracked(repo_root, args.summary_json)

    check_destinations(output, args.summary_json, args.force)
    output.parent.mkdir(parents=True, exist_ok=True)

    t0 = time.monotonic()
    with tempfile.TemporaryDirectory(
        prefix=".make-large-v1.1.0-", dir=str(output.parent)
    ) as tmp:
        work_dir = Path(tmp)
        home_dir = work_dir / "home"
        home_dir.mkdir()

        if args.kkt_1_1_0 is not None:
            kkt_bin = args.kkt_1_1_0.resolve()
            verify_kkt_1_1_0(kkt_bin, home_dir)
        else:
            print(f"Downloading and verifying {RELEASE_VERSION} release binary...", file=sys.stderr)
            kkt_bin = download_kkt_1_1_0(work_dir, home_dir)

        run_meta = probe_1_1_0_server_run(kkt_bin, work_dir)

        live_tail = 20
        bulk_messages = args.messages - live_tail
        staged_db = work_dir / "staged.sqlite"

        t_seed = time.monotonic()
        print(
            f"Writing {bulk_messages:,} synthetic rows (seed={args.seed})...",
            file=sys.stderr,
        )
        corpus = populate_legacy_22(staged_db, sql_dir, run_meta, bulk_messages, args.seed)
        print(
            f"Seed rows written in {time.monotonic() - t_seed:.1f}s; "
            "building 1.1.0 schema and FTS5 index with kkt 1.1.0...",
            file=sys.stderr,
        )

        t_adopt = time.monotonic()
        subprocess.run(
            [
                str(kkt_bin),
                "lanes",
                "export",
                str(work_dir / "exported-lanes"),
                "--db",
                str(staged_db),
            ],
            cwd=str(work_dir),
            env={
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "HOME": str(home_dir),
                "LC_ALL": "C.UTF-8",
            },
            check=True,
            capture_output=True,
            text=True,
        )
        print(
            f"kkt 1.1.0 schema and FTS5 index built in {time.monotonic() - t_adopt:.1f}s; "
            f"posting {live_tail} live messages through kkt 1.1.0...",
            file=sys.stderr,
        )

        srv = RunningKkt(
            kkt_bin,
            work_dir,
            ["serve", "--db", "staged.sqlite", "--bind", "127.0.0.1:0", "--no-access-key"],
        )
        try:
            general = corpus["general_channel"]
            for i in range(live_tail):
                sent = mcp_call(
                    srv.base_url,
                    "send",
                    {
                        "token": BENCH_TOKEN,
                        "channel_id": general,
                        "body": f"live post {i + 1} through kkt 1.1.0 serve after bulk load",
                        "format": "json",
                    },
                )
            assert sent["message_id"] == args.messages

            # Leave `memberships` counter above its largest remaining row via 1.1.0 itself.
            temp_reg = mcp_call(srv.base_url, "register", {"format": "json"})
            for ch in corpus["open_channels"][:2]:
                mcp_call(
                    srv.base_url,
                    "join_channel",
                    {"token": temp_reg["token"], "channel_id": ch, "format": "json"},
                )
                mcp_call(
                    srv.base_url,
                    "leave_channel",
                    {"token": temp_reg["token"], "channel_id": ch, "format": "json"},
                )

            # Verify 1.1.0's own search answers on the indexed corpus.
            for query, expected in [
                ({"query": "quartz-beacon"}, corpus["expected_bench_hits"]["quartz-beacon"]),
                ({"query": "velvet-compass"}, corpus["expected_bench_hits"]["velvet-compass"]),
                (
                    {"phrase": "monotonic cursor handoff"},
                    corpus["expected_bench_hits"]["phrase:monotonic cursor handoff"],
                ),
            ]:
                res = mcp_call(
                    srv.base_url,
                    "search_messages",
                    {"token": BENCH_TOKEN, "limit": 100, "format": "json", **query},
                )
                got = len(res["hits"])
                if got != expected:
                    raise RuntimeError(f"search {query} returned {got} hits, expected {expected}")
        finally:
            srv.stop()

        # Advance `messages` sequence counter above `max(id)` as deleted/failed rows leave it,
        # checkpoint cleanly, and verify SQLite integrity.
        conn = sqlite3.connect(staged_db)
        total_msgs, max_id = conn.execute(
            "SELECT count(*), max(id) FROM messages"
        ).fetchone()
        assert total_msgs == args.messages and max_id == args.messages
        conn.execute(
            "UPDATE sqlite_sequence SET seq = ? WHERE name = 'messages'",
            (max_id + 15,),
        )
        conn.commit()
        conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        broken_fks = conn.execute("PRAGMA foreign_key_check").fetchall()
        if broken_fks:
            raise RuntimeError(f"PRAGMA foreign_key_check failed: {broken_fks}")
        integrity = conn.execute("PRAGMA integrity_check").fetchone()[0]
        if integrity != "ok":
            raise RuntimeError(f"PRAGMA integrity_check failed: {integrity}")
        seqs = dict(conn.execute("SELECT name, seq FROM sqlite_sequence").fetchall())
        max_mem_seq = conn.execute("SELECT max(seq) FROM memberships").fetchone()[0]
        versions = conn.execute(
            "SELECT name, version FROM kkt_db_versions ORDER BY name"
        ).fetchall()
        conn.close()

        # Reopen and close once so SQLite removes any empty WAL/SHM sidecars.
        for sidecar in sqlite_sidecars(staged_db):
            if os.path.lexists(sidecar):
                clean_conn = sqlite3.connect(staged_db)
                clean_conn.execute("SELECT 1 FROM sqlite_master LIMIT 1").fetchone()
                clean_conn.close()
                break

        assert seqs["messages"] > max_id
        assert seqs["memberships"] > max_mem_seq
        assert versions == [("core", 2)]

        size_bytes = staged_db.stat().st_size
        elapsed = time.monotonic() - t0
        summary = {
            "database": str(output),
            "created_by": EXPECTED_VERSION_LINE,
            "release_commit": EXPECTED_RELEASE_COMMIT,
            "kkt_db_versions": {"core": 2},
            "size_bytes": size_bytes,
            "messages": args.messages,
            "highest_message_id": max_id,
            "messages_counter": seqs["messages"],
            "max_membership_seq": max_mem_seq,
            "memberships_counter": seqs["memberships"],
            "elapsed_seconds": round(elapsed, 2),
            "bench_agent": {
                "handle": BENCH_AGENT,
                "token": BENCH_TOKEN,
                "general_channel": corpus["general_channel"],
            },
            "sample_queries": {
                "needle_rare": {"query": "velvet-compass", "expected_hits": 5},
                "needle_scoped": {"query": "quartz-beacon", "expected_hits": 24},
                "phrase": {"phrase": "monotonic cursor handoff", "expected_hits": 12},
                "medium": {"query": "long-poll"},
                "common": {"query": "parser builds green"},
            },
        }
        summary_text = json.dumps(summary, indent=2) + "\n"

        # Re-check destinations immediately before publication (always refusing any
        # destination SQLite sidecar) and publish without clobbering unless `--force`
        # was explicitly requested.
        check_destinations(output, args.summary_json, args.force)
        if args.force:
            os.replace(staged_db, output)
            if args.summary_json is not None:
                write_text_destination(args.summary_json, summary_text, force=True)
        else:
            if args.summary_json is not None:
                write_text_destination(args.summary_json, summary_text, force=False)
            try:
                publish_file_no_clobber(staged_db, output)
            except BaseException:
                if args.summary_json is not None and os.path.lexists(args.summary_json):
                    args.summary_json.unlink()
                raise

    print(summary_text, end="")


if __name__ == "__main__":
    main()
