# Release & Sustained Soak Runbook

This guide combines llmlang's SemVer release workflow and its pre-release multi-hour soak qualification procedures.

---

## Part 1 — Versioning & Release Process

`llmlang` follows [Semantic Versioning 2.0.0](https://semver.org/):
- **MAJOR** version for incompatible changes to frozen `1.x` contracts (see [STABILITY.md](../../STABILITY.md)).
- **MINOR** version for backwards-compatible additions (new operators, components, diagnostics `E031+`, or MCP tools).
- **PATCH** version for backwards-compatible bug fixes.

Current Version: **v1.0.0-rc.2**

### Step 1: Update Version & Changelog
1. Update the `version` field in `Cargo.toml` (and sync `Cargo.lock`).
2. Promote the unreleased notes in `CHANGELOG.md` under `## [X.Y.Z] - YYYY-MM-DD`, and update version banners in `README.md` and this file.
3. Run the full verification suite locally:
   ```bash
   cargo test --workspace
   cargo test --bin llm-mcp --no-default-features
   cargo test --manifest-path lib/Cargo.toml --workspace
   python3 tests/run_semantic_patch.py && git checkout -- tests/lang/patch_test.llm
   ./llm-test
   bash tests/harness/run_harness_tests.sh
   ```

### Step 2: Tag the Release
Create and push a GPG-signed tag following `vX.Y.Z`:

```bash
git tag -s v1.0.0-rc.2 -m "Release v1.0.0-rc.2"
git push origin v1.0.0-rc.2
```

### Step 3: Automated Release Assets
GitHub Actions (`.github/workflows/release.yml`) triggers on pushed `v*` tags (or manual `workflow_dispatch`) across `linux-x86_64`, `linux-arm64`, `macos-arm64`, and `alpine-x86_64`:
1. Builds `llmlang` (`target-aarch64` on macOS; `target-x86` + `target-aarch64` on Linux/Alpine).
2. Builds standalone `llm-mcp` with `--no-default-features` (~1 MB, no LLVM dependency).
3. Runs `cargo test --release` and `./llm-test` (`LLM_TEST_TIME_SCALE=3`).
4. Runs `scripts/package-release.sh` to assemble `llmlang`, `llm-mcp`, `llm-clang`, prebuilt static archives under `runtime/` (`libllm_rt.a`, `libllm_components.a`, `native-libs`, `manifest.txt`), public SDK header `prebuilt/driver-sdk/llmlang_driver.h`, and interfaces under `lib/`.
5. Verifies the bundle end-to-end with `tests/test_prebuilt_dist.sh` (read-only install, symlinked binaries, zero `cargo`/`rustc` on `PATH`), then archives `llmlang-<platform>.tar.gz` onto the GitHub Release.

---

## Part 2 — Sustained Multi-Hour Soak Qualification

Use [tests/soak/run_soak.sh](../../tests/soak/run_soak.sh) and [tests/soak/soak_server.llm](../../tests/soak/soak_server.llm) to qualify sustained keep-alive HTTP, SQLite writes/reads + JSON serialization, forced-unwind panic recovery (`/panic` -> HTTP `500`), and graceful `SIGTERM` carrier drain.

### 2.1 Pre-Flight Checklist
1. Build in release mode with toolchain environment exports:
   ```bash
   export LLVM_SYS_221_PREFIX=/usr/lib/llvm-22
   export PATH="/usr/lib/llvm-22/bin:$PATH"
   export PKG_CONFIG_PATH="$PWD/target/deps/libduckdb-2.0.1/lib/pkgconfig"
   cargo build --release
   ```
2. Ensure >= 512 MiB free under `${TMPDIR:-/tmp}` (`df -h /tmp`) and `ulimit -n` >= 4096.
3. Disable sleep/hibernation on workstations before starting an `overnight` run.
4. Run a dry-run first to verify compilation and resolved thresholds without generating load:
   ```bash
   bash tests/soak/run_soak.sh --profile overnight --dry-run
   ```

### 2.2 Workload Profiles & Environment Overrides

| Profile | Warmup | Load Window | Concurrency | CSV Interval | Max RSS Drift | Max FD Growth |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `quick` | 3,000 req | 6,000 requests | 8 | 5s | +10% | +16 |
| `medium` | 5,000 req | 1,800s (30 min) | 16 | 15s | +10% | +16 |
| `overnight` | 10,000 req | 28,800s (8 hrs) | 16 | 60s | +10% | +16 |

Overrides: `SOAK_PROFILE`, `SOAK_WARMUP`, `SOAK_REQUESTS`, `SOAK_DURATION_S`, `SOAK_CONCURRENCY`, `SOAK_MAX_RSS_PCT`, `SOAK_MAX_FD_GROWTH`, `SOAK_SAMPLE_INTERVAL_S`, `SOAK_REPORT_CSV` (`--csv <path>`), `SOAK_REPORT_JSON` (`--json <path>`).

### 2.3 Launch Commands

**Linux (`tmux` recommended for 8-hour runs):**
```bash
mkdir -p /tmp/llmlang-soak-out
tmux new -s llmlang-soak
bash tests/soak/run_soak.sh \
  --profile overnight \
  --csv /tmp/llmlang-soak-out/overnight.csv \
  --json /tmp/llmlang-soak-out/overnight.json \
  2>&1 | tee /tmp/llmlang-soak-out/overnight.log
```

**macOS:**
```bash
mkdir -p /tmp/llmlang-soak-out
caffeinate -i bash tests/soak/run_soak.sh \
  --profile medium \
  --csv /tmp/llmlang-soak-out/medium.csv \
  --json /tmp/llmlang-soak-out/medium.json \
  2>&1 | tee /tmp/llmlang-soak-out/medium.log
```

> **Platform telemetry note:** On Linux, `run_soak.sh` samples `/proc/<pid>/status` (`VmRSS`) and `/proc/<pid>/fd` automatically. On macOS (`/proc` absent), `rss_kb` and `open_fds` are emitted as empty/null in CSV/JSON while request/error counts, `p50`/`p95`/`p99` latencies, and `SIGTERM` drain remain enforced.

### 2.4 Pass/Fail Gates & Regression Triage
- **Acceptance gates:** `0` request errors, post-warmup RSS drift `<= +10%`, open FD growth `<= +16`, flat `p99_ms`, and `SIGTERM` clean exit `0` within `5s` (`soak-server stopped` in log).
- **Monitor CSV live:** `tail -f /tmp/llmlang-soak-out/overnight.csv` (`timestamp_s,requests,errors,rss_kb,open_fds,p50_ms,p95_ms,p99_ms`).
- **Triage:** RSS growth -> Valgrind (`tests/lang/leak/`) or `LLM_SANITIZE=1` repro against the leaking endpoint; FD growth -> `/proc/<pid>/fd` or `lsof -p <pid>`; tail latency creep -> `I str regex_cache_stats` & SQLite WAL size; shutdown hang -> thread backtrace (`gdb`/`lldb`) on carrier/worker shutdown.
