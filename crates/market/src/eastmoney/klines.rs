//! Eastmoney's candles: `push2his.eastmoney.com/api/qt/stock/kline/get` takes one market at a
//! time (`secid=1.600519`) and a period `klt` (1, 5, 15, 30 and 60 minutes, 101 days), with no
//! adjustment (`fqt=0`), rows oldest first.
//!
//! Daily rows run back to the listing; a request names `end` (inclusive, the Shanghai date) and
//! `lmt`, the newest that many rows up to it, with `beg=0` (this endpoint refuses a `lmt` without
//! `beg` and `end`: `rc:102`). Intraday history is shorter: one-minute bars answer only the latest
//! trading day (whatever window is asked), and five- to sixty-minute bars reach back about a
//! month or two. An intraday window is asked by date (`beg` to `end`, with a large `lmt`) and cut
//! to the bars opening before the cursor, newest `limit` kept.
//!
//! Weeks and months are not asked from the API (`102`/`103` stamp the period's last trading day
//! rather than its open), so they fold from days on the venue's grid.

use super::fallback;
use super::ths;
use super::wire::{KLINE_URL, day_key, get, local_day, parse_klines, secid};
use super::Eastmoney;
use crate::candles::normalize;
use crate::error::{ErrorKind, ProviderError};
use crate::kline_endpoint::{self, KlineEndpoint};
use crate::paging::{HistoryStart, Paging};
use crate::ports::clock::Clock;
use crate::ports::http::Http;
use crate::venue::candles::{CandleRequest, CandleSource};
use degenview_market_core::{DataSource, Kline, Timeframe};
use std::time::Duration;

/// The most bars one request asks for. Daily rows are capped here too: a page is far smaller than
/// the history and paging asks for what is still missing.
const MAX_PER_PAGE: usize = 1_000;

pub(super) const PAGING: Paging = Paging {
    page: MAX_PER_PAGE,
    // A long daily history pages back through years; folded timeframes need more base bars than
    // one page for weeks, months and years.
    max_candles: 20_000,
    pause: Duration::ZERO,
    history_start: HistoryStart::ShortPage,
};

/// Eastmoney's `klt` period for each candle length this venue serves itself.
fn klt(base: Timeframe) -> Option<&'static str> {
    match base {
        Timeframe::MINUTE_1 => Some("1"),
        Timeframe::MINUTE_5 => Some("5"),
        Timeframe::MINUTE_15 => Some("15"),
        Timeframe::MINUTE_30 => Some("30"),
        Timeframe::HOUR_1 => Some("60"),
        Timeframe::DAY_1 => Some("101"),
        _ => None,
    }
}

struct Klines<'a> {
    http: &'a dyn Http,
    clock: &'a dyn Clock,
    /// Whether a failed Eastmoney request may be answered by Tencent's fallback.
    fallback: bool,
}

