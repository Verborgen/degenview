//! Tencent's public K-line service, asked when Eastmoney's own kline endpoint is down, keeps
//! answering short pages or refuses a request.
//!
//! Eastmoney's `push2his.eastmoney.com/api/qt/stock/kline/get` has been seen to answer HTTP 503
//! (or drop the connection) for every caller while its quotes and search still work, and to cut
//! long histories short while it rate-limits. To keep A-share charts complete during such an
//! outage, the venue falls back to Tencent's public kline endpoints for the same unadjusted
//! (`fqt=0`) bars:
//!
//! * daily: `{host}/appstock/app/newfqkline/get?param=sz300133,day,,2026-12-25,640,` — only the
//!   dashed `end` date is honoured; a request returns up to 640 bars at or before it. Longer
//!   histories walk back by date, one piece at a time, back to the listing.
//! * intraday: `{host}/appstock/app/kline/mkline?param=sz300133,m5,,320`
//!
//! One host allows a few hundred requests before it starts answering errors or an empty body;
//! three hosts serve the same data behind independent limits, so a failed host cools down for two
//! minutes and the next one takes over. The hosts, endpoints and volume units follow the public
//! notes of the Apache-2.0 project `simonlin1212/a-stock-data` (adapted, not copied).
//!
//! Tencent writes a daily row `[date, open, close, high, low, volume, …]` and an intraday row
//! `[yyyymmddHHMM, open, close, high, low, volume, …]`. The intraday stamp is the bar's end on the
//! Shanghai clock — the same shape the Eastmoney parser expects. Volume is in lots except for
//! STAR shares (`688`/`689`), which Tencent counts in shares.

use super::wire::{USER_AGENT, day_key, local_day};
use crate::candles::normalize;
use crate::error::{ErrorKind, ProviderError};
use crate::ports::http::{Http, Request};
use degenview_market_core::calendar::parse_timestamp;
use degenview_market_core::market::bucket::SHANGHAI_ZONE;
use degenview_market_core::market::grammar;
use degenview_market_core::{DataSource, Kline, Timeframe};
use serde_json::Value;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Hosts serving the same endpoints behind independent request limits. The first answers directly;
/// the middle one serves under the `ifzqgtimg` path; the last one redirects to another name.
const TENCENT_HOSTS: [&str; 3] = [
    "https://ifzq.gtimg.cn",
    "https://proxy.finance.qq.com/ifzqgtimg",
    "https://web.ifzq.gtimg.cn",
];
const HOST_COOLDOWN: Duration = Duration::from_secs(120);
/// The most daily bars one `newfqkline` request hands back.
const DAILY_PIECE: usize = 640;
/// The most intraday bars `mkline` keeps.
const INTRADAY_COUNT: usize = 320;
/// Enough pieces for every listed day of a company older than a century.
const MAX_DAILY_PIECES: usize = 200;
const TENCENT_HEADERS: [(&str, &str); 3] = [
    ("User-Agent", USER_AGENT),
    ("Accept", "application/json, text/plain, */*"),
    ("Referer", "https://gu.qq.com/"),
];

/// Which hosts currently answer, and which serve the next request. Mutated only outside unit
/// tests: there is one process-wide pool, and a test that fakes an outage must not put a real host
/// on cooldown for the tests that follow.
struct Pool {
    current: usize,
    until: [Option<Instant>; TENCENT_HOSTS.len()],
}

static POOL: OnceLock<Mutex<Pool>> = OnceLock::new();

fn pool() -> &'static Mutex<Pool> {
    POOL.get_or_init(|| {
        Mutex::new(Pool {
            current: 0,
            until: [None; TENCENT_HOSTS.len()],
        })
    })
}

fn lock_pool() -> std::sync::MutexGuard<'static, Pool> {
    pool().lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The order hosts are tried in: the next healthy one first, the others after, cooled ones last.
