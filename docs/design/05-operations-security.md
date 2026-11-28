<!-- fta design docs. Section numbers (§N.M) are global across docs/design/. Start with docs/design/README.md. -->

## 6. API, security, operations
### 6.1 API and clients
- One op definition (`fta-api`) generates the gRPC service, the CLI and the MCP tools. A CI parity test checks coverage, with the human-only ops (§3.5) as explicit exceptions.
- Clients connect over UDS locally and mTLS remotely. Roles: `viewer`, `operator`, `developer`, `trader`, `admin`, granted to **human or AI principals** (§6.5). Every op is audited, with its trace ID and principal.

### 6.1.1 Identity as implemented (M1b)
- **Socket peer check**: every call's Unix-socket peer uid (`SO_PEERCRED`) must equal the owner of the data directory. Other users are rejected before anything else, on top of the socket's 0600 permissions.
- **Bearer tokens**: a call carrying `authorization: Bearer <token>` (`FTA_TOKEN` in the CLI) acts as that token's principal. Tokens are 256-bit random values, shown once on `fta principal add`; only their SHA-256 is stored. Removing a principal revokes its tokens.
- **Local owner**: calls without a token act as the local owner, a human `admin` created on first start from `$USER`.
- **Authorization**: `fta_engine::auth` (pure rules, property-tested):
  - AI principals can't hold `admin`, need a human owner, and are denied human-only operations;
  - disabled principals are denied everything.
- **Audit**: `fta_engine::audit` is a **hash chain**. Every call, allowed, denied or failed, is appended. `fta audit verify` checks the chain, and **ftad refuses to start on a broken log**.
- **Storage**: SurrealDB 4.x embedded (SurrealKV) under `<data>/state`, through the `KvStore` port.
- **Second factor (M1c2)**: once a human enrolls TOTP (`fta auth totp enroll`, RFC 6238, any authenticator app), **every human-only operation needs a current code**, sent in the `x-fta-otp` header. The CLI prompts for it, or reads `FTA_OTP` in scripts.
  - Codes can't be replayed.
  - The TOTP seed is stored **inside the vault** (reserved path `fta/totp/<name>`, unreachable through the secret API), so a same-user process reading the data files can't derive codes.
  - While the vault is sealed, human-only operations wait for the unseal.
  - `vault unseal` needs no code, because it already requires shares or the passphrase.
  - **First enrollment requires the vault's unseal credentials** (threshold shares or the passphrase), so a same-user AI process can't enroll its own authenticator as the owner. Re-enrolling requires a current code.
- **Remaining limit**:
  - before the owner enrolls 2FA, a same-user process can act as the owner;
  - a same-user process could read `ftad`'s memory where ptrace is permitted.
  
  Mitigations: enroll right after `fta vault init`, and run `ftad` as a dedicated OS user (systemd units, M4c/M7).

### 6.6.1 The vault as implemented (M1c, single node)
- **Crypto** (`fta_engine::vault`, pure):
  - XChaCha20-Poly1305 envelope encryption, with a random DEK per version wrapped by the KEK;
  - associated data binds `path` and `version`, so ciphertexts can't be swapped between secrets;
  - Argon2id (64 MiB, t=3) for passphrase seals;
  - Shamir K-of-N over GF(2⁸), with checksummed share strings (`fta-share-…`) that catch typos.
- **Server** (`fta-server/src/vault.rs`):
  - it **always starts sealed**, and holds the KEK only in memory, in a zeroizing `Secret`;
  - a failed share combination starts the unseal over;
  - storage holds ciphertext only (`vault/meta`, `vault/secret/<path>`).
- **Access**:
  - values (`get`, `put`, `rm`), `init` and `unseal` are admin-only and **human-only**, so **AI principals can never read or write a value**;
  - operators may list metadata and seal;
  - every call is audited with path and version, never the value.
- **CLI**: `fta vault status|init|unseal|seal`, `fta secret put|get|ls|history|rm`. Values and passphrases come from a hidden prompt, `--stdin` or `--file`, **never argv**.
- **Later**:
  - TOTP step-up for human-only operations (M1c2);
  - KMS/TPM auto-unseal (M4c);
  - runtime leases to workloads and replication across nodes (M4/M5a);
  - external secret stores (M8).

