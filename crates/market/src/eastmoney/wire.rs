//! Eastmoney's wire shapes: the kline rows, the batched quote rows and the search table.
//!
//! A kline row is a comma-separated string `time,open,close,high,low,volume[,amount]`; intraday
//! times are the bar's end on the Shanghai clock (`2026-12-21 09:31` for the first minute of a
//! day), daily times the trading date (`2026-12-21`). Volumes are in lots (100 shares), prices
//! in yuan (an index or a sector board in points). Quote prices and previous closes are integers
//! scaled by `f1` decimal places (`f2` and `f18`), with a stock's or index's two and a fund's
//! three.

use crate::error::{ErrorKind, ProviderError};
use crate::ports::http::{Http, Request};
use crate::venue::ticker::{json, number};
use degenview_market_core::calendar::{civil_from_days, parse_timestamp};
use degenview_market_core::market::bucket::SHANGHAI_ZONE;
use degenview_market_core::market::grammar;
use degenview_market_core::{DataSource, Kline, Timeframe};
use serde_json::Value;
use std::collections::HashMap;

pub(super) const KLINE_URL: &str = "https://push2his.eastmoney.com/api/qt/stock/kline/get";
pub(super) const QUOTE_URL: &str = "https://push2.eastmoney.com/api/qt/ulist.np/get";
/// The per-symbol quote endpoint. It stays reachable when the batch `ulist.np` endpoint is
/// refused, so it is the fallback for watchlist prices.
pub(super) const QUOTE_SINGLE_URL: &str = "https://push2.eastmoney.com/api/qt/stock/get";
/// Tencent's batched quote endpoint, used when Eastmoney's quote hosts are unreachable.
pub(super) const QUOTE_TENCENT_URL: &str = "https://qt.gtimg.cn/q=";
pub(super) const TENCENT_HEADERS: [(&str, &str); 2] = [
    ("User-Agent", USER_AGENT),
    ("Referer", "https://gu.qq.com/"),
];
/// The single quote's columns: price, volume in lots, decimals, previous close, and the quote's
/// Unix timestamp.
pub(super) const QUOTE_SINGLE_FIELDS: &str = "f43,f47,f59,f60,f86";
pub(super) const SEARCH_URL: &str = "https://searchapi.eastmoney.com/api/suggest/get";
pub(super) const SEARCH_TOKEN: &str = "D43BF722C8E33BDC906FB84D85E326E8";

/// The quote columns asked for: decimals, price, change percent, change, volume, amount, code,
/// market, name, high, low, open, previous close, turnover and the quote's timestamp.
pub(super) const QUOTE_FIELDS: &str =
    "f1,f2,f3,f4,f5,f6,f12,f13,f14,f15,f16,f17,f18,f59,f124";

pub(super) const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36";

/// The headers both quote hosts and the search service are asked with. Eastmoney's endpoints
/// answer the public internet without them, but its quote page sets them and its WAF is less
/// likely to challenge a request that looks the same.
pub(super) const HEADERS: [(&str, &str); 4] = [
    ("User-Agent", USER_AGENT),
    ("Accept", "application/json, text/plain, */*"),
    ("Referer", "https://quote.eastmoney.com/"),
    ("Accept-Language", "zh-CN,zh;q=0.9"),
];

const DAY_MS: i64 = 86_400_000;

/// A GET of `url` as Eastmoney's own quote page makes it.
pub(super) fn get(http: &dyn Http, url: &str) -> Result<String, ProviderError> {
    http.fetch(
        DataSource::Eastmoney,
        &Request::get(url).headers(&HEADERS),
    )
}

/// Eastmoney's `secid` for a market written `600519.SH`, `000001.SZ`, `920185.BJ` or `BK1222`:
/// its market number (1 Shanghai, 0 Shenzhen and Beijing, 90 sector boards) and its code,
/// `1.600519` and `90.BK1222`. `None` for text that names none of them.
pub(super) fn secid(id: &str) -> Option<String> {
    let canonical = grammar::eastmoney::canonical(id);
    if grammar::eastmoney::is_board(&canonical) {
        return Some(format!("90.{canonical}"));
    }
    let (code, exchange) = canonical.split_once('.')?;
    if code.len() != 6 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let market = match exchange {
        "SH" => 1,
        "SZ" | "BJ" => 0,
        _ => return None,
    };
    Some(format!("{market}.{code}"))
}

