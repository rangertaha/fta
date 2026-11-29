<!-- fta design docs. Section numbers (§N.M) are global across docs/design/. Start with docs/design/README.md. -->

## 4. Data, feeds and TA
- **Providers** (ADR-0003): **Coinbase first, then Kraken**, then Alpaca, Polygon and Yahoo. (`BINANCE` in examples is illustrative only.) Each has a `HistoricalClient` and a `LiveFeedClient`, normalized to the canonical model, and each must pass a **connector conformance suite**.
- **Historical backfill runs on the developer's local server, not distributed.**
  - Every `ftad` has its **own local lake** (Delta/Parquet under `~/.local/share/fta/lake`, or the server's data dir), queried with DataFusion. The server is the **only writer of its own lake**, so writes need no coordination.
  - A developer backfills on **the server they are using**, usually the `ftad` on their own workstation: `fta data sync <provider> <dataset> --instruments … --from … --to …`, scheduled refreshes, and gap repair.
  - Backfill jobs run in a **local queue** with bounded concurrency per provider, sized to the provider's rate limits. They are **resumable**, with a checkpoint per (dataset, partition): stop the server, restart it, and the backfill continues with nothing lost or duplicated.
  - Provider credentials (where needed) are in that server's `fta-secrets`.
  - **Data reaches other servers in two ways**:
    - **on request** (§4.3): any server can query historical data from a peer that has it;
    - **as datasets**: for train/test jobs and gates, the pinned dataset is published as an artifact (§4.2) and fetched by hash, which keeps results reproducible.
  - Servers that run paper or live agents can also backfill their own **small warmup windows** directly from providers, with the same pipeline.
- **Feed handlers** (borrowed from exchange market-data practice, §12):
  - **A/B line arbitration**: the primary and hot-standby ingest servers both subscribe, and consumers take the first copy of each sequence number;
  - **gap detection** with snapshot recovery (REST snapshot plus a buffered replay for order books);
  - staleness detection that blocks new orders on stale instruments;
  - optional recording to the lake for exact replay.
- **Lake**: covered in §4.1. It is local to each server, written only by that server; readers pin Delta versions.

- **Survivorship-free universes and broader data types** (delisted instruments, point-in-time membership, venue status, funding/OI/liquidations/book imbalance/on-chain/fundamentals/events, `ts_known` for revised data): see §13.7.
- **Indicators** (`fta-ta`): batch, incremental and UDWF implementations (SMA, EMA, RSI, ATR, BBands and MACD first), with a test that batch and incremental results are equal.

### 4.1 Backfill pipeline, canonical data model and lake (queried with DataFusion)
**Every provider's data lands in one standardized, normalized form**, so agents, backtests and training never see provider differences. A query for `BTCUSDT.BINANCE` 1-minute bars looks the same whether the data came from Binance, Polygon or a CSV import.

*Storage vs. query engine*: data is stored as **Parquet files in Delta Lake tables** (ACID commits, versions for time travel, schema enforcement). **DataFusion is the query engine** over those tables. Every server registers the same catalog and runs SQL, indicator UDWFs and Arrow-batch reads against it. (DataFusion doesn't persist data itself; Delta + Parquet is its storage.)

**Pipeline on the developer's local server** (one stage per module, each testable alone):
```
provider plugin ─► 1. fetch (raw, rate-limited, checkpointed)
                ─► 2. normalize → canonical Arrow RecordBatch   (in the plugin, via fta.ext.provider.v1)
                ─► 3. validate  (schema + quality rules; rejects → quarantine)
                ─► 4. map symbols → InstrumentId (ref.symbology, point-in-time)
                ─► 5. dedupe on the table's natural key; merge with existing partitions
                ─► 6. write Delta commit (local lake, single writer) + lineage record
                ─► 7. derive (bars from trades, consolidated + adjusted views), compact
```
- **Medallion layers** (Databricks-style, §12):
  - **raw** (optional, per provider, as received; kept so data can be re-normalized after a bug fix);
  - **canonical** (normalized; the source of truth for queries);
  - **derived** (aggregations, consolidated multi-source series, adjusted prices).
- A provider plugin **must output the canonical schema**. The host rejects any batch that doesn't match, and the connector conformance suite checks the plugin's mapping against golden provider samples.

**Normalization rules** (applied to every provider):
| Aspect | Standard |
|---|---|
| Instrument identity | `InstrumentId = SYMBOL.VENUE`, venue = ISO 10383 **MIC** (crypto venues get fta-assigned codes such as `BINANCE`). Provider tickers are mapped through `ref.symbology` (valid_from/valid_to). FIGI/ISIN are stored where available |
| Time | UTC, `int64` **nanoseconds**: `ts_event` (exchange time), `ts_recv` (received), `ts_ingest` (written). Bars are labelled by **open time**, with a canonical interval (`1s, 1m, 5m, 1h, 1d, …`) |
| Prices and sizes | fixed-point `int64` with scale 1e-9 (`price`, `size`), plus the instrument's `price_increment`/`size_increment`. No floats in canonical tables |
| Units | sizes in base units; contract `multiplier` and `quote_currency` come from the instrument, not per row |
| Enums | standardized `aggressor_side (BUY/SELL/NONE)`, `bar_source (PROVIDER/DERIVED)`, `action_type` (split, dividend, symbol change, …) |
| Adjustments | **unadjusted prices are stored**. Corporate actions go in `ref.corporate_actions`, and adjusted series are derived views computed at query time (no silent rewriting of history) |
| Provenance | every row carries `source` (provider) and `ingest_id`. `lineage` records which provider request, plugin version and normalization version produced each commit |
| Quality | a `quality` bitflag per row (e.g. `GAP_FILLED`, `OUT_OF_SESSION`, `SUSPECT_PRICE`); failing rows go to `quarantine.<table>` with the rule that failed |

**Canonical tables** (schemas defined once in `fta-core`, generated as Arrow schemas, enforced on write; schema evolution is additive only):
| Table | Natural key (dedupe) | Main columns |
|---|---|---|
| `ref.instruments` | `instrument_id, valid_from` | venue, asset_class, base, quote, quote_currency, multiplier, price/size increments, expiry, strike, option type, valid_from/to |
| `ref.symbology` | `source, provider_symbol, valid_from` | instrument_id, valid_to |
| `ref.venues` / `ref.calendars` | `mic` / `mic, date` | timezone, sessions, holidays, early closes |
| `ref.corporate_actions` | `instrument_id, ex_date, action_type` | ratio, amount, currency |
| `md.trades` | `instrument_id, ts_event, trade_id, source` | price, size, aggressor_side, ts_recv, quality |
| `md.quotes` (L1) | `instrument_id, ts_event, seq, source` | bid_px, bid_sz, ask_px, ask_sz |
| `md.book_deltas` / `md.book_snapshots` (L2) | `instrument_id, ts_event, seq, source` | side, price, size, action / levels |
| `md.bars` | `instrument_id, interval, ts_event, source` | open, high, low, close, volume, vwap, trade_count, bar_source |
| `md.funding`, `md.open_interest` | `instrument_id, ts_event, source` | rate / value (crypto, futures) |
| `derived.bars_consolidated` (view/table) | `instrument_id, interval, ts_event` | the best-source bar by per-venue **source priority**, with `source` kept |
| `derived.bars_adjusted` (view) | — | bars × corporate-action factors, point-in-time |

**Physical layout**:
- Partitioned Hive-style by `asset_class / venue / date` (bars use `month` for daily intervals).
- Within files, rows are **sorted by `instrument_id, ts_event`** (Z-order on large tables), so per-instrument range scans prune files.
- Target file size 128–512 MB. **Compaction (`OPTIMIZE`) and `VACUUM`** run on each server's own lake on a schedule, and readers are unaffected thanks to snapshot isolation.

**Querying (DataFusion, on every server)**:
- One catalog, `fta`, with schemas `ref`, `md`, `derived`, `quarantine`.
- Indicators are available as SQL window functions (UDWFs from `fta-ta`).
- As-of joins are used for reference data.
- Interfaces:
  - `fta data query "SELECT … FROM md.bars WHERE instrument_id='BTCUSDT.BINANCE' AND interval='1m' AND date >= '2025-01-01'"`;
  - `fta data bars BTCUSDT.BINANCE 1m --from … --ind rsi:14`;
  - MCP `data_query`;
  - for agents, `Data.Query/History` (Arrow IPC, clock-bounded, §3.3).
- Every query is pinned to a Delta version (recorded in run manifests for reproducibility).

**Data commands**:
- `fta data providers`;
- `fta data sync <provider> <dataset> --instruments … --from … --to …`;
- `fta data status` (backfill progress and checkpoints);
- `fta data validate <table> [--repair]`;
- `fta data gaps <instrument> <interval>` (checked against the venue calendar);
- `fta data lineage <table> <partition>`;
- `fta data renormalize <provider> --from …` (rebuilds canonical tables from raw after a mapping fix);
- `fta data compact`.


### 4.1.0 Provider plug-ins (M3b)
- **The interface** (`fta-data::provider::HistoricalProvider`), which every provider implements:
  - `info()`: name, credentials, endpoint, concurrency and datasets;
  - `plan(request)`: the units of work, i.e. day files, or (instrument, time range) chunks of a REST API;
  - `fetch(unit)`: the raw payloads;
  - `normalize(unit, raw)`: canonical rows per partition date. It is **pure**, so it can be tested offline.
- **The shared engine** (`fta-data::sync`) owns everything else, so every provider stores data identically:
  - checkpoints per (provider, dataset, unit), with the version and the instruments covered;
  - incomplete units (today's candles) are never checkpointed;
  - batched commits;
  - scope-limited replaces, by unit instruments or the request filter;
  - progress, cancellation and resume.
- **The registry** (`fta-data::providers`): `catalog()` and `build(name, config)`.
  - Secrets come from the vault at `providers/<name>/<secret>`.
  - `FTA_<NAME>_ENDPOINT` and `FTA_<NAME>_<OPTION>` override the defaults.
- **Partitions are `interval / venue / source / date`**, so two providers covering the same instrument (Massive and Alpaca `AAPL.US`) never overwrite each other.
  - Reads use one source: `@source` in a `lake:` dataset, `--source`, or the venue's preferred source (`lake::preferred_sources`; `US`: massive > alpaca > databento).
- **The conformance kit** (`fta-data::conformance::check`), run in every provider's tests, checks:
  - the venue matches the dataset;
  - rows fall inside the unit's dates;
  - OHLC is consistent and prices are non-negative;
  - open times are aligned and unique per instrument;
  - volumes are non-negative, or flagged as saturated;
  - the batch builds with the canonical schema.
- Providers are in-process modules for now. The same contract becomes `fta.ext.provider.v1` for out-of-process plug-ins.

### 4.1.1 Built so far: the Massive provider (M3a)
- **Crate `fta-data`** (adapter layer): `massive` (flat-files source and parser), `bars` (the `md.bars` schema), `lake` (Delta + DataFusion) and `sync` (resumable backfill).
- **Source**: Massive flat files, `https://files.massive.com`, bucket `flatfiles`, keys `<prefix>/YYYY/MM/YYYY-MM-DD.csv.gz`.
  - Credentials are in the vault: `providers/massive/s3-access-key` and `providers/massive/s3-secret-key`.
  - `FTA_MASSIVE_ENDPOINT=file:///dir` reads a local mirror instead (offline work and tests).
- **Datasets**:
  - `stocks-day` and `stocks-minute` → `*.US`;
  - `crypto-day` and `crypto-minute` → `*.CRYPTO`, e.g. `BTC-USD.CRYPTO`;
  - `forex-day` and `forex-minute` → `*.FX`, e.g. `EUR-USD.FX`;
  - `indices-day` and `indices-minute` → `*.INDEX`, e.g. `SPX.INDEX`.
- **Table `md.bars`**:
  - partitioned by `interval / venue / date`;
  - columns: `instrument_id, ts_event, open, high, low, close, volume` (fixed-point int64), plus `trades, quality, source`.
  - `quality` bit 1 (`VOLUME_SATURATED`) marks volumes beyond the fixed-point range, which happens on micro-priced crypto such as BONK; prices on those rows are still exact.
- **Writes**:
  - each commit replaces a set of days (`date IN (…)`), up to 64 days or about 2M rows, so a re-import never duplicates rows;
  - a filtered sync (`--instruments`) replaces only those instruments' rows, so it never deletes other instruments.
- **Checkpoints**: one per (dataset, date), recording the file's ETag and the instruments covered.
  - A re-run skips covered days.
  - A republished file (new ETag) is re-imported.
  - Jobs are persisted, so a job interrupted by a server stop resumes on the next start.
- **Commands**:
  - `fta data providers | sync | jobs | cancel | coverage | bars`;
  - MCP `data_sync` and `data_read`;
  - ops `data.sync` (developer or operator) and `data.read`.
- **Backtests on lake data**: `fta test <agent> --dataset lake:AAPL.US:1d:2024-01-01..2024-12-31`; deployments accept the same dataset form.
- **Verified against the real bucket** (2025-11-03 files): stocks, crypto (day and minute), forex and indices parse with 0 rejected rows; 200 days are imported in 0.6 s in a debug build.
- **Not yet**: trades and quotes tables, other providers, pinned datasets (§4.2), compaction, and remote reads (§4.3).

### 4.1.1b Crypto venues (M3d)
All three need no key, and their requests must name instruments.

| Provider | Datasets | Source | Units | Notes |
|---|---|---|---|---|
| `coinbase` | `spot-1m`, `spot-1h`, `spot-1d` → `BTC-USD.COINBASE` | Advanced Trade public candles (300 per request, ~10 req/s) | per instrument: 1 day (1m), 12 days (1h), 300 days (1d) | fta's first trading venue |
| `kraken` | `spot-1m`, `spot-1h`, `spot-1d` → `BTC-USD.KRAKEN` (pair `XBTUSD`) | OHLC for units inside the last-720-candle window, else **rebuilt from trades** (1000 per call, ~1 call/s); `FTA_KRAKEN_ENDPOINT=file:///dir` imports the official OHLCVT archive (`<PAIR>_<minutes>.csv`) | as Coinbase; one unit per instrument for archives | The forming candle is dropped; Kraken's in-body rate-limit errors are retried |
| `binance` | `spot-1m`, `spot-1h`, `spot-1d` → `BTC-USDT.BINANCE` | `data.binance.vision` monthly zips for past months, daily zips for the current month | per instrument and file | Data only (Binance doesn't serve US trading); timestamps are ms before 2025 and µs after; a 404 within 3 days of the period's end is "not yet published" |

- **Incomplete units**: a unit ending after "now" (from the server's clock, `PlanRequest.now_ns`) is never checkpointed, so today's bars are refetched on the next run.
- **Verified live (2026-11-28)**:
  - Coinbase: 1,440 one-minute bars for 2025-01-02.
  - Binance: 44,640 one-minute bars for January 2025.
  - Kraken: daily bars via OHLC, and 1m LTC-GBP bars for 2023-03-01 rebuilt from trades.
  - All pass the conformance kit.
  - Average BTC daily close for January 2025: Coinbase 100,004.67 vs Kraken 99,993.10.

### 4.1.1c Stocks and professional data (M3e)
| Provider | Datasets | Credentials | Notes |
|---|---|---|---|
| `alpaca` | `stocks-1m`, `stocks-1h`, `stocks-1d` → `AAPL.US` (source `alpaca`); `crypto-1m`, `crypto-1h`, `crypto-1d` → `BTC-USD.ALPACA` | `providers/alpaca/api-key-id` and `api-secret-key`; **optional** (crypto works without) | SIP feed (free plan: older than 15 minutes; `FTA_ALPACA_FEED=iex` otherwise); raw prices; RFC 3339 times; daily stock bars at New York midnight; paged |
| `databento` | `glbx`, `xnas`, `xnys`, `dbeq` × `-1m`, `-1h`, `-1d` → e.g. `ESZ5.GLBX`, `ES.c.0.GLBX` (continuous), `AAPL.XNAS` | `providers/databento/api-key` | **Cost guard**: `plan` prices the whole request (`metadata.get_cost`) and refuses above `FTA_DATABENTO_MAX_COST` (USD, default 0), stating the price. CSV with `pretty_px`; on roll days a continuous symbol keeps one bar per minute |

- **Verified live**: Alpaca crypto (991 one-minute bars on 2025-01-02; Alpaca only emits bars for minutes with trades).
- **Not yet verified live, because they need the owner's keys**: Alpaca stocks and Databento. The parsers follow the documented formats, and ignored live tests are ready (`ALPACA_KEY_ID`/`ALPACA_SECRET_KEY`, `DATABENTO_API_KEY`).
- **Sources for `US`**: Massive is preferred, then Alpaca, then Databento. Use `@alpaca` or `--source alpaca` to pick one explicitly.

### 4.1.3 The canonical bar contract (what agents can rely on)
Every provider's bars go through one function (`fta-data::sync::canonicalize`) before they are stored. The same rules hold whichever provider a bar came from:

| Rule | Detail |
|---|---|
| **Identity** | `SYMBOL.VENUE`, with `BASE-QUOTE` for pairs (`BTC-USD.COINBASE`, `BTC-USDT.BINANCE`, `EUR-USD.FX`). Each venue is a real exchange or a named aggregate (`US` is the consolidated tape; `CRYPTO`, `FX` and `INDEX` are Massive's aggregates). A provider never relabels another venue's prices. |
| **Units** | Prices and volumes are fixed-point int64 at scale 1e-9. Prices are in the quote currency and **unadjusted**. Volume is in **base units** (shares, coins, contracts). |
| **Intraday time** (1m, 1h) | `ts_event` is the bar's **open time** in UTC nanoseconds, **aligned to the interval**. The partition `date` is the **UTC date of `ts_event`**. A US stock session (04:00–20:00 New York) that runs past midnight UTC is split across two dates, for every provider alike. |
| **Daily time** (1d) | One bar per **session date**, with `ts_event` = **00:00 UTC of that date**, however the source labels it. Real labels differ: Massive and Alpaca stocks use New York midnight, Massive indices use Chicago midnight, and crypto and forex use UTC. |
| **Gaps** | A bar exists **only if trades happened** in its interval. Zero-trade bars are dropped, and nothing is forward-filled. Real examples: Massive lists illiquid tickers with 0 trades, and 826 of Alpaca's 992 BTC/USD minutes on 2025-01-02 were quote-only bars with 0 trades. Keeping either would make one source look different from the others. |
| **Uniqueness** | One bar per (instrument, interval, source, open time). Source duplicates are dropped, first one kept; Massive's indices file repeats a few rows. |
| **Quality** | `quality` bit 1 (`VOLUME_SATURATED`): the volume exceeded the fixed-point range; prices are exact. |
| **Sources** | Partitions are per source, so providers never overwrite each other. Reads use one source per series (`@source`, `--source`, or the venue's preferred one), so a series never mixes providers. |
| **Writes** | Each unit declares its exact UTC span (`Unit::span`): a New York day for US stock minute files, a Chicago day for indices, UTC days otherwise. A write replaces exactly that span, never a neighbour's rows. |

**Enforcement**:
- the conformance kit applies the same function and then checks every rule;
- a cross-provider test feeds one AAPL session in Massive, Alpaca and Databento formats and requires **identical** stored bars;
- the live check ran on Massive's real files for all 8 datasets (about 10.3 million bars): every bar falls inside its session span and is aligned.

**Agents see only canonical bars**, through `lake:` datasets in backtests and deployments, `fta data bars` / `query`, and MCP `data_read`.

**Re-import note**: Massive minute data imported before this contract was partitioned by trading date. Run `fta data sync … --force` once to re-partition it.

### 4.1.4 Pinned datasets (built)
- **Pin**: `fta data pin <name> lake:<SYMBOL.VENUE>:<interval>:<from>..<to>[@source]` (or MCP `data_sync` with `pin`) freezes a selection. It records:
  - the `md.bars` **Delta version**;
  - the source it read;
  - the bar count;
  - the **SHA-256 of the bars** (`fta_data::bars::hash_bars`).
- **Numbering**: pinning the same name again with different data creates `@2`, `@3`, …; with identical data it changes nothing.
- **Use**: `--dataset dataset:<name>[@n]` (latest if no `n`) reads the pinned version through **Delta time travel** and refuses to run if the hash no longer matches. Re-syncs, corrected files and new providers never change a pinned dataset.
- **Every run** records `dataset_hash`, so two runs used the same data exactly when their hashes are equal (`fta runs diff` shows "same data" / "DIFFERENT data").
- **Tested**: Massive "republishes" corrected files; `lake:` reads the new data, while `dataset:aapl-1d@1` reproduces the earlier run's metrics exactly.
- **Splits (built)**: `fta data split <name>@<n> --train a..b --val c..d --test e..f [--embargo-days N]` (MCP `data_sync` with `split`) is set **once** per pin. Periods must be in order and inside the dataset, with more than the embargo between them.
  - `dataset:<name>@n#train` and `#val` work anywhere.
  - **`#test` is a locked holdout**: only `fta test --gate` (`run_backtest` with `gate: true`) reads it, and a gate run reads nothing else.
  - Every gate read is **counted** (`holdout_reads`, shown in the run report, with a warning after the first) and audited.
  - This applies equally to human and AI principals.
- **Not yet**: quality thresholds, and publishing datasets to other servers. Lake `VACUUM` must keep the files of pinned versions; no vacuum runs yet.

### 4.1.2 Indicators (M3c)
- **`fta-indicators`** (AGPL, domain layer, no dependencies) holds **307 indicators** in 11 groups (overlap, momentum, volatility, volume, statistic, cycle, candlestick, price, trend, operator, …), ported from the author's `massive-ta`.
  - Each indicator is a batch function over `f64` slices, plus a registry entry with its name, group, inputs, parameters with defaults, and outputs.
- **Streaming**: `stream::Stream` runs any indicator one bar at a time.
  - A parity test checks every indicator: the streamed value equals the batch value at every bar.
- **Look-ahead**: three textbook definitions use future bars:
  - `fractal` (confirmed two bars later);
  - `fcb` (built on fractals);
  - Ichimoku's `chikou` (the close shifted 26 bars back).

  They are listed in `stream::LOOKAHEAD`, which the parity test keeps exact. fta only ever serves **`stream::causal`**, the value knowable at each bar, so no query, feature or backtest can leak the future.
- **SQL**: every indicator output is a DataFusion window function over the lake (`fta-data::indicators_sql`, evaluated causally). Examples: `rsi(close, 14)` and `bbands_upper(close, 20)`. Names that collide with built-ins get a `ta_` prefix (`ta_max`).
- **Interfaces**:
  - `fta data bars AAPL.US 1d --ind rsi:14 --ind bbands:20:2:2`;
  - `fta data indicators [search] [--group]`;
  - `fta data query "SELECT …, rsi(close, 14) OVER (PARTITION BY instrument_id ORDER BY ts_event) FROM ohlcv …"`, which is read-only: DDL, DML and statements are refused;
  - MCP `data_read` with `indicators`, `catalog` and `sql`.
- **Agents (Ta.Compute, built)**: MIT agents can't link the AGPL library, so they get it through the host.
  - **Subscribe**: in `on_start`, `let rsi = ctx.indicator("rsi:14")`.
  - **Read**: in `on_bar`, `ctx.value(rsi)` and `ctx.output(bands, 2)`.
  - **Protocol**: `Hello.ready` → `Ready{indicators}` → `Subscribed{columns, widths}`. Each `Bar` then carries `indicators`, causal and identical to `--ind` and SQL.
  - **Backtests** compute the series once. **Deployments** stream it, warmed up on up to 5,000 earlier bars, so restarts are warm at once.
  - **Example**: `examples/rsi-revert`.
  - **Compatibility**: older SDKs (no `ready`) get no indicators, and nothing breaks.

### 4.2 Data for training and testing (developer experience)
**The canonical data exists to train and test agents.** Humans (CLI, Python) and AI developers (MCP) get it the same way: discover it, pin it, split it, build features and labels, then use it locally or on servers.

**1. Discover**:
- `fta data catalog [--asset crypto] [--venue BINANCE]` lists instruments, intervals and date coverage, with a **quality score** per (instrument, interval, month) and the gaps checked against the venue calendar.
- `fta data describe md.bars` shows the schema, natural key, sample rows and sources.
- MCP has the same tools (`datasets`, `dataset_describe`, `data_coverage`), returning structured results.

**2. Pin a dataset** (versioned, reproducible):
```
fta data dataset create btc-eth-1m --select "md.bars: BTCUSDT.BINANCE, ETHUSDT.BINANCE; interval=1m; 2021-01-01..2025-06-30" \
     [--consolidated] [--adjusted] [--min-quality 0.99]
```
- A **dataset** is a named selection plus **pinned Delta versions**, which gives it an immutable content hash (`btc-eth-1m@3`).
- Train and test jobs, run manifests and gates refer to datasets, not to raw date ranges, so every result can be traced back to exact data.
- New data creates a new dataset version. It never changes an existing one.
- Datasets used for gates must meet a quality threshold and have no unresolved gaps.

**3. Split, with a protected holdout**:
```
fta data split btc-eth-1m@3 --train 2021-01..2023-12 --val 2024-01..2024-06 --test 2024-07..2025-06 --embargo 5d
```
- The splits are stored with the dataset. Train jobs **only receive the train/val windows**, enforced by the clock-bounded `Data` API (§3.3).
- **The test window is a locked holdout.** Only gate runs (`fta test --gate`) can read it, and every access is counted and shown in the gate report. Repeatedly evaluating on the same holdout raises a warning (overfitting risk) and counts toward the PBO/DSR penalty.
- This applies equally to human and AI developers. It matters most for AI developers that iterate quickly.
- Ad-hoc backtests use the val window, or any data outside the holdout.

**4. Features and labels** (point-in-time, with train/serve parity):
- **Features** are defined once, as SQL with `fta-ta` UDWFs or as `fta.ext.indicator` plugins. They are computed **in batch** for training (`derived.features_<set>`, materialized per dataset version) and **incrementally** in the live agent. The batch == incremental test (§4) guarantees that the model sees the same features in training and in live trading.
- **Labels** (forward returns, triple-barrier, meta-labels) use future data by definition. They are **only available in train mode**, are computed by the server inside the train window (respecting the embargo), and can never be read in backtest, paper or live.
- `fta data features build <feature-set> --dataset btc-eth-1m@3`, then `fta data features show`.

**5. Use it locally or on servers**:
- **Local**:
  - data is already local, because the developer's own server did the backfill. `fta agent dev` and `fta test ./bin` run **offline on the laptop**;
  - `fta data publish btc-eth-1m@3 [--split train,val]` makes a dataset available to the network (this happens automatically when a remote job needs it). The holdout is published only for gate runs, as a sealed blob that only the gate runner can open;
  - `fta data fetch btc-eth-1m@3` gets a dataset another developer published, into the local lake as read-only, with the same hashes;
  - a local run and a server run on the same dataset hash give **identical results** (checked by the determinism gate);
  - **Honest limit**: on the developer's own machine, the holdout lock stops access through fta's APIs and tools, but not someone reading the Parquet files directly. AI developers' tool sandboxes should therefore exclude the lake directory, and gate runs on a remote server use only the sealed holdout copy.
- **On servers**: `fta train` and `fta test` jobs are scheduled close to the data (§3.5) and read pinned versions directly.
- **Research and notebooks**: the Python SDK `fta.data.query(...)` / `fta.data.load("btc-eth-1m@3", split="train")` returns **pyarrow, polars or pandas** over Arrow IPC (zero-copy), for exploration in Jupyter. Rust has `fta_agent::data`, with the same calls.
- **Test fixtures**: `fta-testkit` includes **synthetic market generators** (GBM, regime switching, jumps, injected gaps and bad ticks) and a small bundled **dev dataset**, so tests and new developers don't need any provider access.

**Budgets and access**: data-query volume and pull size count toward each principal's budget (§6.5). Roles decide which datasets a principal can read. Holdout reads are only possible through gate runs, for every principal.

### 4.3 Requesting historical data from other servers
**Servers can request historical data from other servers when they don't have it locally.** Each lake stays local and has a single writer, and peers serve **read-only** queries from their own lake.

- **Coverage advertisement**: every server publishes a compact **coverage summary** of its lake. For each (table, instrument, interval) it lists the date ranges, the Delta version, the quality score and the source license. Summaries are gossiped and updated after each backfill commit, and `fta data coverage --network` shows who has what.
- **Resolution** (by `fta-data` with `fta-svc`), for a `Data.Query/History` request from an agent, a job, the CLI or MCP:
  1. Serve from the **local lake** if it covers the request.
  2. Otherwise find **peers whose coverage includes the request**. Pick one by `local_first` → lowest latency → least loaded, with the same health and circuit-breaker logic as other services.
  3. A request spanning several holders (e.g. 2021–2023 on server A, 2024 on server B) is **split by partition** and the parts are merged (Arrow batches, ordered by `ts_event`).
  4. If no server has the data, the error says which provider can backfill it, and `fta data sync` can be run on the requesting server.
- **Transfer**: results stream as **Arrow IPC record batches, compressed with zstd** (§2.5), with backpressure. Predicates and projections are **pushed down** to the peer's DataFusion, so only the needed rows and columns cross the network.
- **Consistency and reproducibility**: each remote read is **pinned to the peer's Delta version** at query start, and the response states `(server, table, version)`. Run manifests record these, and gate runs still require a **dataset hash** (§4.2). Remote queries are for exploration, warmup and ad-hoc work; datasets are for anything that must be reproduced.
- **Caching**: the requesting server can keep a **read-only cache** of fetched partitions, keyed by (source server, table, partition, Delta version) with LRU eviction and a size limit (`fta data cache ls|clear`). `--materialize` stores the result as a fetched read-only table in its own lake. Cached data is never mixed into its own written tables.
- **Access and licensing**:
  - peers serve data according to roles and the requesting principal (who is always authenticated end to end);
  - per-source **license flags** (`redistributable = false`, for example) block serving that source's rows to other servers;
  - holdout windows registered for a project (§4.2) are enforced on remote reads too;
  - remote query volume counts toward the principal's budget;
  - serving is low priority (class `interactive`/`batch`), so it never slows live traffic.
- **Commands**:
  - `fta data query … [--from-server b]` (force a source);
  - `fta data coverage [--network]`;
  - `fta data fetch <table> --instruments … --from … --to … --from-server b` (copy a range into the local read-only cache or a materialized table).