### 6.1.2 Remote access as implemented (M1d)
- **`fta remote init`** (admin, human-only, vault unsealed) creates:
  - an ECDSA P-256 **CA**, whose key is stored **in the vault** (`fta/pki/ca-key`), so certificates can only be issued while unsealed;
  - a **server certificate** for the given names, written with its key to `<data>/tls/` (0600). The key is on disk on purpose: a rebooted, **sealed** server must still accept connections so it can be **unsealed remotely**.
- **`ftad --listen <addr>`** (or `FTA_LISTEN`) serves the same API over **mTLS**. Client certificates must chain to the cluster CA.
- **Remote identity**:
  - a remote caller is the principal registered for its certificate's **SHA-256 fingerprint**, looked up on every request, so **`fta remote revoke` is immediate**, with no CRLs;
  - over TCP there's no local-owner fallback and no tokens;
  - 2FA step-up and the AI rules apply unchanged.
- **Client**:
  - `fta remote issue <principal> --out bundle.json` (0600; it contains the private key);
  - `fta remote add <name> --addr host:port --bundle bundle.json` stores a profile in `~/.config/fta/remotes/<name>/` (0700/0600);
  - `fta --remote <name> …` (or `FTA_REMOTE`) runs any command against that server. `server start` is refused remotely.
- **Implementation notes**: rustls with the `ring` provider, installed explicitly because several providers are compiled in. Fingerprints use SHA-256 of the DER certificate.

