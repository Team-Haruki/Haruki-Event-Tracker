"""Profile SQLite WAL file I/O in a disposable, offline Unix release build."""

import argparse
import json
import math
import os
import shutil
import subprocess
import tempfile
from bisect import bisect_left
from collections import defaultdict
from pathlib import Path
from statistics import mean

ROOT = Path(__file__).resolve().parents[1]


def instrument(source):
    """Time the bundled Unix VFS. No changes to the Cargo cache or server."""
    code = source.read_text()

    def replace(before, after):
        nonlocal code
        if code.count(before) != 1:
            raise RuntimeError(f"SQLite source changed, check probe at {before}")
        code = code.replace(before, after)

    # Classify at open time. A statement journal can start in memory and
    # spill to a temporary file before the WAL is synced.
    descriptor = "  int h;                              /* The file descriptor */"
    replace(descriptor, descriptor + "\n  int het_kind;")
    replace("open_finished:\n  if( rc!=SQLITE_OK ){", """
open_finished:
  if( rc==SQLITE_OK ) p->het_kind = eType;
  if( rc!=SQLITE_OK ){""")
    write = "static int unixWrite("
    replace(write, """
#include <time.h>
#include <stdio.h>
#include <errno.h>
typedef struct { long long ns, bytes, calls; } HetWrites;
static _Thread_local HetWrites het_wal, het_db, het_stmt, het_spilled;
static _Thread_local int het_spill;
static long long het_clock(clockid_t kind){
  struct timespec t;
  clock_gettime(kind, &t);
  return t.tv_sec*1000000000LL + t.tv_nsec;
}
static int het_unix_write(sqlite3_file*, const void*, int, sqlite3_int64);
static int unixWrite(sqlite3_file *id, const void *buf, int amt, sqlite3_int64 offset){
  int kind = ((unixFile*)id)->het_kind;
  long long start = het_clock(CLOCK_MONOTONIC);
  int rc = het_unix_write(id, buf, amt, offset);
  int saved = errno;
  long long ns = het_clock(CLOCK_MONOTONIC) - start;
  HetWrites *target = kind == SQLITE_OPEN_WAL ? &het_wal :
                      kind == SQLITE_OPEN_MAIN_DB ? &het_db :
                      kind == SQLITE_OPEN_SUBJOURNAL ? &het_stmt : 0;
  if(target){
    target->ns += ns;
    target->bytes += amt;
    target->calls++;
    if(het_spill && target == &het_wal){
      het_spilled.ns += ns;
      het_spilled.bytes += amt;
    }
  }
  errno = saved;
  return rc;
}
static int het_unix_write(""")
    frames = "    rc = walFrames(pWal, szPage, pList, nTruncate, isCommit, sync_flags);"
    replace(frames, "    het_spill = !isCommit;\n" + frames + "\n    het_spill = 0;")
    replace("  rc = full_fsync(pFile->h, isFullsync, isDataOnly);", r"""
  long long start = het_clock(CLOCK_MONOTONIC);
  rc = full_fsync(pFile->h, isFullsync, isDataOnly);
  int saved = errno;
  long long ns = het_clock(CLOCK_MONOTONIC) - start;
  fprintf(stderr, "vfs %lld %d %lld %lld %lld %lld %lld %lld %lld %lld %lld %lld\n",
          het_clock(CLOCK_REALTIME), pFile->het_kind == SQLITE_OPEN_WAL, ns,
          het_wal.ns, het_db.ns, het_stmt.ns, het_spilled.ns,
          het_wal.bytes, het_db.bytes, het_stmt.bytes, het_spilled.bytes,
          het_wal.calls + het_db.calls + het_stmt.calls);
  het_wal = het_db = het_stmt = het_spilled = (HetWrites){0};
  errno = saved;""")
    source.write_text(code)


def build(work):
    version = subprocess.check_output(["rustc", "-vV"], text=True)
    host = next(line.split()[1] for line in version.splitlines() if line.startswith("host:"))
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--offline", "--format-version", "1",
         "--filter-platform", host], cwd=ROOT))
    sqlite, = [Path(p["manifest_path"]).parent for p in metadata["packages"]
               if p["name"] == "libsqlite3-sys"]
    shutil.copytree(sqlite, work / "sqlite")
    instrument(work / "sqlite/sqlite3/sqlite3.c")
    for folder in ("src", "examples"):
        shutil.copytree(ROOT / folder, work / folder)
    for name in ("Cargo.toml", "Cargo.lock"):
        shutil.copyfile(ROOT / name, work / name)
    with (work / "Cargo.toml").open("a") as manifest:
        manifest.write('\n[patch.crates-io]\nlibsqlite3-sys = { path = "sqlite" }\n')
    subprocess.run(["cargo", "build", "--offline", "--release", "--features", "write-timing",
                    "--example", "write_bench", "--target-dir", "target"], cwd=work, check=True)
    return work / "target/release/examples/write_bench"


