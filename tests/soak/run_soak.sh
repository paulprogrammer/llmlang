#!/usr/bin/env bash
# Sustained keep-alive HTTP + SQLite + panic-unwind soak test with RSS drift check
# and graceful SIGTERM drain verification.
# Configure with SOAK_WARMUP (3000), SOAK_REQUESTS (6000), SOAK_CONCURRENCY (8),
# SOAK_DURATION_S (0 = count-based; >0 = time-bounded multi-second/hour soak),
# SOAK_MAX_RSS_PCT (10).

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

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

PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
BIN="$TMP_DIR/soak_server"
LOG="$TMP_DIR/server.log"

./llm-clang tests/soak/soak_server.llm -I lib -o "$BIN" >/dev/null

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
import http.client
import json
import os
import sys
import threading
import time

port = int(sys.argv[1])
pid = int(sys.argv[2])

warmup = int(os.environ.get("SOAK_WARMUP", "3000"))
requests_target = int(os.environ.get("SOAK_REQUESTS", "6000"))
concurrency = int(os.environ.get("SOAK_CONCURRENCY", "8"))
duration_s = float(os.environ.get("SOAK_DURATION_S", "0"))
max_rss_pct = float(os.environ.get("SOAK_MAX_RSS_PCT", "10"))


def read_rss_kb(p: int) -> int | None:
    status_path = f"/proc/{p}/status"
    if os.path.exists(status_path):
        with open(status_path) as f:
            for line in f:
                if line.startswith("VmRSS:"):
                    return int(line.split()[1])
    return None


def run_batch(count: int, deadline: float | None = None):
    lock = threading.Lock()
    state = {"done": 0, "errors": []}

    def worker(tid: int):
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
        local_idx = 0
        try:
            while True:
                if deadline is not None:
                    if time.monotonic() >= deadline:
                        break
                else:
                    with lock:
                        if state["done"] >= count:
                            break
                        state["done"] += 1
                step = local_idx % 10
                local_idx += 1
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
                except Exception as exc:
                    conn.close()
                    with lock:
                        if len(state["errors"]) < 10:
                            state["errors"].append(f"tid={tid}: {exc}")
                    break
        finally:
            conn.close()

    threads = [threading.Thread(target=worker, args=(i,)) for i in range(concurrency)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    if state["errors"]:
        raise AssertionError("; ".join(state["errors"]))
    return state["done"]


run_batch(warmup)
warm_rss = read_rss_kb(pid)

t0 = time.monotonic()
if duration_s > 0:
    run_batch(0, deadline=t0 + duration_s)
else:
    run_batch(requests_target)
elapsed = time.monotonic() - t0
after_rss = read_rss_kb(pid)

if warm_rss is not None and after_rss is not None and "ASAN_OPTIONS" not in os.environ:
    limit = warm_rss * (1.0 + max_rss_pct / 100.0)
    if after_rss > limit:
        raise AssertionError(
            f"RSS grew from {warm_rss} kB to {after_rss} kB (> +{max_rss_pct}%)"
        )

print(
    f"[PASS] soak ({requests_target if duration_s <= 0 else 'timed'} mixed requests, "
    f"concurrency={concurrency}, {elapsed:.2f}s, "
    f"RSS {warm_rss}->{after_rss} kB)"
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
