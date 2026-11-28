<!-- fta design docs. Section numbers (§N.M) are global across docs/design/. Start with docs/design/README.md. -->

## 7. Modular, extensible framework
**Design principle: a small core (microkernel) with everything else behind versioned extension points.** ftad's core is only:
- the cluster (Raft, leases, epochs);
- the plugin host and supervisor;
- the message bus;
- the order-manager state machine and the non-bypassable risk kernel;
- auth and audit.

Providers, brokers, indicators, models, storage, notifiers, gates, placement policies and even CLI/MCP commands are **extensions**, and the first-party ones use the **same interfaces** third parties do.

### 7.1 Three plugin tiers (one interface, choose the isolation)
| Tier | Form | Isolation | Best for | Distributed how |
|---|---|---|---|---|
| **Built-in** | Rust crate implementing an SPI trait, linked in by Cargo feature and registered via `inventory` | none (in-process) | core, hot paths, first-party defaults | compiled into ftad |
| **WASM component** | wasmtime component against a **WIT** interface (`wit/fta-ext-*.wit`) | memory-safe sandbox, fuel/time limits, no I/O unless granted, **deterministic** | pure functions: indicators, risk rules, fill/fee/slippage models, gate checks, placement scoring, report generators | signed artifact in the registry, hot-loadable |
| **Process plugin** | a separate binary speaking a **protobuf plugin protocol** over UDS (`proto/fta/ext/<point>/v1`), in the style of HashiCorp go-plugin / Terraform providers | the same systemd sandbox as agents, **plus a declared network allow-list** | anything doing I/O: data providers, broker connectors, notifiers, auth (OIDC), custom storage | **published, versioned, signed and network-distributed like agents** (`fta plugin publish`), supervised, failed over and load-balanced through `fta-svc` like any server service |

- One SPI, three adapters: each extension point is defined **once** as a protobuf/WIT contract, and `fta-spi` generates the Rust trait for built-ins plus host adapters for the WASM and process tiers. The core calls the trait and never knows which tier it is talking to.
- Process plugins reuse the agent machinery: registry, signing, supervisor, sandbox, failover and load balancing. **Broker gateways and feed ingest are therefore just plugins**, which is why they scale out (§2.2).

### 7.2 Extension points (each versioned, each with a conformance suite)
| Extension point | ID | Tiers | Notes |
|---|---|---|---|
| Market-data provider (historical + live) | `fta.ext.provider.v1` | built-in, process | normalizes to the canonical model; declares instruments, kinds, rate limits |
| Broker connector (gateway) | `fta.ext.broker.v1` | built-in, process | stateless; declares `idempotent_submit`, order types, TIFs and key-permission check |
| Indicator / feature | `fta.ext.indicator.v1` | built-in, wasm | batch + incremental; must pass the equality test |
| Pre-trade risk rule | `fta.ext.risk.v1` | built-in, wasm | **restrict-only**: may approve, reduce or reject, never enlarge. The host enforces this, and the kernel always runs last |
| Exec algorithm | `fta.ext.algo.v1` | built-in, process | child-order scheduling (TWAP, VWAP, POV, etc.) |
| Simulation models (fill, fee, slippage, latency, queue) | `fta.ext.simmodel.v1` | built-in, wasm | must be deterministic |
| Promotion-gate check | `fta.ext.gate.v1` | built-in, wasm | custom metrics and thresholds; can only add requirements, never remove the built-in ones |
| Placement policy | `fta.ext.placement.v1` | built-in, wasm | scores candidate servers; hard constraints (lease, architecture, resources) are applied first |
| Storage: lake / blob / cache | `fta.ext.storage.*.v1` | built-in | Delta-on-fs / S3; fs / S3 blobs; SurrealDB ≥ 4.0 cache and state store |
| Secret backend | `fta.ext.secrets.v1` | built-in, process | age file, OS keyring, Vault |
| Auth / identity provider | `fta.ext.auth.v1` | built-in, process | local, OIDC, hardware keys |
| Elastic compute | `fta.ext.compute.v1` | process | starts and stops ephemeral research-plane `worker` nodes (AWS, GCP, Hetzner, …) for bursts (§15.5); never trading |
| Notifier | `fta.ext.notify.v1` | built-in, process, wasm | email, webhook, Slack, Telegram |
| Event hook | `fta.ext.hook.v1` | process, wasm | subscribe to bus events (fills, failovers, gate results); **observe only** |
| Ops / commands | `fta.ext.ops.v1` | process | a plugin declares new ops in its manifest; ftad registers them and the **CLI and MCP discover them dynamically** (`fta <plugin> <op>`, MCP tool `<plugin>_<op>`), with the same auth, audit and human-only flags |
| Transport | `fta-net::Transport` | built-in | QUIC+mTLS, sim, libp2p |
| Agent-side: strategies, LEAN-style models, DAG nodes | `fta:agent/*` (SDK traits, WIT for wasm nodes) | SDK, wasm | composable inside agents |

