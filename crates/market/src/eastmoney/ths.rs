//! 同花顺's public K-line service, the third source for daily candles behind Eastmoney and
//! Tencent (sector boards stay with Eastmoney and the local archive: 同花顺's board indices are a
//! different series, not the same `BK` boards).
//!
//! Two plain JSONP endpoints carry the whole daily history, unadjusted:
//!
//! * `https://d.10jqka.com.cn/v6/line/{code}/01/last.js` — the newest ~140 bars plus a `year`
//!   map naming every year with bars and how many.
//! * `https://d.10jqka.com.cn/v6/line/{code}/01/{year}.js` — that year's bars.
//!
//! The code is `hs_<six digits>` for Shanghai, Shenzhen and Beijing shares and Shenzhen indices
//! (`hs_600519`, `hs_300133`, `hs_920982`, `hs_399001`); Shanghai indices use 同花顺's own code,
//! of which the Shanghai Composite is `hs_1A0001`. A `data` string holds `;`-separated rows
//! `date,open,high,low,close,volume,amount,turnover,…`, volume in shares, oldest first. The
//! endpoint layout follows the public notes of the Apache-2.0 project `simonlin1212/a-stock-data`
//! (adapted, not copied).
//!
//! Years are fetched lazily from newest to oldest until enough bars are held, and each piece is
//! cached for ten minutes, so paging back through a whole history downloads each year once.

use super::wire::USER_AGENT;
use crate::candles::normalize;
use crate::error::{ErrorKind, ProviderError};
use crate::ports::http::{Http, Request};
use degenview_market_core::calendar::parse_timestamp;
use degenview_market_core::market::bucket::SHANGHAI_ZONE;
use degenview_market_core::market::grammar;
use degenview_market_core::{DataSource, Kline, Timeframe};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

const BASE: &str = "https://d.10jqka.com.cn/v6/line";
const THS_HEADERS: [(&str, &str); 3] = [
    ("User-Agent", USER_AGENT),
    ("Referer", "https://q.10jqka.com.cn/"),
    ("Accept", "*/*"),
];
const CACHE_TTL: Duration = Duration::from_secs(600);
/// A short breath between uncached year downloads, so a whole history read at once does not burst
/// through 同花顺's rate limit.
const YEAR_GAP: Duration = Duration::from_millis(60);

struct Entry {
    at: Instant,
    rows: Vec<Kline>,
    /// The years named by `last.js`'s `year` map; empty for a year piece.
    years: Vec<i32>,
}

static CACHE: OnceLock<Mutex<HashMap<String, Arc<Entry>>>> = OnceLock::new();

fn lock_cache() -> MutexGuard<'static, HashMap<String, Arc<Entry>>> {
    CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn cache_lookup(key: &str) -> Option<Arc<Entry>> {
    let cache = lock_cache();
    let entry = cache.get(key)?;
    (entry.at.elapsed() < CACHE_TTL).then(|| entry.clone())
}

#[cfg(test)]
pub(super) fn clear_cache() {
    lock_cache().clear();
}

/// 同花顺's v6 code for an Eastmoney id, or `None` where 同花顺 spells the market another way
/// (sector boards, Shanghai indices other than the Shanghai Composite).
fn ths_code(id: &str) -> Option<String> {
    let canonical = grammar::eastmoney::canonical(id);
    if grammar::eastmoney::is_board(&canonical) {
        return None;
    }
    let (code, exchange) = canonical.split_once('.')?;
    if code.len() != 6 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    match exchange {
        // Shanghai indices share the `000xxx` range with Shenzhen shares, so only the one whose
        // 同花顺 code is known is served; Tencent still covers the rest and local state folds.
        "SH" if code.starts_with("000") => {
            (code == "000001").then(|| "hs_1A0001".to_owned())
        }
        "SH" | "SZ" | "BJ" => Some(format!("hs_{code}")),
        _ => None,
    }
}

/// Whether this symbol and timeframe can be served by the 同花顺 fallback.
pub(super) fn supports(id: &str, base: Timeframe) -> bool {
    base == Timeframe::DAY_1 && ths_code(id).is_some()
}

fn number(text: &str) -> Option<f64> {
    let value: f64 = text.trim().parse().ok()?;
    value.is_finite().then_some(value)
}

