# AGENTS.md

Cross-agent guidance for Haruki Event Tracker. This file is the single source of truth for any AI coding agent (Codex, Cursor, Copilot, Claude Code, etc.) working in this repository; `CLAUDE.md` imports this file and `.github/copilot-instructions.md` points here.

## What this is

Haruki Event Tracker scrapes ranking data from the Haruki Sekai API for *Project Sekai* (プロジェクトセカイ), persists it to a per-server SQL database, and exposes query APIs (cloud/bot leaderboard queries, public web leaderboard APIs, WebSocket realtime updates, heartbeat status) for downstream clients such as HarukiBot and the public website.

## Project state

- Active branch: `main`. The Rust port replaced the Go version on 2026-04-28; `REWRITE_PLAN.md` is the frozen record of that rewrite, including the Go behaviour that is intentionally not ported.
- The project is now on the v4 line (`Cargo.toml` carries the latest released version, currently `4.5.2`; bump it before tagging). v3 added the `/api/v2/{cloud,web}` route surface, a two-tier API cache, WebSocket realtime push, UID anonymization for public web APIs, private (raw-UID) endpoints behind Toolbox ownership checks, and OpenDAL-backed config/master-data locations. v4 added the cluster roles (`CLUSTER_PLAN.md` is the design record). Web API surface details: `WEB_API_CAPABILITIES.md`. Design notes: `docs/ws-vs-http-leaderboards.md` (versioned HTTP parts + realtime pushes), `docs/vacuum-finished-events.md`.
- No `tests/` integration suite. `cargo test --lib` runs ~300 unit tests in `#[cfg(test)]` modules; Redis-backed tests skip themselves unless `HARUKI_COVERAGE_REDIS_URL` is set (CI sets it), and the PostgreSQL ones are `#[ignore]`d — run them with `HET_TEST_PG_URL=postgres://... cargo test --lib -- --ignored`. HTTP/DB behaviour is otherwise validated against staging. `examples/perf_bench.rs` and `examples/trace_columns_bench.rs` are benchmark-style example targets; `tools/bench-rank-edges.sh` benchmarks the rank-edge queries. Run `cargo test --lib architecture::` for module boundaries. For write benchmarks, use `cargo run --release --example write_bench -- sqlite <new-file>`, `sqlite-wal <new-file>` or `postgres` with `HET_BENCH_PG_URL` pointing to a disposable database. The example leaves its tables for inspection. Append `bulk 300` for batch latency or `indexes 48` for WAL per row on sqlite-wal or isolated PostgreSQL. For stage timings use `--features write-timing` with `profile 300` on SQLite or PostgreSQL 18+ with WAL I/O timing enabled. Use `profile-small 1200` for 112-row flushes. See [write costs and benchmarks](docs/write-performance.md), [tail latency](docs/write-tail-latency.md), [SQLite file I/O and PostgreSQL WAL sync](docs/write-io.md) and [SQLite WAL checkpoints](docs/write-checkpoint.md). `sqlite-wal` runs checkpoint between flushes as the tracker does; set `HET_BENCH_WAL_PAGES` to time commit-time checkpoints instead. With a dedicated Redis, `HET_BENCH_REDIS_URL=redis://127.0.0.1:6379 cargo run --release --example cache_bench` measures warm L1 reads on the real cache.

## Build & run

