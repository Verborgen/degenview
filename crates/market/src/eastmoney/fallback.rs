//! Tencent's public K-line service, asked only when Eastmoney's own kline endpoint is down.
//!
//! Eastmoney's `push2his.eastmoney.com/api/qt/stock/kline/get` has been seen to answer HTTP 503
//! (or drop the connection) for every caller while its quotes and search still work. To keep A
//! share charts usable during such an outage, the venue falls back to Tencent's public kline
//! endpoints for the same unadjusted (`fqt=0`) bars:
//!
//! * daily: `ifzq.gtimg.cn/appstock/app/kline/kline?param=sz300133,day,,,2000`
//! * intraday: `ifzq.gtimg.cn/appstock/app/kline/mkline?param=sz300133,m5,,320`
//!
//! Tencent writes a daily row `[date, open, close, high, low, volume]` and an intraday row
//! `[yyyymmddHHMM, open, close, high, low, volume, …]`, volume in lots and the intraday stamp the
//! bar's end on the Shanghai clock — the same shape the Eastmoney parser expects.

use super::wire::USER_AGENT;
use crate::candles::normalize;
use crate::error::{ErrorKind, ProviderError};
use crate::ports::http::Http;
use degenview_market_core::calendar::parse_timestamp;
use degenview_market_core::market::bucket::SHANGHAI_ZONE;
use degenview_market_core::market::grammar;
use degenview_market_core::{DataSource, Kline, Timeframe};
use serde_json::Value;

const DAILY_URL: &str = "https://ifzq.gtimg.cn/appstock/app/kline/kline";
const INTRADAY_URL: &str = "https://ifzq.gtimg.cn/appstock/app/kline/mkline";
const DAILY_COUNT: usize = 2_000;
const INTRADAY_COUNT: usize = 320;
const TENCENT_HEADERS: [(&str, &str); 2] = [
    ("User-Agent", USER_AGENT),
    ("Accept", "application/json, text/plain, */*"),
];

/// Tencent's ticker for an Eastmoney id (`300133.SZ` -> `sz300133`). Beijing shares have no
/// Tencent fallback here.
fn tencent_symbol(id: &str) -> Option<String> {
    let canonical = grammar::eastmoney::canonical(id);
    let (code, exchange) = canonical.split_once('.')?;
    let prefix = match exchange {
        "SH" => "sh",
        "SZ" => "sz",
        _ => return None,
    };
    Some(format!("{prefix}{code}"))
}

fn period(base: Timeframe) -> Option<&'static str> {
    match base {
        Timeframe::MINUTE_1 => Some("m1"),
        Timeframe::MINUTE_5 => Some("m5"),
        Timeframe::MINUTE_15 => Some("m15"),
        Timeframe::MINUTE_30 => Some("m30"),
        Timeframe::HOUR_1 => Some("m60"),
        Timeframe::DAY_1 => Some("day"),
        _ => None,
    }
}

/// Whether this symbol and timeframe can be served by the Tencent fallback.
pub(super) fn supports(id: &str, base: Timeframe) -> bool {
    tencent_symbol(id).is_some() && period(base).is_some()
}

fn value_price(value: &Value) -> Option<f64> {
    let price = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse().ok()?,
        _ => return None,
    };
    price.is_finite().then_some(price)
}

fn intraday_stamp(text: &str) -> Option<String> {
    if text.len() != 12 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(format!(
        "{}-{}-{} {}:{}",
        &text[0..4],
        &text[4..6],
        &text[6..8],
        &text[8..10],
        &text[10..12]
    ))
}

/// The rows of Tencent's `data.<symbol>.<key>` list as candles of `base`.
fn parse_body(body: &str, symbol: &str, base: Timeframe) -> Result<Vec<Kline>, ProviderError> {
    let value = crate::venue::ticker::json(DataSource::Eastmoney, body)?;
    let code = value.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code != 0 {
        return Err(ProviderError::malformed(
            DataSource::Eastmoney,
            format!("tencent kline code {code}"),
        ));
    }
    let Some(entry) = value
        .get("data")
        .and_then(|data| data.get(symbol))
        .and_then(Value::as_object)
    else {
        return Err(ProviderError::new(
            DataSource::Eastmoney,
            ErrorKind::UnknownSymbol,
        ));
    };
    let key = period(base).ok_or_else(|| {
        ProviderError::unsupported(DataSource::Eastmoney, base)
    })?;
    let rows = match entry.get(key) {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(rows)) => rows,
        Some(_) => {
            return Err(ProviderError::malformed(
                DataSource::Eastmoney,
                "tencent klines is not a list",
            ));
        }
    };
    let length = base.nominal_ms();
    let mut candles = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(parts) = row.as_array() else {
            continue;
        };
        if parts.len() < 6 {
            continue;
        }
        let Some(stamp) = parts[0].as_str() else {
            continue;
        };
        let (Some(open), Some(close), Some(high), Some(low), Some(volume)) = (
            value_price(&parts[1]),
            value_price(&parts[2]),
            value_price(&parts[3]),
            value_price(&parts[4]),
            value_price(&parts[5]),
        ) else {
            continue;
        };
        let stamp = if base == Timeframe::DAY_1 {
            stamp.to_owned()
        } else {
            let Some(stamp) = intraday_stamp(stamp) else {
                continue;
            };
            stamp
        };
        let Some(wall) = parse_timestamp(&stamp) else {
            continue;
        };
        let open_time = if base == Timeframe::DAY_1 {
            SHANGHAI_ZONE.utc_ms(wall)
        } else {
            SHANGHAI_ZONE.utc_ms(wall - length)
        };
        candles.push(Kline {
            open_time,
            close_time: open_time + length - 1,
            open,
            high,
            low,
            close,
            volume: volume * 100.0,
        });
    }
    Ok(candles)
}

/// The newest `limit` bars before `before`, from Tencent's public kline service.
pub(super) fn fetch(
    http: &dyn Http,
    id: &str,
    base: Timeframe,
    limit: usize,
    before: Option<i64>,
) -> Result<Vec<Kline>, ProviderError> {
    let Some(symbol) = tencent_symbol(id) else {
        return Err(ProviderError::new(
            DataSource::Eastmoney,
            ErrorKind::UnknownSymbol,
        ));
    };
    let Some(period) = period(base) else {
        return Err(ProviderError::unsupported(DataSource::Eastmoney, base));
    };
    let url = if base == Timeframe::DAY_1 {
        format!("{DAILY_URL}?param={symbol},day,,,{DAILY_COUNT}")
    } else {
        format!("{INTRADAY_URL}?param={symbol},{period},,{INTRADAY_COUNT}")
    };
    let body = http.fetch(
        DataSource::Eastmoney,
        &crate::ports::http::Request::get(&url).headers(&TENCENT_HEADERS),
    )?;
    let mut candles = normalize(parse_body(&body, &symbol, base)?);
    if let Some(before) = before {
        candles.retain(|candle| candle.open_time < before);
    }
    if candles.len() > limit {
        candles.drain(..candles.len() - limit);
    }
    Ok(candles)
}