/// The market a quote row names, written as this venue's ids are: `600519.SH`, `000001.SZ`,
/// `920185.BJ` (a Beijing share or index, whose market number is 0 like Shenzhen's),
/// `399001.SZ`, `899050.BJ`, or a sector board `BK1222` (market number 90).
pub(super) fn symbol_of(market: i64, code: &str) -> Option<String> {
    if market == 90 {
        return grammar::eastmoney::is_board(code).then(|| code.to_uppercase());
    }
    if code.len() != 6 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let exchange = match market {
        1 => "SH",
        0 => {
            let beijing = code.starts_with('4') || code.starts_with('8') || code.starts_with('9');
            if beijing { "BJ" } else { "SZ" }
        }
        _ => return None,
    };
    Some(format!("{code}.{exchange}"))
}

/// The Shanghai local day (days since 1970-01-01) holding the instant `utc_ms`.
pub(super) fn local_day(utc_ms: i64) -> i64 {
    SHANGHAI_ZONE.local_ms(utc_ms).div_euclid(DAY_MS)
}

/// A Shanghai day as Eastmoney's `beg`/`end` dates write it, `20261221`.
pub(super) fn day_key(day: i64) -> String {
    let (year, month, day) = civil_from_days(day);
    format!("{year:04}{month:02}{day:02}")
}

fn parse_price(text: &str) -> Option<f64> {
    let value: f64 = text.trim().parse().ok()?;
    value.is_finite().then_some(value)
}

fn whole(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number.as_i64().or_else(|| number.as_f64().map(|n| n as i64)),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// Whether the envelope's `rc` names an unknown market (`100`, or `102` when every market of the
/// request was unknown; the list endpoint gives `102` when none of its `secids` exists).
fn unknown_rc(rc: i64) -> bool {
    matches!(rc, 100 | 102)
}

/// The kline answer's rows, oldest first, as candles of `base`.
pub(super) fn parse_klines(body: &str, base: Timeframe) -> Result<Vec<Kline>, ProviderError> {
    let value = json(DataSource::Eastmoney, body)?;
    let rc = whole(value.get("rc")).unwrap_or(0);
    let data = value.get("data");
    if rc != 0 {
        if data.is_none_or(Value::is_null) && unknown_rc(rc) {
            return Err(ProviderError::new(
                DataSource::Eastmoney,
                ErrorKind::UnknownSymbol,
            ));
        }
        return Err(ProviderError::malformed(
            DataSource::Eastmoney,
            format!("kline rc {rc}"),
        ));
    }
    let Some(data) = data else {
        return Err(ProviderError::malformed(
            DataSource::Eastmoney,
            "kline answer without data",
        ));
    };
    if data.is_null() {
        return Err(ProviderError::new(
            DataSource::Eastmoney,
            ErrorKind::UnknownSymbol,
        ));
    }
    let rows = match data.get("klines") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(rows)) => rows,
        Some(_) => {
            return Err(ProviderError::malformed(
                DataSource::Eastmoney,
                "klines is not a list",
            ));
        }
    };
    let length = base.nominal_ms();
    let mut candles = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(line) = row.as_str() else {
            continue;
        };
        let parts: Vec<&str> = line.split(',').collect();
        if parts.len() < 6 {
            continue;
        }
        let (Some(stamp), Some(open), Some(close), Some(high), Some(low), Some(volume)) = (
            parts.first().copied(),
            parse_price(parts[1]),
            parse_price(parts[2]),
            parse_price(parts[3]),
            parse_price(parts[4]),
            parse_price(parts[5]),
        ) else {
            continue;
        };
        let Some(wall) = parse_timestamp(stamp) else {
            continue;
        };
        // A daily row names its trading date (Shanghai midnight); an intraday row names the bar's
        // end on the Shanghai wall clock, so its open is one bar's length before it.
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
            // Eastmoney counts a day's volume in lots (hand, 100 shares).
            volume: volume * 100.0,
        });
    }
    Ok(candles)
}

/// One quote row: the price, the previous close where it has one, the session's volume in shares,
/// and the quote's timestamp.
pub(super) struct QuoteRow {
    pub price: f64,
    pub previous_close: Option<f64>,
    /// The session's volume in shares (Eastmoney reports lots of 100).
    pub volume: Option<f64>,
    pub timestamp_ms: Option<i64>,
}