/// The rows of a 同花顺 `data` string (`;`-separated `date,open,high,low,close,volume,…`), volume
/// kept in shares.
fn parse_rows(data: &str) -> Vec<Kline> {
    let length = Timeframe::DAY_1.nominal_ms();
    let mut rows = Vec::new();
    for line in data.split(';') {
        let parts: Vec<&str> = line.trim().split(',').collect();
        if parts.len() < 6 {
            continue;
        }
        let date = parts[0].trim();
        if date.len() != 8 {
            continue;
        }
        let stamp = format!("{}-{}-{}", &date[0..4], &date[4..6], &date[6..8]);
        let Some(wall) = parse_timestamp(&stamp) else {
            continue;
        };
        let (Some(open), Some(high), Some(low), Some(close), Some(volume)) = (
            number(parts[1]),
            number(parts[2]),
            number(parts[3]),
            number(parts[4]),
            number(parts[5]),
        ) else {
            continue;
        };
        let open_time = SHANGHAI_ZONE.utc_ms(wall);
        rows.push(Kline {
            open_time,
            close_time: open_time + length - 1,
            open,
            high,
            low,
            close,
            volume,
        });
    }
    rows
}

/// The JSONP body of one `last.js` or `{year}.js` answer.
fn parse_body(body: &str) -> Result<Entry, ProviderError> {
    let Some(start) = body.find('(') else {
        return Err(ProviderError::malformed(
            DataSource::Eastmoney,
            "ths answer is not a jsonp call",
        ));
    };
    let Some(end) = body.rfind(')') else {
        return Err(ProviderError::malformed(
            DataSource::Eastmoney,
            "ths answer is not a jsonp call",
        ));
    };
    if end <= start {
        return Err(ProviderError::malformed(
            DataSource::Eastmoney,
            "ths answer is not a jsonp call",
        ));
    }
    let value: Value = serde_json::from_str(&body[start + 1..end]).map_err(|error| {
        ProviderError::malformed(DataSource::Eastmoney, format!("ths json: {error}"))
    })?;
    let Some(data) = value.get("data") else {
        return Err(ProviderError::new(
            DataSource::Eastmoney,
            ErrorKind::UnknownSymbol,
        ));
    };
    let rows = data.as_str().map(parse_rows).unwrap_or_default();
    let years = value
        .get("year")
        .and_then(Value::as_object)
        .map(|map| {
            map.keys()
                .filter_map(|key| key.parse::<i32>().ok())
                .collect()
        })
        .unwrap_or_default();
    Ok(Entry {
        at: Instant::now(),
        rows,
        years,
    })
}

/// One cached piece from `url`. `key` names it in the cache (`hs_600519` for `last.js`,
/// `hs_600519:2025` for a year).
fn piece(http: &dyn Http, key: &str, url: &str) -> Result<Arc<Entry>, ProviderError> {
    if let Some(hit) = cache_lookup(key) {
        return Ok(hit);
    }
    let body = http.fetch(
        DataSource::Eastmoney,
        &Request::get(url).headers(&THS_HEADERS),
    )?;
    let entry = Arc::new(parse_body(&body)?);
    lock_cache().insert(key.to_owned(), entry.clone());
    Ok(entry)
}

fn count_before(rows: &BTreeMap<i64, Kline>, before: Option<i64>) -> usize {
    match before {
        Some(before) => rows.range(..before).count(),
        None => rows.len(),
    }
}

/// The newest `limit` daily bars before `before` (`None`: the newest ones), from 同花顺.
pub(super) fn fetch(
    http: &dyn Http,
    id: &str,
    base: Timeframe,
    limit: usize,
    before: Option<i64>,
) -> Result<Vec<Kline>, ProviderError> {
    if base != Timeframe::DAY_1 {
        return Err(ProviderError::unsupported(DataSource::Eastmoney, base));
    }
    let Some(code) = ths_code(id) else {
        return Err(ProviderError::new(
            DataSource::Eastmoney,
            ErrorKind::UnknownSymbol,
        ));
    };
    let limit = limit.max(1);
    let recent = piece(
        http,
        &code,
        &format!("{BASE}/{code}/01/last.js"),
    )?;
    let mut merged: BTreeMap<i64, Kline> = recent
        .rows
        .iter()
        .map(|row| (row.open_time, row.clone()))
        .collect();
    let mut years = recent.years.clone();
    years.sort_unstable_by(|left, right| right.cmp(left));
    for year in years {
        if count_before(&merged, before) >= limit {
            break;
        }
        let key = format!("{code}:{year}");
        #[cfg(not(test))]
        if cache_lookup(&key).is_none() {
            std::thread::sleep(YEAR_GAP);
        }
        let piece = piece(http, &key, &format!("{BASE}/{code}/01/{year}.js"))?;
        for row in &piece.rows {
            merged
                .entry(row.open_time)
                .or_insert_with(|| row.clone());
        }
    }
    let rows: Vec<Kline> = merged
        .into_values()
        .filter(|bar| before.is_none_or(|before| bar.open_time < before))
        .collect();
    let mut candles = normalize(rows);
    if candles.len() > limit {
        candles.drain(..candles.len() - limit);
    }
    Ok(candles)
}