- MSRV: Rust 1.88 (edition 2024).
- Build: `cargo build --release --bin haruki-event-tracker`. The release profile already sets `lto = "thin"`, `codegen-units = 1`, `strip = true`, `opt-level = 3`; the global allocator is mimalloc (`main.rs`).
- Test: `cargo test --lib`.
- Lint: `cargo clippy --all-targets -- -D warnings` — keep clippy clean before committing (CI also runs `cargo fmt --check`).
- Run locally: reads `haruki-tracker-configs.yaml` from the working directory (override with `--config <uri>` or `HARUKI_CONFIG_URI`; config location and `master_data_dir` go through `storage.rs` (OpenDAL), so `file://`/`http(s)://`/`s3://` URIs work). Tracker daemons require Redis. API-only mode skips the tracker Redis connection, Sekai API client and scheduler. Standalone and reader roles also require Redis when `api_cache.enabled` is true. A writer skips the API cache pool.
- Operator subcommands (same binary): `repair-time-ids`, `create-covering-indexes`, `vacuum-finished-events` (see "Per-server DBs" in [docs/architecture.md](docs/architecture.md); usage strings in `main.rs`).
- Docker: `docker build -t haruki-event-tracker .` (multi-stage: cargo-chef `lukemathwalker/cargo-chef:<ver>-rust-1.100.0-alpine` cooks the dependencies in their own cached layer, then an `alpine:3.25` runtime, non-root user, `WORKDIR /app`, `EXPOSE 8080`, ~29 MB; Dependabot bumps the builder tag). Mount the config file into `/app`. The version comes from `Cargo.toml`; there is no version build arg.
- Kubernetes: plain manifests under `deploy/kubernetes/` (`base` at one replica, `overlays/api-only` for API-only replicas; see its README). Do not scale tracker-enabled pods above one replica — use the cluster roles instead.
- Local Kubernetes smoke test: `scripts/smoke_k8s_orbstack.sh` (OrbStack; builds the image, runs API-only mode against a temp PostgreSQL, checks `/livez` + `/readyz`).
- `scripts/diff_go_vs_rust.sh` is the historical Go-vs-Rust parity sweep from the cutover; it targets the Go-era routes and is no longer useful against current builds.

## Configuration

`haruki-tracker-configs.example.yaml` is the commented template (Chinese comments). Top-level sections (`src/config.rs`): `redis`, `api_cache` (TTLs, pool, precompression), `api_query` (trace concurrency limits), `privacy.uid_anonymization.{enabled, salt}`, `toolbox` (private-lookup backend), `backend` (listen/TLS, log files, trusted proxies, `access_log_sample_rate`, `access_log_slow_threshold_ms`), `realtime` (push/online intervals, WS ping/idle), `cluster` (`role`, `token`, `writer_url`, `replica_wait_ms`, reconnect/ping), `cloud_api.tokens`, `sekai_api`, and `servers.<region>` (`enabled`, `master_data_dir`, `tracker`, and the DB settings under the Go-era YAML key `gorm_config`, deserialized into `ServerConfig.db`). Keep the example in sync when adding fields.

Gotcha: the example's `privacy.uid_anonymization.enabled` is `false` (the code default). With it off, every public web route that returns player data (everything except the `.../status` heartbeat routes and the authenticated `.../private/...` routes) answers 400 `web API requires privacy.uid_anonymization.enabled` and the `writer` role refuses to start. A config that serves the web group or runs as `writer` must set `enabled: true` with a non-empty, secret `salt` (empty salt with `enabled: true` is a startup error); the salt feeds the stored `unique_id`, so writer and readers must share it. `backend.access_log_sample_rate` (default `1.0`) samples only fast non-error requests; anything with status >= 400 or slower than `access_log_slow_threshold_ms` (default `1000`) is always logged.

## Architecture

`main.rs` → `app::build` wires the HTTP server, one database engine and one tracker daemon per server, the cluster role and the shutdown together. Shared modules live at the crate root. **Read the part of [docs/architecture.md](docs/architecture.md) that covers what you change, before you change it:**

| You change | Read |
|---|---|
| a route, `src/api/`, `src/realtime.rs`, `src/privacy.rs`, `src/storage.rs` | "HTTP" and "API-side services" |
| `src/db/`, a query, an index, a table | "Per-server DBs" |
| `src/tracker/`, how or when rows are written | "Tracker daemons" and "World Bloom specifics" |
| `src/cluster.rs`, `src/cluster/`, `/internal/*` | "Cluster roles" |
| `src/app.rs`, `src/shutdown.rs` | "Bootstrap & shutdown" |
| `src/model/`, `src/sekai_api/` | "Models" |

These hold everywhere:

- **`event_<id>_time_id.time_id` order == `timestamp` order.** Readers rely on it, so every new row gets `time_id = timestamp` (`db::entity::time_id::time_id_for_timestamp`), never the identity sequence.
- **Rollback trap:** never run a writer from before that rule against the same tables. Its rows get ids that are out of order or collide on the primary key, and readers return a stale "latest".
- Public player routes stay in the `require_web_privacy` group that HTTP and the WebSocket proxy share, so the anonymization policy runs before the cache lookup.
- `model` depends on nothing internal, while `db` and `tracker` depend on it. `cargo test --lib architecture::` checks the module boundaries.