fn attempt_order() -> Vec<usize> {
    let n = TENCENT_HOSTS.len();
    #[cfg(test)]
    {
        (0..n).collect()
    }
    #[cfg(not(test))]
    {
        let mut pool = lock_pool();
        let now = Instant::now();
        let start = pool.current % n;
        let mut healthy = Vec::with_capacity(n);
        let mut cooled = Vec::new();
        for offset in 0..n {
            let idx = (start + offset) % n;
            match pool.until[idx] {
                Some(until) if until > now => cooled.push(idx),
                _ => {
                    pool.until[idx] = None;
                    healthy.push(idx);
                }
            }
        }
        healthy.extend(cooled);
        healthy
    }
}

/// Remember that `idx` answered, so the next request starts there.
fn note_ok(idx: usize) {
    #[cfg(not(test))]
    {
        let mut pool = lock_pool();
        pool.current = idx;
        pool.until[idx] = None;
    }
    #[cfg(test)]
    let _ = idx;
}

/// Take `idx` out of rotation for [`HOST_COOLDOWN`] and move the next request on to the host
/// after it.
fn note_failed(idx: usize) {
    #[cfg(not(test))]
    {
        let mut pool = lock_pool();
        pool.current = (idx + 1) % TENCENT_HOSTS.len();
        pool.until[idx] = Some(Instant::now() + HOST_COOLDOWN);
    }
    #[cfg(test)]
    let _ = idx;
}

/// Tencent's ticker for an Eastmoney id (`300133.SZ` -> `sz300133`, `920982.BJ` -> `bj920982`).
/// Sector boards have none.
fn tencent_symbol(id: &str) -> Option<String> {
    let canonical = grammar::eastmoney::canonical(id);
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

/// Tencent counts lots (100 shares) everywhere except STAR shares (`688`/`689`), which it counts
/// in shares. The charts hold shares, as Eastmoney's rows are scaled to.
fn volume_scale(symbol: &str) -> f64 {
    let code = symbol.get(2..).unwrap_or(symbol);
    if code.starts_with("688") || code.starts_with("689") {
        1.0
    } else {
        100.0
    }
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

/// The rows of Tencent's `data.<symbol>.<key>` list as candles of `base`. `None` when the body is
/// not a healthy answer for this symbol (a rate-limited or redirected host), so the caller tries
/// another host. An answer that names the symbol and an empty list is healthy: the range is simply
/// older than the listing.
fn parse_rows(
    body: &str,
    symbol: &str,
    base: Timeframe,
    scale: f64,
) -> Option<Vec<Kline>> {
    let value: Value = serde_json::from_str(body).ok()?;
    let code = value.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code != 0 {
        return None;
    }
    let entry = value.get("data")?.get(symbol)?;
    let key = period(base)?;
    let rows = entry.get(key)?.as_array()?;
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
            volume: volume * scale,
        });
    }
    Some(candles)
}

/// One path fetched from whichever host answers it, rotating on failure.
fn rows_from_hosts(
    http: &dyn Http,
    path: &str,
    symbol: &str,
    base: Timeframe,
    scale: f64,
) -> Result<Vec<Kline>, ProviderError> {
    for idx in attempt_order() {
        let url = format!("{}{path}", TENCENT_HOSTS[idx]);
        let answer = http.fetch(
            DataSource::Eastmoney,
            &Request::get(&url).headers(&TENCENT_HEADERS),
        );
        match answer {
            Ok(body) => {
                if let Some(rows) = parse_rows(&body, symbol, base, scale) {
                    note_ok(idx);
                    return Ok(rows);
                }
                note_failed(idx);
            }
            Err(_) => note_failed(idx),
        }
    }
    Err(ProviderError::malformed(
        DataSource::Eastmoney,
        "tencent kline hosts gave no usable answer",
    ))
}

/// A Shanghai day as `newfqkline/get` spells its `end`: `2026-12-25`.
fn dashed_day(day: i64) -> String {
    let key = day_key(day);
    if key.len() == 8 {
        format!("{}-{}-{}", &key[0..4], &key[4..6], &key[6..8])
    } else {
        key
    }
}

