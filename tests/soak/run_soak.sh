#!/usr/bin/env bash
# Sustained keep-alive HTTP + SQLite + panic-unwind soak harness with RSS/FD
# drift checks, CSV/JSON telemetry reporting, and graceful SIGTERM drain
# verification.
#
# Usage:
#   tests/soak/run_soak.sh [--profile quick|medium|overnight] [--dry-run]
#                          [--csv <path>] [--json <path>] [-h|--help]
#
# Env overrides (take precedence over --profile defaults):
#   SOAK_PROFILE, SOAK_WARMUP, SOAK_REQUESTS, SOAK_DURATION_S,
#   SOAK_CONCURRENCY, SOAK_MAX_RSS_PCT, SOAK_SAMPLE_INTERVAL_S,
#   SOAK_MAX_FD_GROWTH, SOAK_REPORT_CSV, SOAK_REPORT_JSON

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

PROFILE="${SOAK_PROFILE:-quick}"
DRY_RUN=0

usage() {
    cat <<'EOF'
Usage: tests/soak/run_soak.sh [OPTIONS]

Options:
  --profile <quick|medium|overnight>  Select preset workload profile (default: quick)
  --dry-run                           Verify prerequisites, compile soak_server.llm,
                                      print resolved config/thresholds, and exit 0
  --csv <path>                        Write periodic telemetry samples to CSV
  --json <path>                       Write final structured summary to JSON
  -h, --help                          Show this help message and exit
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --profile)
            [ $# -ge 2 ] || { echo "missing argument for --profile" >&2; exit 2; }
            PROFILE="$2"
            shift 2
            ;;
        --profile=*)
            PROFILE="${1#*=}"
            shift
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        --csv)
            [ $# -ge 2 ] || { echo "missing argument for --csv" >&2; exit 2; }
            export SOAK_REPORT_CSV="$2"
            shift 2
            ;;
        --csv=*)
            export SOAK_REPORT_CSV="${1#*=}"
            shift
            ;;
        --json)
            [ $# -ge 2 ] || { echo "missing argument for --json" >&2; exit 2; }
            export SOAK_REPORT_JSON="$2"
            shift 2
            ;;
        --json=*)
            export SOAK_REPORT_JSON="${1#*=}"
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

case "$PROFILE" in
    quick)
        DFLT_WARMUP=3000
        DFLT_REQUESTS=6000
        DFLT_DURATION_S=0
        DFLT_CONCURRENCY=8
        DFLT_MAX_RSS_PCT=10
        DFLT_SAMPLE_INTERVAL_S=5
        DFLT_MAX_FD_GROWTH=16
        ;;
    medium)
        DFLT_WARMUP=5000
        DFLT_REQUESTS=0
        DFLT_DURATION_S=1800
        DFLT_CONCURRENCY=16
        DFLT_MAX_RSS_PCT=10
        DFLT_SAMPLE_INTERVAL_S=15
        DFLT_MAX_FD_GROWTH=16
        ;;
    overnight)
        DFLT_WARMUP=10000
        DFLT_REQUESTS=0
        DFLT_DURATION_S=28800
        DFLT_CONCURRENCY=16
        DFLT_MAX_RSS_PCT=10
        DFLT_SAMPLE_INTERVAL_S=60
        DFLT_MAX_FD_GROWTH=16
        ;;
    *)
        echo "invalid soak profile '$PROFILE' (expected: quick, medium, overnight)" >&2
        exit 2
        ;;
esac

export SOAK_PROFILE="$PROFILE"
export SOAK_WARMUP="${SOAK_WARMUP:-$DFLT_WARMUP}"
export SOAK_REQUESTS="${SOAK_REQUESTS:-$DFLT_REQUESTS}"
export SOAK_DURATION_S="${SOAK_DURATION_S:-$DFLT_DURATION_S}"
export SOAK_CONCURRENCY="${SOAK_CONCURRENCY:-$DFLT_CONCURRENCY}"
export SOAK_MAX_RSS_PCT="${SOAK_MAX_RSS_PCT:-$DFLT_MAX_RSS_PCT}"
export SOAK_SAMPLE_INTERVAL_S="${SOAK_SAMPLE_INTERVAL_S:-$DFLT_SAMPLE_INTERVAL_S}"
export SOAK_MAX_FD_GROWTH="${SOAK_MAX_FD_GROWTH:-$DFLT_MAX_FD_GROWTH}"