impl KlineEndpoint for Klines<'_> {
    const SOURCE: DataSource = DataSource::Eastmoney;
    const PAGING: Paging = PAGING;

    fn page(
        &self,
        id: &str,
        base: Timeframe,
        limit: usize,
        before: Option<i64>,
    ) -> Result<Vec<Kline>, ProviderError> {
        let Some(secid) = secid(id) else {
            return Err(ProviderError::new(
                DataSource::Eastmoney,
                ErrorKind::UnknownSymbol,
            ));
        };
        let Some(klt) = klt(base) else {
            return Err(ProviderError::unsupported(DataSource::Eastmoney, base));
        };
        let limit = limit.max(1);
        let now = self.clock.now_ms();
        // The Shanghai date of the last instant before the cursor: a daily row opening on that
        // date and an intraday bar inside it both open before `before`.
        let (beg, end) = if base == Timeframe::DAY_1 {
            let last = before.map_or(now, |before| before.saturating_sub(1));
            ("0".to_owned(), day_key(local_day(last)))
        } else {
            match before {
                Some(before) => {
                    let end_day = local_day(before.saturating_sub(1));
                    // A trading day holds 240 minutes (four hours: 09:30 to 11:30 and 13:00 to
                    // 15:00). Ask twice the calendar days needed, plus a week for weekends and
                    // holidays.
                    let minutes = base.nominal_ms() / 60_000;
                    let bars_per_day = (240 / minutes.max(1)).max(1);
                    let trading_days = ((limit as i64) + bars_per_day - 1) / bars_per_day;
                    let span = trading_days * 2 + 10;
                    (day_key(end_day - span), day_key(end_day))
                }
                None => ("0".to_owned(), "20500101".to_owned()),
            }
        };
        // `lmt` bounds a daily page. For an intraday window it is set far above what the window
        // can hold: the service ignores it beyond the history it keeps.
        let lmt = if base == Timeframe::DAY_1 {
            limit.to_string()
        } else {
            "100000".to_owned()
        };
        let url = format!(
            "{KLINE_URL}?secid={secid}&fields1=f1,f2,f3,f4,f5,f6&fields2=f51,f52,f53,f54,f55,f56&klt={klt}&fqt=0&beg={beg}&end={end}&lmt={lmt}"
        );
        let body = match get(self.http, &url) {
            Ok(body) => body,
            Err(error) => {
                if self.fallback {
                    if let Some(candles) =
                        backup_candles(self.http, id, base, limit, before, now)
                    {
                        return Ok(candles);
                    }
                }
                return Err(error);
            }
        };
        let mut candles = match parse_klines(&body, base) {
            Ok(rows) => normalize(rows),
            Err(error) => {
                if self.fallback {
                    if let Some(candles) =
                        backup_candles(self.http, id, base, limit, before, now)
                    {
                        return Ok(candles);
                    }
                }
                return Err(error);
            }
        };
        if let Some(before) = before {
            candles.retain(|candle| candle.open_time < before);
        }
        if candles.len() > limit {
            candles.drain(..candles.len() - limit);
        }
        // Eastmoney can answer with fewer rows than it holds while it throttles. A page that
        // comes back short is either the listing or such a cut; a backup holding more bars for the
        // same cursor settles it — a listing ends there in every source.
        if self.fallback && candles.len() < limit {
            if let Some(alternative) = backup_candles(self.http, id, base, limit, before, now) {
                if alternative.len() > candles.len() {
                    candles = alternative;
                }
            }
        }
        Ok(candles)
    }
}

/// The backup chain behind Eastmoney: Tencent's public kline (three rotating hosts, daily history
/// walked back to the listing), then 同花顺's daily series. `None` when neither has anything to
/// add: no supported market, or Tencent answered that no bar exists that old.
fn backup_candles(
    http: &dyn Http,
    id: &str,
    base: Timeframe,
    limit: usize,
    before: Option<i64>,
    now_ms: i64,
) -> Option<Vec<Kline>> {
    if fallback::supports(id, base) {
        match fallback::fetch(http, id, base, limit, before, now_ms) {
            Ok(candles) if !candles.is_empty() => return Some(candles),
            // Tencent answered and has nothing older: the listing is here or before it.
            Ok(_) => return None,
            Err(_) => {}
        }
    }
    if ths::supports(id, base) {
        if let Ok(candles) = ths::fetch(http, id, base, limit, before) {
            if !candles.is_empty() {
                return Some(candles);
            }
        }
    }
    None
}

impl CandleSource for Eastmoney {
    fn fetch_candles(&self, request: &CandleRequest<'_>) -> Result<Vec<Kline>, ProviderError> {
        let now = self.clock.now_ms();
        let live = live_candles(self.http.as_ref(), &*self.clock, now, request);
        self.answer_with_archive(request, live)
    }
}

/// What Eastmoney answers to `request` as of `now_ms`, before the local archive is consulted:
/// its kline endpoint, Tencent's fallback for shares and indices, and the fold plan of the
/// venue. This is the chart's live path.
pub(super) fn live_candles(
    http: &dyn Http,
    clock: &dyn Clock,
    now_ms: i64,
    request: &CandleRequest<'_>,
) -> Result<Vec<Kline>, ProviderError> {
    kline_endpoint::candles(
        &Klines {
            http,
            clock,
            fallback: true,
        },
        now_ms,
        request,
    )
}

/// What Eastmoney itself answers to `request` as of `now_ms`, with no Tencent fallback and no
/// archive: the archive fill's path, so a shorter fallback answer can never pass for the market's
/// whole history.
pub(super) fn eastmoney_candles(
    http: &dyn Http,
    clock: &dyn Clock,
    now_ms: i64,
    request: &CandleRequest<'_>,
) -> Result<Vec<Kline>, ProviderError> {
    kline_endpoint::candles(
        &Klines {
            http,
            clock,
            fallback: false,
        },
        now_ms,
        request,
    )
}