/// The batched quote answer's rows, keyed by this venue's ids (`600519.SH`). A row without a
/// price (suspended or unknown) is left out; the caller marks a symbol with no row rejected.
pub(super) fn parse_quotes(body: &str) -> Result<HashMap<String, QuoteRow>, ProviderError> {
    let value = json(DataSource::Eastmoney, body)?;
    let rc = whole(value.get("rc")).unwrap_or(0);
    let data = value.get("data");
    if data.is_none_or(Value::is_null) {
        // The list endpoint answers `rc:102, data:null` when every secid it was given is unknown;
        // those symbols are refused, not the request.
        if rc == 0 || unknown_rc(rc) {
            return Ok(HashMap::new());
        }
        return Err(ProviderError::malformed(
            DataSource::Eastmoney,
            format!("quote rc {rc}"),
        ));
    }
    if rc != 0 {
        return Err(ProviderError::malformed(
            DataSource::Eastmoney,
            format!("quote rc {rc}"),
        ));
    }
    let Some(rows) = data
        .and_then(|data| data.get("diff"))
        .and_then(Value::as_array)
    else {
        return Err(ProviderError::malformed(
            DataSource::Eastmoney,
            "quote answer without diff rows",
        ));
    };
    let mut quotes = HashMap::new();
    for row in rows {
        let Some(code) = row.get("f12").and_then(Value::as_str) else {
            continue;
        };
        let Some(market) = whole(row.get("f13")) else {
            continue;
        };
        let Some(symbol) = symbol_of(market, code) else {
            continue;
        };
        let decimals = number(row.get("f1"))
            .filter(|places| places.is_finite() && (0.0..=6.0).contains(places))
            .map_or(2, |places| places as i32);
        let scale = 10f64.powi(decimals);
        let previous_close = number(row.get("f18"))
            .filter(|close| *close > 0.0)
            .map(|close| close / scale);
        let price = number(row.get("f2"))
            .filter(|price| *price > 0.0)
            .map(|price| price / scale)
            .or(previous_close);
        let Some(price) = price else {
            continue;
        };
        let volume = number(row.get("f5"))
            .filter(|lots| lots.is_finite() && *lots > 0.0)
            .map(|lots| lots * 100.0);
        let timestamp_ms = number(row.get("f124"))
            .filter(|seconds| *seconds > 0.0)
            .map(|seconds| (seconds as i64).saturating_mul(1_000));
        quotes.insert(
            symbol,
            QuoteRow {
                price,
                previous_close,
                volume,
                timestamp_ms,
            },
        );
    }
    Ok(quotes)
}

/// One single-symbol quote answer (`api/qt/stock/get`): `f43` price, `f47` volume in lots, `f59`
/// decimals, `f60` previous close and `f86` the quote's Unix timestamp. `None` when the symbol has
/// no price.
pub(super) fn parse_single_quote(body: &str) -> Result<Option<QuoteRow>, ProviderError> {
    let value = json(DataSource::Eastmoney, body)?;
    let rc = whole(value.get("rc")).unwrap_or(0);
    let data = value.get("data");
    if rc != 0 {
        if data.is_none_or(Value::is_null) && unknown_rc(rc) {
            return Ok(None);
        }
        return Err(ProviderError::malformed(
            DataSource::Eastmoney,
            format!("single quote rc {rc}"),
        ));
    }
    let Some(data) = data.filter(|data| !data.is_null()) else {
        return Ok(None);
    };
    let decimals = number(data.get("f59"))
        .filter(|places| places.is_finite() && (0.0..=6.0).contains(places))
        .map_or(2, |places| places as i32);
    let scale = 10f64.powi(decimals);
    let previous_close = number(data.get("f60"))
        .filter(|close| *close > 0.0)
        .map(|close| close / scale);
    let price = number(data.get("f43"))
        .filter(|price| *price > 0.0)
        .map(|price| price / scale)
        .or(previous_close);
    let Some(price) = price else {
        return Ok(None);
    };
    let volume = number(data.get("f47"))
        .filter(|lots| lots.is_finite() && *lots > 0.0)
        .map(|lots| lots * 100.0);
    let timestamp_ms = number(data.get("f86"))
        .filter(|seconds| *seconds > 0.0)
        .map(|seconds| (seconds as i64).saturating_mul(1_000));
    Ok(Some(QuoteRow {
        price,
        previous_close,
        volume,
        timestamp_ms,
    }))
}

/// Tencent's `q=` key for a mainland stock or index (`sh600519`, `sz300133`, `sh000001`).
/// Eastmoney's sector boards (`BK1222`) have no equivalent here.
pub(super) fn tencent_code(symbol: &str) -> Option<String> {
    let canonical = grammar::eastmoney::canonical(symbol);
    if grammar::eastmoney::is_board(&canonical) {
        return None;
    }
    let (code, exchange) = canonical.split_once('.')?;
    if code.len() != 6 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let prefix = match exchange {
        "SH" => "sh",
        "SZ" => "sz",
        "BJ" => "bj",
        _ => return None,
    };
    Some(format!("{prefix}{code}"))
}