/// The newest `limit` daily bars before `before`, from Tencent's public kline service: walk back
/// from the end date one piece of at most [`DAILY_PIECE`] bars at a time, to the listing.
fn fetch_daily(
    http: &dyn Http,
    symbol: &str,
    limit: usize,
    before: Option<i64>,
    now_ms: i64,
) -> Result<Vec<Kline>, ProviderError> {
    let scale = volume_scale(symbol);
    let mut collected: Vec<Kline> = Vec::new();
    let mut end_day = match before {
        Some(before) => local_day(before.saturating_sub(1)),
        None => local_day(now_ms),
    };
    for _ in 0..MAX_DAILY_PIECES {
        if collected.len() >= limit {
            break;
        }
        let want = (limit - collected.len()).min(DAILY_PIECE);
        let end = dashed_day(end_day);
        let path = format!(
            "/appstock/app/newfqkline/get?param={symbol},day,,{end},{want},"
        );
        let rows = rows_from_hosts(http, &path, symbol, Timeframe::DAY_1, scale)?;
        if rows.is_empty() {
            break;
        }
        let page_len = rows.len();
        let rows: Vec<Kline> = match before {
            Some(before) => rows.into_iter().filter(|bar| bar.open_time < before).collect(),
            None => rows,
        };
        let Some(first) = rows.first() else { break };
        let earliest = local_day(first.open_time);
        let oldest_held = collected.first().map(|bar| bar.open_time);
        match oldest_held {
            Some(oldest) => {
                let older: Vec<Kline> = rows
                    .into_iter()
                    .filter(|bar| bar.open_time < oldest)
                    .collect();
                collected.splice(0..0, older);
            }
            None => collected = rows,
        }
        // A piece shorter than asked means the listing is inside it (or just before it).
        if page_len < want {
            break;
        }
        let next = earliest - 1;
        if next >= end_day {
            break;
        }
        end_day = next;
    }
    let mut candles = normalize(collected);
    if candles.len() > limit {
        candles.drain(..candles.len() - limit);
    }
    Ok(candles)
}

/// The newest `limit` intraday bars before `before`. Tencent's `mkline` only keeps the newest
/// [`INTRADAY_COUNT`] bars of a length, so one request is asked and cut to the cursor.
fn fetch_intraday(
    http: &dyn Http,
    symbol: &str,
    base: Timeframe,
    limit: usize,
    before: Option<i64>,
) -> Result<Vec<Kline>, ProviderError> {
    let scale = volume_scale(symbol);
    let period = period(base).ok_or_else(|| ProviderError::unsupported(DataSource::Eastmoney, base))?;
    let path = format!(
        "/appstock/app/kline/mkline?param={symbol},{period},,{INTRADAY_COUNT}"
    );
    let rows = rows_from_hosts(http, &path, symbol, base, scale)?;
    let mut rows: Vec<Kline> = match before {
        Some(before) => rows.into_iter().filter(|bar| bar.open_time < before).collect(),
        None => rows,
    };
    let mut candles = normalize(std::mem::take(&mut rows));
    if candles.len() > limit {
        candles.drain(..candles.len() - limit);
    }
    Ok(candles)
}

/// The newest `limit` bars before `before` (`None`: the newest ones), from Tencent's public kline
/// service.
pub(super) fn fetch(
    http: &dyn Http,
    id: &str,
    base: Timeframe,
    limit: usize,
    before: Option<i64>,
    now_ms: i64,
) -> Result<Vec<Kline>, ProviderError> {
    let Some(symbol) = tencent_symbol(id) else {
        return Err(ProviderError::new(
            DataSource::Eastmoney,
            ErrorKind::UnknownSymbol,
        ));
    };
    if period(base).is_none() {
        return Err(ProviderError::unsupported(DataSource::Eastmoney, base));
    }
    let limit = limit.max(1);
    if base == Timeframe::DAY_1 {
        fetch_daily(http, &symbol, limit, before, now_ms)
    } else {
        fetch_intraday(http, &symbol, base, limit, before)
    }
}