def report(output, trace):
    # One worker, FULL synchronization. Each xWrite belongs to the next
    # full_fsync on that worker. Match only measured commits, excluding DDL.
    events = [list(map(int, line.split()[1:])) for line in trace.splitlines()
              if line.startswith("vfs ")]
    ends = [row[0] for row in events]
    if ends != sorted(ends):
        raise RuntimeError("system clock moved backwards")
    groups = defaultdict(list)
    for line in output.splitlines():
        if not line.startswith("sample "):
            print(line)
            continue
        _, name, start, total, *_ = line.split()
        start, total = int(start), int(total)
        batch = events[bisect_left(ends, start):bisect_left(ends, start + total)]
        if not any(row[1] for row in batch):
            raise RuntimeError("missing WAL sync, check the bundled SQLite build and system clock")
        wal = [row for row in batch if row[1]]
        db = [row for row in batch if not row[1]]
        groups[name].append(dict(
            total=total, db_sync_batch=bool(db),
            wal_bytes=sum(row[7] for row in batch), db_bytes=sum(row[8] for row in batch),
            stmt_bytes=sum(row[9] for row in batch), spill_bytes=sum(row[10] for row in batch),
            write_calls=sum(row[11] for row in batch),
            wal_sync=sum(row[2] for row in wal), db_sync=sum(row[2] for row in db),
            all_sync=sum(row[2] for row in batch),
            file_write=sum(sum(row[3:6]) for row in batch), spill_write=sum(row[6] for row in batch),
            wal_write=sum(row[3] for row in batch), db_write=sum(row[4] for row in batch),
            stmt_write=sum(row[5] for row in batch)))

    for name, rows in groups.items():
        rows.sort(key=lambda row: row["total"], reverse=True)
        summary = " ".join(f"{key}_per_batch={mean(r[key] for r in rows):.1f}"
                           for key in ("wal_bytes", "db_bytes", "stmt_bytes", "write_calls", "spill_bytes"))
        print(f"{name} db_sync_batches={sum(row['db_sync_batch'] for row in rows)} "
              f"spill_batches={sum(row['spill_bytes'] > 0 for row in rows)} {summary}")
        for stage in ("file_write", "wal_write", "db_write", "stmt_write", "spill_write",
                      "wal_sync", "db_sync", "all_sync"):
            values = [row[stage] / 1e6 for row in rows]
            slow = mean(values[:math.ceil(len(values) / 100)])
            values.sort()
            ps = " ".join(f"p{p}_ms={values[math.ceil(len(values)*p/100)-1]:.4f}"
                          for p in (50, 95, 99))
            at_cut = rows[len(rows) // 100][stage] / 1e6
            print(f"{name} stage={stage} {ps} slowest_1pct_mean_ms={slow:.4f} "
                  f"at_total_p99_ms={at_cut:.4f}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runs", type=int, default=300)
    parser.add_argument("--rounds", type=int, default=1)
    parser.add_argument("--compare-cache", action="store_true",
                        help="compare 2000 vs 4096 KiB at a fixed 4096-page WAL threshold")
    args = parser.parse_args()
    if not 1 <= args.runs <= 10000 or args.rounds < 1:
        parser.error("expected 1..10000 runs and at least one round")
    with tempfile.TemporaryDirectory() as work:
        binary = build(Path(work))
        settings = [(4096, 2000), (4096, 4096)] if args.compare_cache else [(1000, 4096), (4096, 4096)]
        for i in range(args.rounds):
            for pages, cache in (settings if i % 2 == 0 else settings[::-1]):
                with tempfile.TemporaryDirectory(dir=work) as tmp:
                    print(f"round={i+1} pages={pages} cache_kib={cache}", flush=True)
                    result = subprocess.run(
                        [binary, "sqlite-wal", Path(tmp) / "bench.sqlite", "profile", str(args.runs)],
                        env={**os.environ, "HET_BENCH_SAMPLES": "1",
                             "HET_BENCH_WAL_PAGES": str(pages), "HET_BENCH_CACHE_KIB": str(cache)},
                        text=True, capture_output=True)
                    if result.returncode:
                        raise RuntimeError(result.stderr[-1000:])
                    report(result.stdout, result.stderr)


if __name__ == "__main__":
    main()
