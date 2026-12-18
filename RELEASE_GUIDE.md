# llmlang Versioning & Release Guide

## 1. Versioning Strategy: SemVer
`llmlang` follows [Semantic Versioning 2.0.0](https://semver.org/).

- **MAJOR** version for incompatible API changes (e.g., changing AST structure or core tokens).
- **MINOR** version for adding functionality in a backwards-compatible manner (e.g., new operators, new MCP tools).
- **PATCH** version for backwards-compatible bug fixes.

Current Version: **v0.6.0**

## 2. Release Process

The release process is automated via GitHub Actions (`.github/workflows/release.yml`).

### Step 1: Update Version & Changelog
1. Update the `version` field in `Cargo.toml` (and sync `Cargo.lock`).
2. Promote the unreleased notes in `CHANGELOG.md` under `## [X.Y.Z] - YYYY-MM-DD`, and update version banners in `README.md` and `RELEASE_GUIDE.md`.
3. Run the full verification suite locally (`cargo test`, `cargo test --manifest-path lib/Cargo.toml --workspace`, `./llm-test`, and `python3 tests/run_semantic_patch.py`).

### Step 2: Tag the Release
Create and push an annotated (or GPG-signed) git tag following the `vX.Y.Z` format:

```bash
git tag -s v0.6.0 -m "Release v0.6.0"
git push origin v0.6.0
```

### Step 3: Automated Assets
The GitHub Action triggers on the `v*` tag across four targets (`linux-x86_64`, `linux-arm64`, `macos-arm64`, `alpine-x86_64`) and:
1. Builds `llmlang` (with `target-aarch64` on macOS, `target-x86` + `target-aarch64` on Linux/Alpine).
2. Builds `llm-mcp` with `--no-default-features` (~1 MB, no LLVM dependency).
3. Runs `cargo test --release` and `./llm-test` (with `LLM_TEST_TIME_SCALE=3`).
4. Packages `llmlang`, `llm-mcp`, and `llm-clang` into `llmlang-<platform>.tar.gz`.
5. Publishes the GitHub Release with generated release notes and attaches all tarballs.

## 3. Package Management Integration
Binary releases on GitHub are the primary distribution method for `llm-pkg`. When a project references a `# Git` dependency, it will prioritize fetching these release assets.
