//! M0 dependency spike (ADR-0005): exercise every heavy dependency once, in one binary.
//!
//! 1. Arrow + delta-rs: write a Delta table to a temp dir.
//! 2. DataFusion: query that Delta table with SQL.
//! 3. SurrealDB 4.x embedded: in-memory and SurrealKV on disk.
//! 4. openraft: build and validate a config.
//! 5. quinn: open a QUIC client endpoint.
//! 6. wasmtime: compile and call a WASM function.

use anyhow::{Context, Result};
use arrow::array::{Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use std::sync::Arc;

#[tokio::main]
async fn main() -> Result<()> {
    let dir = tempfile::tempdir()?;

    // 1 + 2: delta-rs write, DataFusion read.
    let schema = Arc::new(Schema::new(vec![
        Field::new("instrument_id", DataType::Utf8, false),
        Field::new("price", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(vec!["BTC-USD.COINBASE", "ETH-USD.COINBASE", "BTC-USD.COINBASE"])),
            Arc::new(Int64Array::from(vec![42_000_000_000_000, 2_500_000_000_000, 43_000_000_000_000])),
        ],
    )?;
    let lake = dir.path().join("md_trades");
    std::fs::create_dir_all(&lake)?;
    let url = url::Url::from_directory_path(&lake).map_err(|()| anyhow::anyhow!("bad path"))?;
    let table = deltalake::DeltaTable::try_from_url(url)
        .await
        .context("open delta location")?
        .write(vec![batch])
        .await
        .context("delta write")?;
    println!("delta: version {:?}", table.version());

    let ctx = datafusion::prelude::SessionContext::new();
    table.update_datafusion_session(&ctx.state())?;
    ctx.register_table("trades", table.table_provider().await.context("table provider")?)?;
    let df = ctx
        .sql("SELECT instrument_id, count(*) AS n, max(price) AS hi FROM trades GROUP BY instrument_id ORDER BY instrument_id")
        .await?;
    let rows = df.collect().await?;
    println!("datafusion: {} batch(es), {} row(s)", rows.len(), rows.iter().map(RecordBatch::num_rows).sum::<usize>());

    // 3: SurrealDB 4.x embedded.
    use surrealdb::Surreal;
    use surrealdb::engine::local::{Mem, SurrealKv};
    let mem = Surreal::new::<Mem>(()).await.context("surreal mem")?;
    mem.use_ns("fta").use_db("spike").await?;
    let mut res = mem.query("CREATE position:1 SET qty = 3; SELECT VALUE qty FROM position:1").await?;
    let qty: Option<i64> = res.take(1)?;
    println!("surrealdb mem: qty = {qty:?}");

    let kv_path = dir.path().join("state.skv");
    let kv = Surreal::new::<SurrealKv>(kv_path.to_string_lossy().as_ref()).await.context("surrealkv")?;
    kv.use_ns("fta").use_db("spike").await?;
    kv.query("CREATE ledger:1 SET balance = 100").await?;
    let mut res = kv.query("SELECT VALUE balance FROM ledger:1").await?;
    let bal: Option<i64> = res.take(0)?;
    println!("surrealdb surrealkv: balance = {bal:?}");

    // 4: openraft.
    let cfg = openraft::Config { cluster_name: "fta-spike".into(), ..Default::default() }.validate()?;
    println!("openraft: heartbeat {} ms", cfg.heartbeat_interval);

    // 5: quinn.
    let endpoint = quinn::Endpoint::client("127.0.0.1:0".parse()?)?;
    println!("quinn: client endpoint on {}", endpoint.local_addr()?);

    // 6: wasmtime.
    let engine = wasmtime::Engine::default();
    let module = wasmtime::Module::new(&engine, r#"(module (func (export "answer") (result i32) i32.const 42))"#)?;
    let mut store = wasmtime::Store::new(&engine, ());
    let instance = wasmtime::Instance::new(&mut store, &module, &[])?;
    let answer = instance.get_typed_func::<(), i32>(&mut store, "answer")?.call(&mut store, ())?;
    println!("wasmtime: answer = {answer}");

    println!("spike: all dependencies built and ran");
    Ok(())
}
