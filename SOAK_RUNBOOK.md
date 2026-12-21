# llmlang Sustained Soak Runbook

This runbook describes how to prepare, launch, monitor, and sign off multi-hour soak qualification runs using [tests/soak/run_soak.sh](./tests/soak/run_soak.sh) and [tests/soak/soak_server.llm](./tests/soak/soak_server.llm).

What the soak exercises continuously under HTTP keep-alive concurrency:
- Static and dynamic `rt` routing (`GET /health`, `GET /items`, `POST /items`, `GET /panic`).
- SQLite connection-backed writes (`INSERT`) and typed `Row` queries (`SELECT` + JSON serialization).
- Forced-unwind panic recovery inside request workers (`/panic` returning HTTP `500` without crashing or leaking frames).
- Graceful `SIGTERM` worker/service carrier drain at completion.

---

## 1. Pre-Flight Checklist

1. **Build in release mode** (and verify toolchain environment exports):
   ```bash
   export LLVM_SYS_221_PREFIX=/usr/lib/llvm-22
   export PATH="/usr/lib/llvm-22/bin:$PATH"
   export PKG_CONFIG_PATH="$PWD/target/deps/libduckdb-2.0.1/lib/pkgconfig"
   cargo build --release
   ```
2. **Disk & temp space**: Ensure at least 512 MiB free in `${TMPDIR:-/tmp}` for SQLite WAL/DB files and telemetry logs (`df -h /tmp`).
3. **File descriptor limit**: Verify open-file limit is well above worker concurrency:
   ```bash
   ulimit -n   # recommended >= 4096
   ```
4. **Power / sleep settings (laptops/workstations)**: Disable auto-sleep/hibernation or plug into AC power before starting an `overnight` run.
5. **Dry-run sanity check**: Validate compilation and resolved parameters before starting a multi-hour run:
   ```bash
   bash tests/soak/run_soak.sh --profile overnight --dry-run
   ```

---

## 2. Workload Profiles & Environment Overrides

| Profile | Warmup | Load Window | Concurrency | CSV Sample Interval | Default Max RSS Growth | Default Max FD Growth |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `quick` | 3,000 req | 6,000 requests (count-based) | 8 | 5s | +10% | +16 |
| `medium` | 5,000 req | 1,800s (30 minutes) | 16 | 15s | +10% | +16 |
| `overnight` | 10,000 req | 28,800s (8 hours) | 16 | 60s | +10% | +16 |

Every preset can be overridden individually via environment variables:
- `SOAK_PROFILE` (`quick` | `medium` | `overnight`)
- `SOAK_WARMUP`, `SOAK_REQUESTS`, `SOAK_DURATION_S` (`>0` switches load phase to time-bounded)
- `SOAK_CONCURRENCY`
- `SOAK_MAX_RSS_PCT` (post-warmup allowed RSS growth percentage)
- `SOAK_MAX_FD_GROWTH` (post-warmup allowed open FD growth on Linux `/proc`)
- `SOAK_SAMPLE_INTERVAL_S` (seconds between CSV telemetry snapshots)
- `SOAK_REPORT_CSV`, `SOAK_REPORT_JSON` (or CLI flags `--csv <path>`, `--json <path>`)

---

## 3. Launch Commands

### Linux (`tmux` recommended for 8-hour runs)

```bash
export LLVM_SYS_221_PREFIX=/usr/lib/llvm-22
export PATH="/usr/lib/llvm-22/bin:$PATH"
export PKG_CONFIG_PATH="$PWD/target/deps/libduckdb-2.0.1/lib/pkgconfig"

mkdir -p /tmp/llmlang-soak-out
tmux new -s llmlang-soak
bash tests/soak/run_soak.sh \
  --profile overnight \
  --csv /tmp/llmlang-soak-out/overnight.csv \
  --json /tmp/llmlang-soak-out/overnight.json \
  2>&1 | tee /tmp/llmlang-soak-out/overnight.log
```

Or headless with `nohup`:

```bash
nohup bash tests/soak/run_soak.sh \
  --profile overnight \
  --csv /tmp/llmlang-soak-out/overnight.csv \
  --json /tmp/llmlang-soak-out/overnight.json \
  >/tmp/llmlang-soak-out/overnight.log 2>&1 &
```

### macOS

```bash
mkdir -p /tmp/llmlang-soak-out
caffeinate -i bash tests/soak/run_soak.sh \
  --profile medium \
  --csv /tmp/llmlang-soak-out/medium.csv \
  --json /tmp/llmlang-soak-out/medium.json \
  2>&1 | tee /tmp/llmlang-soak-out/medium.log
```

> **Platform telemetry note:** On Linux, `run_soak.sh` reads `/proc/<pid>/status` (`VmRSS`) and `/proc/<pid>/fd` automatically for CSV rows and hard RSS/FD leak gates. On macOS (`/proc` absent), `rss_kb` and `open_fds` are recorded as empty/null in CSV/JSON while request counts, error gates, p50/p95/p99 latencies, and SIGTERM drain remain fully active; capture RSS externally with `ps -o rss= -p <pid>` if running a sign-off soak on macOS.

---

## 4. Pass / Fail Gates for 1.0 Sign-Off

A run passes only if **all** criteria hold:
1. **Zero request errors** (`errors == 0`): every `/health`, `POST /items`, `GET /items`, and `/panic` returns expected status (`200` / `500`) and payload framing.
2. **Bounded memory growth** (`after_rss_kb <= warm_rss_kb * (1 + SOAK_MAX_RSS_PCT/100)`): default `<= +10%` after the warmup steady state settles.
3. **Zero file descriptor leaks** (`after_fds <= warm_fds + SOAK_MAX_FD_GROWTH`): default `<= +16` open descriptors on Linux `/proc/<pid>/fd`.
4. **Tail latency stability**: `p99_ms` stays flat across CSV samples without monotonic creep.
5. **Clean shutdown**: server exits `0` within 5 seconds of `SIGTERM` and writes `soak-server stopped` to its log.

---

## 5. Live Monitoring & Regression Triage

Watch progress in real time:
```bash
tail -f /tmp/llmlang-soak-out/overnight.csv
```

CSV columns:
```
timestamp_s,requests,errors,rss_kb,open_fds,p50_ms,p95_ms,p99_ms
```

If a gate fails:
- **RSS growth > +10%**: Inspect CSV slope (stepwise jump vs steady linear ramp). Isolate which endpoint triggers growth (`/items` vs `/panic`) using a short `LLM_SANITIZE=1` run or Valgrind (`tests/lang/leak/` + `SOAK_REQUESTS=500`). Check SoA column drops, JSON unpack cleanup, and panic unwind drop tables.
- **Open FD growth > +16**: Inspect `/proc/<pid>/fd` via `ls -la /proc/<pid>/fd` (Linux) or `lsof -p <pid>` (macOS) to identify unclosed sockets, SQLite WAL descriptors, or spool files.
- **Non-zero request errors**: Inspect `TMPDIR/llm-soak.*/server.log` and correlate timestamps with `errors` delta in the CSV.
- **Latency (`p99_ms`) creep**: Check SQLite DB growth during long runs, per-thread regex cache eviction rate (`I str regex_cache_stats`), and system CPU throttling.
- **SIGTERM hang > 5s**: Capture thread backtraces (`gdb -p <pid> -batch -ex 'thread apply all bt'` or `lldb -p <pid>`) to verify whether a worker or service carrier blocked shutdown.
