//! The canonical `md.bars` table (`docs/design/03-data.md` §4.1): one schema for every provider.
//!
//! Prices and volumes are fixed-point `int64` (scale 1e-9), times are UTC nanoseconds, and bars
//! are labelled by their open time. The table is partitioned by `interval`, `venue` and `date`
//! (the trading date of the source file), so a provider's day file replaces exactly one partition.

use anyhow::{Context, Result, bail};
use arrow::array::{
    Array, ArrayRef, Int64Array, Int64Builder, RecordBatch, StringArray, StringBuilder,
};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use fta_core::{Bar, DurationNs, InstrumentId, Nanos, Price, Qty};
use std::sync::{Arc, LazyLock};

/// Partition columns, in order.
pub const PARTITIONS: [&str; 4] = ["interval", "venue", "source", "date"];

/// The Arrow schema of `md.bars` (partition columns last).
pub fn schema() -> SchemaRef {
    static SCHEMA: LazyLock<SchemaRef> = LazyLock::new(|| {
        Arc::new(Schema::new(vec![
            Field::new("instrument_id", DataType::Utf8, false),
            Field::new("ts_event", DataType::Int64, false),
            Field::new("open", DataType::Int64, false),
            Field::new("high", DataType::Int64, false),
            Field::new("low", DataType::Int64, false),
            Field::new("close", DataType::Int64, false),
            Field::new("volume", DataType::Int64, false),
            Field::new("trades", DataType::Int64, true),
            Field::new("quality", DataType::Int64, false),
            Field::new("source", DataType::Utf8, false),
            Field::new("interval", DataType::Utf8, false),
            Field::new("venue", DataType::Utf8, false),
            Field::new("date", DataType::Utf8, false),
        ]))
    });
    SCHEMA.clone()
}

/// A bar interval with its canonical name (`1m`, `1h`, `1d`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Interval {
    /// One minute.
    Minute,
    /// One hour.
    Hour,
    /// One day.
    Day,
}

impl Interval {
    /// The canonical name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Minute => "1m",
            Self::Hour => "1h",
            Self::Day => "1d",
        }
    }

    /// The bar length.
    pub fn duration(self) -> DurationNs {
        match self {
            Self::Minute => DurationNs::from_secs(60),
            Self::Hour => DurationNs::from_secs(3_600),
            Self::Day => DurationNs::from_secs(86_400),
        }
    }
}

impl std::str::FromStr for Interval {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "1m" => Self::Minute,
            "1h" => Self::Hour,
            "1d" => Self::Day,
            other => bail!("unknown interval {other:?} (1m, 1h or 1d)"),
        })
    }
}

/// One canonical bar row before it is written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// `SYMBOL.VENUE`.
    pub instrument_id: InstrumentId,
    /// Open time, UTC ns.
    pub ts_event: i64,
    /// Fixed-point prices.
    pub open: i64,
    /// High.
    pub high: i64,
    /// Low.
    pub low: i64,
    /// Close.
    pub close: i64,
    /// Fixed-point volume (0 where the source has none, e.g. indices).
    pub volume: i64,
    /// Number of trades, where the source reports it.
    pub trades: Option<i64>,
    /// Quality bitflags ([`quality`]).
    pub quality: i64,
}

/// Row quality bitflags (`docs/design/03-data.md` §4.1).
pub mod quality {
    /// The volume exceeded the fixed-point range (about 9.2e9 units) and was saturated; prices
    /// are exact. Seen on micro-priced crypto (BONK, FLOKI).
    pub const VOLUME_SATURATED: i64 = 1;
}

/// Builds one partition's record batch. Rows are sorted by (instrument, time) first.
pub fn to_batch(
    mut rows: Vec<Row>,
    interval: Interval,
    venue: &str,
    date: &str,
    source: &str,
) -> Result<RecordBatch> {
    rows.sort_by(|a, b| {
        (a.instrument_id.to_string(), a.ts_event).cmp(&(b.instrument_id.to_string(), b.ts_event))
    });
    let n = rows.len();
    let mut id = StringBuilder::with_capacity(n, n * 12);
    let mut cols: [Int64Builder; 6] = std::array::from_fn(|_| Int64Builder::with_capacity(n));
    let mut trades = Int64Builder::with_capacity(n);
    let mut quality = Int64Builder::with_capacity(n);
    for r in &rows {
        id.append_value(r.instrument_id.to_string());
        for (b, v) in cols
            .iter_mut()
            .zip([r.ts_event, r.open, r.high, r.low, r.close, r.volume])
        {
            b.append_value(v);
        }
        trades.append_option(r.trades);
        quality.append_value(r.quality);
    }
    let constant = |v: &str| -> ArrayRef { Arc::new(StringArray::from(vec![v; n])) };
    let [ts, open, high, low, close, volume] = cols.map(|mut b| Arc::new(b.finish()) as ArrayRef);
    Ok(RecordBatch::try_new(
        schema(),
        vec![
            Arc::new(id.finish()),
            ts,
            open,
            high,
            low,
            close,
            volume,
            Arc::new(trades.finish()),
            Arc::new(quality.finish()),
            constant(source),
            constant(interval.name()),
            constant(venue),
            constant(date),
        ],
    )?)
}

/// A string column as `Utf8` (DataFusion reads Parquet strings as `Utf8View`).
pub fn strings(batch: &RecordBatch, name: &str) -> Result<StringArray> {
    let c = batch
        .column_by_name(name)
        .with_context(|| format!("column {name} missing"))?;
    let c = arrow::compute::cast(c, &DataType::Utf8)?;
    c.as_any()
        .downcast_ref::<StringArray>()
        .cloned()
        .with_context(|| format!("column {name} is not a string"))
}