### 6.5.1 MCP as implemented (M1e)
- **`fta mcp`**: an MCP server over stdio, speaking JSON-RPC 2.0 (`initialize`, `tools/list`, `tools/call`, `ping`; protocol revisions 2025-06-18, 2025-03-26 and 2024-11-05).
- **Tools are generated from the operation catalog**: every operation that is not human-only is a tool (`whoami`, `server_status`, `audit_list`, `secret_list`, …). **Human-only operations are never tools**; a parity test enforces both directions.
- **Identity**: tools call `ftad` with the agent's own credentials, so authorization and audit happen in `ftad` as for any client.
  - `fta mcp` **refuses to run as the local owner**: it needs `FTA_TOKEN` (an AI principal's token) or `--remote` (a certificate issued to an AI principal). `--as-owner` overrides this explicitly.
  - Denials come back as tool errors (`isError: true`), not protocol failures.
- **Results**: `structuredContent`, plus the same JSON as text. They're bounded: `audit_list` defaults to 20 entries (max 200), with a `next_before_seq` cursor.
- **Client configuration** (any MCP client):
  ```json
  { "mcpServers": { "fta": { "command": "fta", "args": ["mcp"], "env": { "FTA_TOKEN": "fta_…" } } } }
  ```
  Create the token with `fta principal add <agent> --kind ai --role developer --owner <you>`.

### 6.2 Observability (from M1)
- **OpenTelemetry traces** for agent → order manager → Raft → gateway → broker, and for client → server → agent.
- **Prometheus metrics**: feed lag, order round-trip time, Raft commit latency, lease renewals, gateway error rates, agent CPU and memory, job queue depth.
- Structured JSON logs carrying trace IDs. `fta top` gives a live cluster view.
- Alerts (phone push via Telegram or ntfy, email, webhook; desktop when the laptop is on): failover, reconcile breaks, a stale feed, a sealed server, kill-switch activation, a gate failure. **Alerts are sent by the cloud servers**, so they arrive while the laptop is off.
- **Remote emergency halt**: `fta kill …` from any device with a client certificate, or a signed one-time kill link / chat command with 2FA. Only *halting* is possible this way; resume and live approval stay on the interactive human-only path.

#### 6.2.1 As implemented (M1f)
- **Metrics**: `ftad --metrics <addr>` (or `FTA_METRICS`) serves Prometheus text on `GET /metrics`: `fta_build_info`, `fta_uptime_seconds`, `fta_requests_total{op,outcome}`, `fta_audit_entries_total` and `fta_vault_sealed`. It's off by default, and a small hand-rolled registry with no new dependencies.
- **Logs**: `--log-format json` (or `FTA_LOG_FORMAT`) for log shippers. The default filter quiets SurrealDB's internals (`FTA_LOG` overrides it).
- **Protobuf**: `buf lint` (STANDARD, except the AIP-style naming rules) and `buf format` run in CI on every push; `buf breaking` (FILE) runs on pull requests against `main`. Locally: `make proto-lint`.
- **Deferred: OpenTelemetry trace export.** The OTLP exporter brings its own tonic and rustls versions, which risks the duplicate-stack conflicts ADR-0005 warns about. It will be added once its versions align with the workspace's tonic 0.14. Until then, the audit log plus metrics cover per-call visibility.

### 6.3 Time
- **Clock sync is required**: chrony/NTP on every server.
- ftad measures its offset from its peers and the brokers' server time. Over **100 ms of skew** raises an alarm, and over **max_skew (500 ms)** the node is **excluded from holding leases**.

### 6.4 Upgrades, backup, recovery
- **Rolling upgrades** of ftad: protocol version negotiation (host/v1, cluster/v1, api/v1, N-1 compatible), and `fta server drain` before each node.
- **Backup**: Raft snapshots plus blob store and lake (Delta versions) to object storage on a schedule. `fta backup|restore` is tested in CI with a restore drill.
- **Disaster recovery**: losing a majority puts the cluster into **fail-closed** mode (no new orders; agents halt per policy). `fta cluster recover --force-new-quorum` is a documented, admin-only procedure.

### 6.5 Developers: humans and AI agents
**A developer is a *principal* of kind `human` or `ai`.** Both use the same ops: humans through the CLI, AI agents through MCP (`fta mcp`, typically run by an AI coding agent next to the agent's source). The two kinds can build, test, train and publish the same things.
- **Full developer loop over MCP**: `agent_new`, `agent_dev`, `agent_conformance`, `test`, `test_sweep`, `train`, `jobs_*`, `run_report`, `run_compare`, `agent_publish`, `agent_deploy` (paper only), `agent_logs`, `agent_call`, `data_query`, `datasets`, and `iface/schema` lookups.
  - Building the binary is a local step (`cargo build` and similar), which a coding agent runs itself.
  - Results come back as **structured data** (run reports, metrics, gate status, diffs), not only text, so an AI can iterate on them.
- **Documentation for AIs**: MCP resources `fta://guide`, `fta://sdk/rust`, `fta://proto/host/v1` and `fta://examples`, generated from the same docs as the human guide. Every MCP tool has a JSON Schema and examples.
- **Identity**:
  - every principal has its own credentials and its own **publisher signing key**;
  - an AI principal is created by a human (`fta user add --kind ai --name research-bot --owner alice`) and is always accountable to that owner;
  - AI keys live in the local `fta-secrets` of the machine running `fta mcp`.
- **Provenance**: every artifact, model and run records `author_kind`, `principal` and the owning human. For AI authors it can also record the AI client and model. `fta agent versions` shows it.
- **Plane permissions for AI principals** (§14.1): **full autonomy in the research plane** (lab, SQL, experiments, backtests, training, shadows) within budgets and holdout rules; **requests only** in the control plane (promotion, allocation, budget, secret-grant requests go to the approvals queue); **no direct access** to the trading plane (read-only `live.*`/`ledger.*` views and halt only).
- **Research discipline for AI principals** (§13): search the research journal before opening a question (similar refuted questions are shown); **trial budgets per research question**; conclusions must be journaled; MCP results are budgeted and paginated, with explain tools and decision logs.
- **Guardrails for AI principals** (enforced in ftad, not in the MCP client):
  - roles default to `developer` + paper `trader`; they can never hold `admin`;
  - the human-only ops stay human-only (§3.5): live approval, risk limits, kill-switch release, membership;
  - an **AI-authored artifact needs a human review step** before the → live gate (`fta agent review <a@v>` shows the diff from the previous version, the manifest changes and the run reports);
  - **budgets per principal**: GPU and CPU hours, concurrent jobs, data-query volume and paper deployments. Exhausting a budget pauses that principal's jobs and notifies the owner;
  - all AI actions are audited with the principal and the MCP session.
- **Humans and AIs work together**: either kind can take over a project. Run reports, gates and review notes are shared, and `fta agent review` lets a human comment back through MCP-visible review notes.

### 6.6 Secrets manager (`fta-vault`)
**All credentials live in one secrets manager**, built into ftad as a `consensus` stateful service (§2.6): broker API keys, provider keys, node and CA keys, publisher signing keys, webhook tokens and plugin secrets. Credentials never appear in config files, manifests, logs, traces, environment variables or agent processes.

**Storage and encryption** (envelope encryption, Vault-style):
- Each secret version is encrypted with its own random **data key (DEK)**, using XChaCha20-Poly1305. The DEK is wrapped by the cluster **key-encryption key (KEK)**. Only ciphertext is written to Raft, snapshots and backups.
- **KEK protection** (a pluggable `fta.ext.secrets.v1` *seal* backend):
  - `kms`: AWS, GCP or Azure KMS. **The default on cloud `core`/`worker` servers**, giving **automatic unseal on reboot**, which is required for live trading with the laptop off. The VM's cloud identity is allowed to decrypt the KEK, and nothing else is;
  - `tpm2`: sealed to the server's TPM, for unattended restarts on bare metal;
  - `shamir`: the KEK is split into N shares, and K of them unseal it (`fta vault unseal`). Strongest, but **needs humans after every restart**, so it is the default only for self-hosted servers without KMS or TPM. It is also always available as the **recovery path** (the recovery shares are kept offline);
  - `vault-transit`: an external HashiCorp Vault;
  - `passphrase` / OS keyring / `tpm2`: for laptops and workstations (standalone or `dev`).
- Each `core` server unseals independently. **A sealed server serves no secrets and takes no leases** (fail closed).
- Secrets are versioned (`broker/binance/main@3`); old versions are retained for rollback, then destroyed.

**Access model**:
- **Path-based policies** decide who may read what (`broker/<venue>/<account>/*`, `provider/<name>/*`, `plugin/<name>/*`, `node/*`, `publisher/<principal>`). Identities are principals (human/AI) and **workloads** (a gateway instance, a provider plugin), identified by their mTLS identity plus their plugin/agent hash.
- **Workloads receive secrets only at runtime, by lease**:
  - a gateway or plugin asks `fta-vault`, which checks the policy, the node class (§2.0: never `dev` for broker keys) and the plugin's `secrets` capability grant (§7.3);
  - the secret is delivered over mTLS with a **short TTL** (default 1 h, renewable) and held in memory only;
  - **revoking or rotating** a secret invalidates its leases, and holders get the new version on renewal.
- **Agents never receive broker or provider secrets.** An agent may only read secrets under its own `agent/<deployment>/*` path, and only if its manifest declares it.
- **Humans and AIs**:
  - `fta secret put|get|ls|rotate|rm|history|policy`;
  - `get` of a broker key is admin-only and **human-only** (not over MCP);
  - AI principals can't read secret values at all. They can only reference secrets by path in configuration (e.g. `credentials = "secret://broker/binance/paper"`).

**Handling in memory**:
- The `Secret<T>` type wraps the value, using the `secrecy` and `zeroize` crates:
  - it has no `Debug`/`Display`/`Serialize`;
  - it is zeroized on drop;
  - pages are `mlock`ed where possible.
- Telemetry has a redaction layer and a CI lint for secret-typed fields reaching logs.

**Rotation and hygiene**:
- `fta secret rotate broker/binance/main` follows a **dual-key overlap** procedure:
  1. add the new key;
  2. verify it with a read call;
  3. switch the gateways over;
  4. revoke the old key at the broker (manually, or via the broker API where one exists).
- **Scheduled rotation reminders** and **age alerts**.
- **Permission checks on registration and daily**: a broker key with withdrawal permission is refused (§2.4), and paper/live keys must match their endpoints.
- **Dynamic credentials where possible**:
  - node mTLS certificates are issued by the built-in **CA** with short lifetimes (default 30 days) and auto-renewed;
  - agent instance tokens and capability tokens are short-lived and derived, never stored.

**Audit and recovery**:
- Every read, lease, rotation and policy change is audited with the principal, workload, node and trace ID. `fta secret audit <path>` shows the history.
- Backups contain only ciphertext. **Restoring them needs the unseal shares**, and a documented break-glass procedure covers losing them.
- **Laptops** have a local vault (passphrase, OS keyring or TPM seal).
  - As a `dev` node: it holds only the laptop's own provider keys and publisher key, is never replicated, and the cluster never sends its broker keys to it.
  - **Standalone**: it also holds the broker keys of the accounts the laptop trades itself, under the same policies, rotation and withdrawal-permission checks.

**External managers**: through `fta.ext.secrets.v1`, the *storage* can also be HashiCorp Vault, AWS Secrets Manager, or 1Password Connect. The same policies, leases, redaction and audit then apply on top.