### 7.3 Plugin manifest, capabilities and lifecycle
```toml
# plugin.toml
name = "acme-broker"   version = "0.3.1"   kind = "process"      # builtin | wasm | process
implements = ["fta.ext.broker.v1"]
[capabilities]
network = ["api.acme.com:443"]          # process tier only; default none
secrets = ["broker/acme/*"]             # which secrets it may read
ops     = ["acme.margin_report"]        # contributed CLI/MCP ops
[resources]  cpu = 0.5  memory = "128MiB"
[placement]  servers = "gateway-capable"  replicas = 2
```
- **Capabilities are deny-by-default** and granted per installation (`fta plugin install acme-broker@0.3.1 --grant network,secrets`). Secret or network grants on live accounts are **human-only**.
- **Lifecycle**: `fta plugin new --kind broker|provider|indicator|risk|...` (templates for every tier), `plugin dev`, `plugin conformance`, `plugin publish`, `plugin install|enable|disable|upgrade|rollback`, and `plugin ls|logs`. AI developers can author plugins too (§6.5), with the same review rule before anything touches live.
- **Hot swap**: WASM plugins reload without a restart. Process plugins roll over with drain → start → switch, like agent upgrades. A failing plugin trips a circuit breaker and is disabled; the core keeps running.

### 7.4 Composition and configuration
- **Declarative wiring**: `fta apply cluster.toml` declares providers, brokers, risk rules, sim models, gates and notifiers per cluster, server or account. The result is stored in Raft, and controllers reconcile it.
  ```toml
  [[provider]]  use = "binance@1"            servers = "ingest"
  [[broker]]    use = "acme-broker@0.3"      accounts = ["acme-live"]
  [[risk]]      use = "wasm:max-sector-exposure@1.0"  accounts = ["*"]  params = { max_pct = 25 }
  [[gate]]      use = "wasm:min-sortino@1.0" stage = "live"  params = { min = 1.2 }
  ```
- **Ordering is explicit**: risk rules run in a declared order, the kernel always runs last, and each rule's decision is audited.

### 7.5 Stability and compatibility
- **Public, semver-stable surface**: the `fta-spi` crate (traits + types), the `fta-agent` SDK, `proto/fta/{host,api,ext}/v1`, and the `wit/` interfaces. **Everything else is internal** and may change.
- Each extension point negotiates its version at load time; a host supports `vN` and `vN-1`. `buf breaking` and a WIT compatibility check run in CI.
- **Licensing (ADR-0002)**: `fta-spi`, `fta-core`, `fta-proto`, `fta-ta`, `fta-agent`, `proto/` and `wit/` are **MIT**, so plugins and agents can stay proprietary. The core is AGPL-3.0-or-later.
- **Dependency rule**: an out-of-tree plugin must build against `fta-spi` (plus `fta-core` types) only. CI builds the example plugins in a separate workspace to prove this.
- **Conformance suites** per extension point (`fta plugin conformance`) are required to publish. First-party plugins run the same suites.