command -v python3 >/dev/null 2>&1 || { echo "[FAIL] python3 is required" >&2; exit 1; }
[ -x "$ROOT/llm-clang" ] || { echo "[FAIL] ./llm-clang not found or not executable" >&2; exit 1; }
[ -f "$ROOT/tests/soak/soak_server.llm" ] || { echo "[FAIL] tests/soak/soak_server.llm missing" >&2; exit 1; }

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/llm-soak.XXXXXX")"
SRV_PID=""

cleanup() {
    if [ -n "$SRV_PID" ] && kill -0 "$SRV_PID" 2>/dev/null; then
        kill -TERM "$SRV_PID" 2>/dev/null || true
        wait "$SRV_PID" 2>/dev/null || true
    fi
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT

BIN="$TMP_DIR/soak_server"
LOG="$TMP_DIR/server.log"

./llm-clang tests/soak/soak_server.llm -I lib -o "$BIN" >/dev/null

if [ "$DRY_RUN" = "1" ]; then
    PROC_TELEM="unavailable (non-Linux; RSS/FD leak gates skipped)"
    if [ -r "/proc/$$/status" ] && [ -d "/proc/$$/fd" ]; then
        PROC_TELEM="/proc/<pid>/status (VmRSS) + /proc/<pid>/fd (open FD count)"
    fi
    echo "Soak dry-run configuration:"
    echo "  profile:           $SOAK_PROFILE"
    echo "  server binary:     compiled OK ($BIN)"
    echo "  warmup requests:   $SOAK_WARMUP"
    echo "  request count:     $SOAK_REQUESTS (0 = duration-bounded)"
    echo "  duration (s):      $SOAK_DURATION_S"
    echo "  concurrency:       $SOAK_CONCURRENCY"
    echo "  sample interval s: $SOAK_SAMPLE_INTERVAL_S"
    echo "  max RSS growth %:  +$SOAK_MAX_RSS_PCT%"
    echo "  max FD growth:     +$SOAK_MAX_FD_GROWTH"
    echo "  error budget:      0"
    echo "  SIGTERM drain max: 5s"
    echo "  telemetry:         $PROC_TELEM"
    echo "  csv report:        ${SOAK_REPORT_CSV:-<disabled>}"
    echo "  json report:       ${SOAK_REPORT_JSON:-<disabled>}"
    echo "[PASS] soak dry-run (profile=$SOAK_PROFILE)"
    exit 0
fi

PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"

SOAK_PORT="$PORT" SOAK_DB="$TMP_DIR/soak.db" "$BIN" >"$LOG" 2>&1 &
SRV_PID=$!

# Wait for readiness
READY=false
for _ in $(seq 1 60); do
    if python3 -c "import urllib.request, sys; r=urllib.request.urlopen('http://127.0.0.1:$PORT/health', timeout=1); sys.exit(0 if r.status == 200 else 1)" 2>/dev/null; then
        READY=true
        break
    fi
    sleep 0.1
done
if [ "$READY" != "true" ]; then
    echo "[FAIL] soak server failed to listen on port $PORT" >&2
    cat "$LOG" >&2 || true
    exit 1
fi

python3 - "$PORT" "$SRV_PID" <<'PY'
from collections import deque
import csv
import http.client
import json
import os
import sys
import threading
import time

port = int(sys.argv[1])
pid = int(sys.argv[2])

profile = os.environ.get("SOAK_PROFILE", "quick")
warmup = int(os.environ.get("SOAK_WARMUP", "3000"))
requests_target = int(os.environ.get("SOAK_REQUESTS", "6000"))
concurrency = int(os.environ.get("SOAK_CONCURRENCY", "8"))
duration_s = float(os.environ.get("SOAK_DURATION_S", "0"))
max_rss_pct = float(os.environ.get("SOAK_MAX_RSS_PCT", "10"))
sample_interval_s = float(os.environ.get("SOAK_SAMPLE_INTERVAL_S", "5"))
max_fd_growth = int(os.environ.get("SOAK_MAX_FD_GROWTH", "16"))
csv_path = os.environ.get("SOAK_REPORT_CSV", "").strip()
json_path = os.environ.get("SOAK_REPORT_JSON", "").strip()


def read_rss_kb(p: int) -> int | None:
    status_path = f"/proc/{p}/status"
    if os.path.exists(status_path):
        with open(status_path) as f:
            for line in f:
                if line.startswith("VmRSS:"):
                    return int(line.split()[1])
    return None


def read_open_fds(p: int) -> int | None:
    fd_dir = f"/proc/{p}/fd"
    if os.path.isdir(fd_dir):
        try:
            return len(os.listdir(fd_dir))
        except OSError:
            return None
    return None


def percentile_ms(samples: list[float], pct: float) -> float:
    if not samples:
        return 0.0
    ordered = sorted(samples)
    idx = int(round((pct / 100.0) * (len(ordered) - 1)))
    idx = max(0, min(len(ordered) - 1, idx))
    return round(ordered[idx], 3)


def make_tracker():
    return {
        "lock": threading.Lock(),
        "done": 0,
        "error_count": 0,
        "errors": [],
        "latencies_ms": deque(maxlen=4096),
    }


def run_batch(count: int, deadline: float | None = None, tracker=None, track_latency: bool = False):
    if tracker is None:
        tracker = make_tracker()
    lock = tracker["lock"]

    def worker(tid: int):
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
        local_idx = 0
        try:
            while True:
                if deadline is not None:
                    if time.monotonic() >= deadline:
                        break
                    with lock:
                        tracker["done"] += 1
                else:
                    with lock:
                        if tracker["done"] >= count:
                            break
                        tracker["done"] += 1
                step = local_idx % 10
                local_idx += 1
                t_req = time.monotonic()
                try:
                    if step in (0, 2, 4, 6, 8):
                        conn.request("GET", "/health")
                        resp = conn.getresponse()
                        body = resp.read()
                        if resp.status != 200 or body != b"ok":
                            raise RuntimeError(f"/health status={resp.status} body={body!r}")
                    elif step in (1, 5):
                        payload = json.dumps({"name": [f"w{tid}-{local_idx}"], "qty": [local_idx]})
                        conn.request(
                            "POST",
                            "/items",
                            body=payload,
                            headers={"Content-Type": "application/json"},
                        )
                        resp = conn.getresponse()
                        body = resp.read()
                        if resp.status != 200:
                            raise RuntimeError(f"POST /items status={resp.status} body={body!r}")
                    elif step in (3, 7):
                        conn.request("GET", "/items")
                        resp = conn.getresponse()
                        body = resp.read()
                        if resp.status != 200 or not body.startswith(b"["):
                            raise RuntimeError(f"GET /items status={resp.status} body={body!r}")
                    else:
                        conn.request("GET", "/panic")
                        resp = conn.getresponse()
                        _ = resp.read()
                        if resp.status != 500:
                            raise RuntimeError(f"/panic status={resp.status}")
                        conn.close()
                    if track_latency:
                        dt_ms = (time.monotonic() - t_req) * 1000.0
                        with lock:
                            tracker["latencies_ms"].append(dt_ms)
                except Exception as exc:
                    conn.close()
                    with lock:
                        tracker["error_count"] += 1
                        if len(tracker["errors"]) < 10:
                            tracker["errors"].append(f"tid={tid}: {exc}")
                    break
        finally:
            conn.close()

    threads = [threading.Thread(target=worker, args=(i,)) for i in range(concurrency)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    return tracker


def snapshot_metrics(tracker, t0: float):
    with tracker["lock"]:
        reqs = tracker["done"]
        errs = tracker["error_count"]
        lats = list(tracker["latencies_ms"])
    return (
        round(time.monotonic() - t0, 2),
        reqs,
        errs,
        read_rss_kb(pid),
        read_open_fds(pid),
        percentile_ms(lats, 50.0),
        percentile_ms(lats, 95.0),
        percentile_ms(lats, 99.0),
    )


warm_tracker = run_batch(warmup)
if warm_tracker["errors"]:
    raise AssertionError("; ".join(warm_tracker["errors"]))

warm_rss = read_rss_kb(pid)
warm_fds = read_open_fds(pid)

tracker = make_tracker()
stop_sampler = threading.Event()
t0 = time.monotonic()

csv_file = None
csv_writer = None
if csv_path:
    csv_parent = os.path.dirname(os.path.abspath(csv_path))
    if csv_parent:
        os.makedirs(csv_parent, exist_ok=True)
    csv_file = open(csv_path, "w", newline="")
    csv_writer = csv.writer(csv_file)
    csv_writer.writerow(
        ["timestamp_s", "requests", "errors", "rss_kb", "open_fds", "p50_ms", "p95_ms", "p99_ms"]
    )
    csv_writer.writerow([0.0, 0, 0, warm_rss, warm_fds, 0.0, 0.0, 0.0])
    csv_file.flush()


def sampler_loop():
    if csv_writer is None or csv_file is None:
        return
    interval = max(0.5, sample_interval_s)
    while not stop_sampler.wait(interval):
        row = snapshot_metrics(tracker, t0)
        csv_writer.writerow(list(row))
        csv_file.flush()


sampler_thread = threading.Thread(target=sampler_loop, daemon=True)
sampler_thread.start()

try:
    if duration_s > 0:
        run_batch(0, deadline=t0 + duration_s, tracker=tracker, track_latency=True)
    else:
        run_batch(requests_target, tracker=tracker, track_latency=True)
finally:
    stop_sampler.set()
    sampler_thread.join(timeout=5)
    elapsed = time.monotonic() - t0
    final_snap = snapshot_metrics(tracker, t0)
    if csv_writer is not None and csv_file is not None:
        csv_writer.writerow(list(final_snap))
        csv_file.flush()
        csv_file.close()

after_rss = read_rss_kb(pid)
after_fds = read_open_fds(pid)
rss_growth_pct = (
    round(((after_rss - warm_rss) / warm_rss) * 100.0, 2)
    if warm_rss and after_rss is not None
    else None
)

status = "PASS"
failures = list(tracker["errors"])

if not failures and "ASAN_OPTIONS" not in os.environ:
    if warm_rss is not None and after_rss is not None:
        limit = warm_rss * (1.0 + max_rss_pct / 100.0)
        if after_rss > limit:
            failures.append(
                f"RSS grew from {warm_rss} kB to {after_rss} kB (> +{max_rss_pct}%)"
            )
    if warm_fds is not None and after_fds is not None:
        if after_fds > warm_fds + max_fd_growth:
            failures.append(
                f"open FDs grew from {warm_fds} to {after_fds} (> +{max_fd_growth})"
            )

if failures:
    status = "FAIL"

summary = {
    "profile": profile,
    "status": status,
    "requests": tracker["done"],
    "errors": tracker["error_count"],
    "concurrency": concurrency,
    "elapsed_s": round(elapsed, 2),
    "warm_rss_kb": warm_rss,
    "after_rss_kb": after_rss,
    "rss_growth_pct": rss_growth_pct,
    "warm_fds": warm_fds,
    "after_fds": after_fds,
    "p50_ms": final_snap[5],
    "p95_ms": final_snap[6],
    "p99_ms": final_snap[7],
}

if json_path:
    json_parent = os.path.dirname(os.path.abspath(json_path))
    if json_parent:
        os.makedirs(json_parent, exist_ok=True)
    with open(json_path, "w") as jf:
        json.dump(summary, jf, indent=2)
        jf.write("\n")

if failures:
    raise AssertionError("; ".join(failures))

print(
    f"[PASS] soak (profile={profile}, requests={tracker['done']}, "
    f"concurrency={concurrency}, {elapsed:.2f}s, "
    f"RSS {warm_rss}->{after_rss} kB, FDs {warm_fds}->{after_fds}, "
    f"p99={summary['p99_ms']}ms)"
)
PY

kill -TERM "$SRV_PID"
WAIT_RC=0
for _ in $(seq 1 50); do
    if ! kill -0 "$SRV_PID" 2>/dev/null; then
        break
    fi
    sleep 0.1
done
if kill -0 "$SRV_PID" 2>/dev/null; then
    echo "[FAIL] soak server did not drain within 5s after SIGTERM" >&2
    exit 1
fi
wait "$SRV_PID" || WAIT_RC=$?
SRV_PID=""
if [ "$WAIT_RC" -ne 0 ]; then
    echo "[FAIL] soak server exited with $WAIT_RC on SIGTERM" >&2
    cat "$LOG" >&2 || true
    exit 1
fi
if ! grep -q "soak-server stopped" "$LOG"; then
    echo "[FAIL] soak server missing shutdown banner in log" >&2
    cat "$LOG" >&2 || true
    exit 1
fi
echo "[PASS] soak graceful SIGTERM drain"