## Conventions to follow when writing code

- **No `mod.rs`** — every module lives in `foo.rs` with optional siblings under `foo/`; `src/lib.rs` declares the top-level modules.
- **Comments are sparse** — only when the *why* is non-obvious (cross-language wire compat, lifetime workarounds, Go-version dead code intentionally skipped). Don't narrate.
- **Wire compatibility** with the Go version is load-bearing: Redis key suffixes, JSON field names, hex-encoded SHA-256 casing, `PlayerState/RankState` single-letter serde rename keys (`s` / `r` / `u`). Don't change without coordinating a hard cutover. The `api_cache:*` keyspace under the same `haruki:tracker:` prefix is Rust-only and versioned by epoch — evolve it via the epoch/control-key mechanism in `api::cache`, not by renaming ad hoc.
- **Server identifiers** are the lowercase `model::enums::SekaiServerRegion` strings (`jp` / `en` / `tw` / `kr` / `cn`) everywhere — routes, configs, table names, Redis keys, span fields.
- **Dynamic table inserts** must go through `sea-query` (`Query::insert_into(Alias::new(intern(...)))`); the SeaORM `ActiveModel` API doesn't work because Entity types carry a non-unit `table_name` field.
- **JSON** is sonic-rs everywhere (`sonic_rs::{from_str, from_slice, to_vec, to_string}`); `api::json::Json<T>` wraps it for handlers.
- **Privacy**: public web endpoints only accept/return the anonymized `unique_id` — never raw upstream UID or `twitterId` in web responses, logs, or cache keys. The two exceptions are explicit opt-ins by the caller (web `check-room?userId=`, `details/user/{id}?idType=uid`) and reveal only the queried player; raw-UID access for *other* players goes only through the private endpoints + Toolbox verification. Cloud handlers always use `PublicUserIdMode::Raw` via `ApiAudience::Cloud`; cloud trace cache keys hash the subject.
- **DSN form**: sqlx wants URL form (`mysql://user:pwd@host:port/db?charset=utf8mb4`). The Go-style `user:pwd@tcp(host:port)/db?...` is not accepted; `parseTime` and `loc` are GORM-only and must be dropped.
- **Errors** are typed per module with `thiserror`; don't add panics or `unwrap` outside tests and obviously infallible parsing.
- **TLS**: rustls 0.23 panics in `ServerConfig::builder()` when both the `ring` and `aws_lc_rs` providers are reachable in the dep graph (they are, transitively). `main` calls `rustls::crypto::aws_lc_rs::default_provider().install_default()` on the SSL branch — keep that line.
- **Logging** is `tracing` with the `HarukiFormat` formatter in `src/logger.rs`: `[YYYY-MM-DD HH:MM:SS.mmm][LEVEL][component] message`, where `component` is the first module after `haruki_event_tracker::` (`http` for `tower_http`, the first target segment for other crates). The formatter drops structured UID and Twitter ID fields. `target = "access"` goes to `backend.access_log_path` (or into `backend.main_log_file` when that is empty); everything else goes to `backend.main_log_file`; stdout gets everything. File sinks strip ANSI and are non-blocking and lossy under back-pressure (dropped lines are counted in the periodic stats).

## Git commits

All commit subjects must follow:

```text
[Type] Short description starting with capital letter
```

Allowed types:

| Type      | Usage                                                 |
|-----------|-------------------------------------------------------|
| `[Feat]`  | New feature or capability                             |
| `[Fix]`   | Bug fix                                               |
| `[Chore]` | Maintenance, refactoring, dependency or build changes |
| `[Docs]`  | Documentation-only changes                            |

Rules:

- Description starts with a capital letter.
- Use imperative mood: `Add ...`, not `Added ...`.
- No trailing period.
- Keep the subject at or below roughly 70 characters.
- **Agent attribution uses the standard Git `Co-authored-by:` trailer in the commit body, not a free-form `Agent:` line.** This makes GitHub render the co-author avatar on the commit page. The trailer must be on its own line, separated from the subject by a blank line, in the form `Co-authored-by: <Display Name> <email>`. Suggested values per agent:
  - Claude (any model): `Co-authored-by: Claude Fable 5 <noreply@anthropic.com>` (substitute the actual model, e.g. `Claude Opus 4.7`, `Claude Sonnet 4.6`)
  - Codex: `Co-authored-by: Codex <noreply@openai.com>`
  - Copilot: `Co-authored-by: Copilot <223556219+Copilot@users.noreply.github.com>`

