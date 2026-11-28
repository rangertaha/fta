# 0005. Dependency versions for the heavy stack (M0 spike)

- **Status**: Accepted
- **Date**: 2026-11-28

## Context
DataFusion, delta-rs, Arrow, SurrealDB, openraft, quinn and wasmtime each pin their own versions of shared crates (Arrow, DataFusion, object_store, rustls). Mismatches produce two copies of a crate whose types don't interoperate. The spike in `spikes/deps` builds and **runs** all of them in one binary:
1. delta-rs writes a Delta table.
2. DataFusion queries it with SQL.
3. SurrealDB runs embedded, in memory and on SurrealKV.
4. openraft validates a config.
5. quinn opens a QUIC endpoint.
6. wasmtime compiles and calls a WASM function.

## Decision
Pin these versions (resolved and verified 2026-11-28; all ran successfully):
| Crate | Version | Note |
|---|---|---|
| `deltalake` / `deltalake-core` | 1.1.2 / 1.1.5 | **sets the Arrow/DataFusion line**; `DeltaOps` is gone in 1.x (use `DeltaTable::try_from_url(..).write(..)`, `table_provider().await`, `update_datafusion_session`) |
| `datafusion` | **55.3** | not 56: delta-rs 1.1 is built on 55 |
| `arrow` / `parquet` | **59.3** | not 60, for the same reason |
| `surrealdb` | 4.0.1 | embedded, features `kv-surrealkv` + `kv-mem`; verifies the SurrealDB ≥ 4.0 requirement |
| `openraft` | 0.10.1 | |
| `quinn` / `rustls` | 0.11.12 / 0.23 | |
| `wasmtime` | 51.0.0 | **requires Rust ≥ 1.97**, so the toolchain is pinned to **1.99** (`rust-toolchain.toml`) |
| `tokio` | 1.54 | |

Findings:
- **Arrow/DataFusion alignment**: with DataFusion 56 + Arrow 60 next to delta-rs 1.1, the build pulled two copies of each. Aligning to delta-rs's versions removed them. **Upgrade rule: DataFusion and Arrow move only when delta-rs moves.**
- **`object_store`**: 0.13 (DataFusion/delta) and 0.14 (SurrealDB 4.0.1) both remain. This is **accepted**: the lake and the state store never exchange `object_store` types. It costs only compile time.
- **Build cost**: 819 crates, 114 duplicated (mostly small, transitive), **about 11 GB** of debug build output, and a 2.5 GB debug binary with debug info.

## Consequences
- The heavy crates are **feature-gated adapters in `fta-server`** (`lake`, `surreal`, `raft`, `quic`, `wasm`). Domain and SDK crates never depend on them (`cargo xtask layers` rule 4).
- The development profile should use `debug = "line-tables-only"` for dependencies, plus `mold`/`sccache` (§15.3), once these crates are wired in (M1–M3).
- The spike stays in `spikes/deps` (excluded from the workspace) as a **canary**: rerun it before any version bump of these crates.
