//! Indicator implementations, one module per group (names follow tamcp / TA-Lib).

pub mod candlestick;
pub mod cycle;
pub mod momentum_a;
pub mod momentum_b;
pub mod operator;
pub mod overlap;
pub mod price;
pub mod statistic;
pub mod trend;
pub mod volatility;
pub mod volume;

use crate::IndicatorDef;

/// Every group's definitions.
pub(crate) fn groups() -> Vec<&'static [IndicatorDef]> {
    vec![
        overlap::ALL,
        momentum_a::ALL,
        momentum_b::ALL,
        candlestick::ALL,
        volume::ALL,
        price::ALL,
        trend::ALL,
        volatility::ALL,
        statistic::ALL,
        operator::ALL,
        cycle::ALL,
    ]
}
