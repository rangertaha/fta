<!-- fta design docs. Section numbers (§N.M) are global across docs/design/. Start with docs/design/README.md. -->

## 12. Borrowed from existing trading architectures
| Source | Idea | Where it is used here |
|---|---|---|
| **NautilusTrader** | One engine for backtest and live; separate Data, Exec and Risk engines with a Cache and MessageBus; `ts_event/ts_init`; nanosecond fixed-point types | §1 engines, §3.3 timestamps, same artifact in every mode |
| **QuantConnect LEAN** | `Universe → Alpha → Portfolio → Risk → Execution` framework; pluggable fill, fee, slippage and brokerage models | §3.4 optional SDK framework, §5 simulated-exchange models |
| **LMAX / Aeron Cluster / exchange sequencers** | A single-threaded deterministic state machine over a replicated input log; replay to recover | §2.4 order manager on the account WAL in Raft, §3.6 takeover by replay |
| **FIX protocol** | Session sequence numbers, resend with `PossDupFlag`, `ClOrdID` uniqueness, ExecutionReport lifecycle | §2.4 resends, `cl_ord_id`, §5 order lifecycle |
| **Broker drop-copy** | An independent copy of fills for reconciliation | §2.4 periodic reconcile, the paper → live gate |
| **Exchange market-data feeds** | A/B line arbitration, gap detection and snapshot recovery | §4 feed handlers, §2.2 feed hot standby |
| **SEC 15c3-5 / FIA best practices** | Pre-trade controls, kill switches, cancel-on-disconnect | §5 risk kernel and kill switches |
| **Freqtrade** | `lookahead-analysis`, `recursive-analysis`, dry-run before live, "protections" | §3.5 checks and gates |
| **López de Prado** | Purged CV with embargo, CPCV, deflated Sharpe, PBO, meta-labeling | §3.5 gates and train/test windows |
| **Zipline / Feast** | Point-in-time data, as-of joins, trading calendars, data bundles | §4 lake |
| **MLflow** | Model registry stages and lineage | §3.5 model stages, run manifests |
| **Kubernetes / Nomad** | Declarative desired state, reconcile controllers, drain, bin-packing with affinity | §1 controllers, §3.2 `fta apply` and placement |
| **Erlang/OTP** | Supervision trees, restart strategies and intensity limits | §3.2 supervisor |
| **Envoy / Finagle** | P2C least-loaded balancing, outlier ejection, deadlines, retry budgets | §2.2 `fta-svc` |
| **Exchange binary protocols (SBE, ITCH)** | Integer prices, interned symbols, delta and batch encoding | §2.5, applied in protobuf (SBE itself is not needed at this latency class) |
| **Apache Arrow Flight** | Columnar batches for bulk data transfer | §2.5 Arrow IPC for query results and datasets |
| **HashiCorp go-plugin / Terraform providers** | Out-of-process plugins over gRPC, versioned protocols, plugin registry | §7.1 process tier |
| **Envoy WASM filters / Extism** | Sandboxed, hot-loadable WASM extensions with host-granted capabilities | §7.1 WASM tier |
| **Kafka Connect / OpenTelemetry Collector** | Connector and component model (receivers → processors → exporters), declarative pipelines | §7.2 providers, hooks, §7.4 `cluster.toml` |
| **VS Code extension manifests** | Manifest "contributions" (commands, settings) discovered at runtime | §7.2 contributed ops in the CLI and MCP |
| **Microkernel architecture** | A minimal trusted core; everything else replaceable | §7 principle |
| **Blue/green and shadow deploys** (common in HFT shops) | Run a new version in shadow, compare, then cut over | §3.2 upgrades |