fn symbol_of_tencent(key: &str) -> Option<String> {
    let key = key.trim();
    if key.len() != 8 {
        return None;
    }
    let (prefix, code) = key.split_at(2);
    if !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let exchange = match prefix.to_ascii_lowercase().as_str() {
        "sh" => "SH",
        "sz" => "SZ",
        "bj" => "BJ",
        _ => return None,
    };
    Some(format!("{code}.{exchange}"))
}

fn parse_tencent_timestamp(stamp: &str) -> Option<i64> {
    let stamp = stamp.trim();
    if stamp.len() != 14 || !stamp.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let wall = parse_timestamp(&format!(
        "{}-{}-{} {}:{}:{}",
        &stamp[0..4],
        &stamp[4..6],
        &stamp[6..8],
        &stamp[8..10],
        &stamp[10..12],
        &stamp[12..14]
    ))?;
    Some(SHANGHAI_ZONE.utc_ms(wall))
}

/// Tencent's batched quote answer: `v_sh600519="1~name~code~price~prev_close~open~volume_lots~…
/// ~YYYYMMDDHHMMSS~change~change_percent~high~low~…";`. Names are GBK (decoded lossily); only
/// ASCII numeric fields are read. Keys are this venue's ids, so Eastmoney boards simply stay out.
pub(super) fn parse_tencent_quotes(body: &str) -> HashMap<String, QuoteRow> {
    let mut quotes = HashMap::new();
    for part in body.split(';') {
        let Some((name, value)) = part.trim().split_once('=') else {
            continue;
        };
        let Some(key) = name.trim().strip_prefix("v_") else {
            continue;
        };
        let Some(symbol) = symbol_of_tencent(key) else {
            continue;
        };
        let value = value.trim().trim_matches('"');
        let fields: Vec<&str> = value.split('~').collect();
        if fields.len() <= 30 {
            continue;
        }
        let previous_close = parse_price(fields[4]).filter(|close| *close > 0.0);
        let price = parse_price(fields[3])
            .filter(|price| *price > 0.0)
            .or(previous_close);
        let Some(price) = price else {
            continue;
        };
        let volume = parse_price(fields[6])
            .filter(|lots| lots.is_finite() && *lots > 0.0)
            .map(|lots| lots * 100.0);
        let timestamp_ms = parse_tencent_timestamp(fields[30]);
        quotes.insert(
            symbol,
            QuoteRow {
                price,
                previous_close,
                volume,
                timestamp_ms,
            },
        );
    }
    quotes
}

/// One row of the suggest service's table, its fields as strings.
pub(super) struct SearchRow {
    pub code: String,
    pub name: String,
    pub quote_id: String,
    pub security_type_name: String,
    pub security_type: String,
    pub jys: String,
}

/// The suggest answer's rows: `{"QuotationCodeTable":{"Data":[…]}}`, `Data` null when nothing
/// matched. Its order is the service's own relevance order.
pub(super) fn parse_search(body: &str) -> Result<Vec<SearchRow>, ProviderError> {
    let value = json(DataSource::Eastmoney, body)?;
    let table = value.get("QuotationCodeTable").ok_or_else(|| {
        ProviderError::malformed(DataSource::Eastmoney, "search answer without QuotationCodeTable")
    })?;
    let rows = match table.get("Data") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(rows)) => rows,
        Some(_) => {
            return Err(ProviderError::malformed(
                DataSource::Eastmoney,
                "search Data is not a list",
            ));
        }
    };
    let text = |row: &Value, name: &str| -> String {
        match row.get(name) {
            Some(Value::String(text)) => text.trim().to_owned(),
            Some(Value::Number(number)) => number.to_string(),
            _ => String::new(),
        }
    };
    let mut parsed = Vec::with_capacity(rows.len());
    for row in rows {
        let code = text(row, "Code");
        let name = text(row, "Name");
        if code.is_empty() || name.is_empty() {
            continue;
        }
        parsed.push(SearchRow {
            code,
            name,
            quote_id: text(row, "QuoteID"),
            security_type_name: text(row, "SecurityTypeName"),
            security_type: text(row, "SecurityType"),
            jys: text(row, "JYS"),
        });
    }
    Ok(parsed)
}