fn column<'a, T: 'static>(batch: &'a RecordBatch, name: &str) -> Result<&'a T> {
    batch
        .column_by_name(name)
        .with_context(|| format!("column {name} missing"))?
        .as_any()
        .downcast_ref::<T>()
        .with_context(|| format!("column {name} has an unexpected type"))
}

/// Converts query results (`instrument_id, ts_event, open, high, low, close, volume`) to bars.
pub fn from_batches(batches: &[RecordBatch], interval: Interval) -> Result<Vec<Bar>> {
    let mut out = Vec::new();
    for b in batches {
        let id = strings(b, "instrument_id")?;
        let [ts, open, high, low, close, volume] =
            ["ts_event", "open", "high", "low", "close", "volume"]
                .map(|c| column::<Int64Array>(b, c));
        let (ts, open, high, low, close, volume) = (ts?, open?, high?, low?, close?, volume?);
        let mut last_id: Option<(String, InstrumentId)> = None;
        for i in 0..b.num_rows() {
            let s = id.value(i);
            let instrument_id = match &last_id {
                Some((k, v)) if k == s => v.clone(),
                _ => {
                    let v: InstrumentId = s
                        .parse()
                        .with_context(|| format!("bad instrument id {s:?} in the lake"))?;
                    last_id = Some((s.to_owned(), v.clone()));
                    v
                }
            };
            out.push(Bar {
                instrument_id,
                ts_event: Nanos::from_raw(ts.value(i)),
                interval: interval.duration(),
                open: Price::from_raw(open.value(i)),
                high: Price::from_raw(high.value(i)),
                low: Price::from_raw(low.value(i)),
                close: Price::from_raw(close.value(i)),
                volume: Qty::from_raw(volume.value(i)),
            });
        }
    }
    Ok(out)
}

/// Like [`fixed`], but saturates finite values beyond the fixed-point range (`true` when it did).
pub fn fixed_saturating(s: &str) -> Option<(i64, bool)> {
    if let Some(v) = fixed(s) {
        return Some((v, false));
    }
    let f: f64 = s.trim().parse().ok()?;
    f.is_finite()
        .then_some((if f < 0.0 { i64::MIN } else { i64::MAX }, true))
}

/// The content hash of a bar series: SHA-256 over every bar's canonical fields in order
/// (instrument, open time, interval, OHLC, volume). Equal hashes mean identical data.
pub fn hash_bars(bars: &[Bar]) -> fta_core::ContentHash {
    let mut buf = Vec::with_capacity(bars.len() * 64);
    for b in bars {
        buf.extend_from_slice(b.instrument_id.to_string().as_bytes());
        buf.push(0);
        for v in [
            b.ts_event.raw(),
            b.interval.as_nanos(),
            b.open.raw(),
            b.high.raw(),
            b.low.raw(),
            b.close.raw(),
            b.volume.raw(),
        ] {
            buf.extend_from_slice(&v.to_le_bytes());
        }
    }
    fta_core::ContentHash::of(&buf)
}

/// Parses a decimal string to fixed-point (scale 1e-9). Exact for ordinary decimals; values with
/// an exponent or more than 9 decimals are rounded through `f64`.
pub fn fixed(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    // Massive pads crypto values to 10 decimals ("0.0082000000"): drop trailing zeros so they
    // parse exactly.
    let exact = match s.split_once('.') {
        Some((i, f)) if !s.contains(['e', 'E']) => {
            let f = f.trim_end_matches('0');
            if f.is_empty() {
                i.to_owned()
            } else {
                format!("{i}.{f}")
            }
        }
        _ => s.to_owned(),
    };
    if let Ok(p) = exact.parse::<Price>() {
        return Some(p.raw());
    }
    let f: f64 = s.parse().ok()?;
    let v = (f * 1e9).round();
    (v.is_finite() && v.abs() < 9.2e18).then_some(v as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_point_parsing() {
        assert_eq!(fixed("189.5"), Some(189_500_000_000));
        assert_eq!(fixed("1.2e-05"), Some(12_000));
        assert_eq!(fixed("0.0000000004"), Some(0));
        assert_eq!(fixed("12"), Some(12_000_000_000));
        assert_eq!(fixed("0.0082000000"), Some(8_200_000));
        assert_eq!(fixed("3254061.7500000000"), Some(3_254_061_750_000_000));
        assert_eq!(fixed("5.000"), Some(5_000_000_000));
        assert_eq!(
            fixed("1379778483208.18"),
            None,
            "beyond the fixed-point range"
        );
        assert_eq!(fixed_saturating("1379778483208.18"), Some((i64::MAX, true)));
        assert_eq!(fixed_saturating("2.5"), Some((2_500_000_000, false)));
        assert_eq!(fixed_saturating("x"), None);
        assert_eq!(fixed(""), None);
        assert_eq!(fixed("abc"), None);
    }

    #[test]
    fn batch_round_trip() {
        let id: InstrumentId = "AAPL.US".parse().unwrap();
        let row = |ts, close| Row {
            instrument_id: id.clone(),
            ts_event: ts,
            open: 1,
            high: 3,
            low: 0,
            close,
            volume: 7,
            trades: Some(2),
            quality: 0,
        };
        let b = to_batch(
            vec![row(20, 2), row(10, 1)],
            Interval::Day,
            "US",
            "2025-01-02",
            "massive",
        )
        .unwrap();
        assert_eq!(b.num_rows(), 2);
        let bars = from_batches(&[b], Interval::Day).unwrap();
        assert_eq!(bars[0].ts_event.raw(), 10, "sorted by time");
        assert_eq!(bars[1].close.raw(), 2);
        assert_eq!(bars[0].interval, Interval::Day.duration());
    }
}