Examples from this repo's history:

```text
[Feat] Add cloud native tracker runtime
[Fix] Address PR review feedback
[Chore] Update dependencies
[Docs] Mark cutover complete in REWRITE_PLAN
```

## GitHub Actions workflows

CI reuses the shared templates in
[`seiunx-dev/ci-templates`](https://github.com/seiunx-dev/ci-templates) at `@v1`.
The files in `.github/workflows` are thin callers:

- `ci.yml` (`CI`) runs on `main` pushes, pull requests targeting `main`, and manual
  dispatch: `rust-ci` (fmt, clippy `--all-targets -D warnings`, tests run once under
  `cargo llvm-cov` with a Redis service exposed as `HARUKI_COVERAGE_REDIS_URL`) →
  `sonar` (scans the uploaded coverage; skipped green on Dependabot/fork PRs), plus
  `docker` and `actionlint`.
- `docker` does not wait for the tests. PRs build only; on `main` it runs in parallel
  with `rust-ci` and pushes the immutable
  `ghcr.io/team-haruki/haruki-event-tracker:sha-<full sha>` and `:sha-<7 chars>` as soon
  as the build finishes. The `Docker tags` job (`docker-retag.yml`, after `CI OK`) then
  moves `:main` to that digest without rebuilding, so `:main` only follows commits whose
  `CI OK` passed and lags the `:sha-*` tags until then. The Dockerfile uses cargo-chef;
  the registry `:buildcache` keeps the cooked dependency layer.
- The aggregate job **`CI OK`** is the gate: `Docker tags` and the release gate wait on it, and it is meant to be the single required check. `main` has no branch protection at the moment, so GitHub does not enforce it — don't merge a PR while `CI OK` is red or pending.
- `release.yml` (`Release`): bump `version` in `Cargo.toml` in a PR → merge and wait for
  `CI OK` on `main` → push the tag `v<version>`. `release-gate` refuses a tag that
  differs from `Cargo.toml` and waits for `CI OK` on the tagged commit; then the
  binaries are built (tags only; `haruki-event-tracker-linux-x64.tar.gz`,
  `-macos-arm64.tar.gz`, `-windows-x64.zip`, binary at the archive root), the `main`
  image `:sha-<sha>` is promoted (re-tagged, not rebuilt) to `:<version>`,
  `:<major>.<minor>` and `:latest` (production pulls `:<version>`), and the GitHub
  Release is published with `SHA256SUMS-<tag>.txt`. Manual dispatch is a dry run: it
  builds the binaries and publishes nothing.

Workflow maintenance rules:

- Use the shared templates first. Add custom jobs or steps only when a template
  genuinely cannot meet the project's needs, keep them in the thin caller files, and
  add a comment explaining why.
- Template bugs and missing features are fixed upstream in `seiunx-dev/ci-templates`
  (new `v1.x.y` tag), not worked around here.
- Keep top-level `permissions: contents: read`; grant `packages: write` / `contents: write`
  only on the job that needs it.
- Do not suppress `githubactions:S7637` (full-SHA pins) in `sonar-project.properties`: the
  template's `sonar.yml` already ignores it for the `@v1` references.
- Third-party actions in caller-side custom steps are pinned to a full commit SHA with a
  `# vX.Y.Z` comment; Dependabot (`github-actions`) updates them and the template refs.

## Release notes

Release notes follow the org standard,
[`seiunx-dev/ci-templates/RELEASE_NOTES.md`](https://github.com/seiunx-dev/ci-templates/blob/main/RELEASE_NOTES.md).
Read it before writing or editing a release.

- Title every release with the tag only (for example `v4.2.0`) and write the notes in English.
- Publish a tag as a pre-release if and only if it has an `-alpha`, `-beta` or `-rc` suffix.
- Omit empty sections; a fix-only release has just the summary, **Fixed** and the
  **Full Changelog** link.
- End every item with its PR number `(#123)`, or the short commit SHA when there is no PR.
- After the `Release` workflow publishes a tag, rewrite its auto-generated notes to the
  standard with `gh release edit <tag> --notes-file <file>` (never pass `--latest` when
  editing an older release).
