//! Eastmoney's candles kept on this computer (`candle-archive.sqlite`), so that a chart of a
//! watchlist market still draws when `push2his.eastmoney.com` is down — the outage the venue has
//! been seen to suffer for hours, during which Tencent's fallback covers shares and indices but
//! has nothing for Eastmoney's sector boards (`BK1222`).
//!
//! Every live answer is stored under the market and the charted length it was asked for. When
//! Eastmoney (and its fallback) cannot answer, or answers nothing for a page older than it
//! reaches, the kept candles for the request are given instead: the same length when it was kept
//! itself, else folded from the kept base length on the venue's grid (weeks, months, quarters and
//! years from days; 45m, 2h and other folds from the minutes they are made of).
//!
//! [`Eastmoney::keep_history`] is the fill the app's background thread runs for every symbol in
//! the watchlist: the whole daily history (walked back page by page, so a server-side cap on rows
//! per request still ends at the listing day) and, for a sector board, the minute lengths it
//! charts. A later fill asks Eastmoney for the newest daily page only and upserts it, which keeps
//! the half-hourly refresh to one request per market.

use super::Eastmoney;
use super::klines::{PAGING, eastmoney_candles};
use crate::candles::{market_plan, normalize};
use crate::error::ProviderError;
use crate::ports::archive::{Coverage, Series};
use crate::venue::candles::{CandleRequest, Span};
use degenview_market_core::market::grammar::eastmoney;
use degenview_market_core::{DataSource, Kline, Timeframe, VenueSymbol};

/// What one [`Eastmoney::keep_history`] stored.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Kept {
    /// Daily candles stored.
    pub daily: usize,
    /// Minute candles stored (sector boards only).
    pub minutes: usize,
}

/// The minute lengths a sector board's history is kept in, beside its days.
const BOARD_MINUTES: [Timeframe; 5] = [
    Timeframe::MINUTE_1,
    Timeframe::MINUTE_5,
    Timeframe::MINUTE_15,
    Timeframe::MINUTE_30,
    Timeframe::HOUR_1,
];

/// The newest minute bars one request asks for when keeping a board's intraday history: one page,
/// which for Eastmoney's short intraday history is all of it.
const MINUTE_KEEP: usize = 1_000;

/// The newest daily bars one refresh asks for: one page, enough to hold whatever days passed since
/// the last fill (a refresh is due every half hour).
const DAILY_REFRESH: usize = 1_000;

/// The archive's name for `symbol`'s candles of `length`.
fn series(symbol: &str, length: Timeframe) -> Series {
    Series {
        source: DataSource::Eastmoney,
        symbol: symbol.to_owned(),
        length,
    }
}

impl Eastmoney {
    /// Downloads the daily history of `symbol` into the local candle archive and, for a sector
    /// board, its minute histories as well. The first fill walks the whole history back page by
    /// page until Eastmoney has no older row — a server-side cap on rows per request ends at the
    /// listing day rather than cutting history short. A later fill (the archive already records a
    /// covered span) asks for the newest daily page only and upserts it; the recorded span then
    /// stretches to now.
    ///
    /// Only Eastmoney's own answers are kept: a network failure is returned, never replaced by
    /// Tencent's shorter fallback, so a fill either extends the kept history or fails and is
    /// retried.
    pub fn keep_history(&self, symbol: &str) -> Result<Kept, ProviderError> {
        let symbol = VenueSymbol::new(DataSource::Eastmoney, symbol);
        let id = symbol.as_str();
        let now = self.clock.now_ms();
        let daily_key = series(id, Timeframe::DAY_1);
        let covered = self.archive.coverage(&daily_key).ok().flatten();
        let mut kept = Kept::default();
        let (daily, coverage) = match covered {
            Some(span) => {
                let request = CandleRequest::latest(&symbol, Timeframe::DAY_1, DAILY_REFRESH);
                let fresh = eastmoney_candles(self.http.as_ref(), &*self.clock, now, &request)?;
                (
                    fresh,
                    Coverage {
                        start_ms: span.start_ms,
                        end_ms: now,
                    },
                )
            }
            None => {
                let request = CandleRequest::latest(&symbol, Timeframe::DAY_1, PAGING.max_candles);
                let full = eastmoney_candles(self.http.as_ref(), &*self.clock, now, &request)?;
                let Some(first) = full.first().map(|candle| candle.open_time) else {
                    return Err(ProviderError::malformed(
                        DataSource::Eastmoney,
                        "the daily history came back empty",
                    ));
                };
                (
                    full,
                    Coverage {
                        start_ms: first,
                        end_ms: now,
                    },
                )
            }
        };
        let daily = normalize(daily);
        if !daily.is_empty() {
            self.archive
                .store(&daily_key, &daily, Some(coverage))
                .map_err(|error| ProviderError::archive(DataSource::Eastmoney, error))?;
            kept.daily = daily.len();
        }
        if !eastmoney::is_board(id) {
            return Ok(kept);
        }
        for timeframe in BOARD_MINUTES {
            let request = CandleRequest::latest(&symbol, timeframe, MINUTE_KEEP);
            let candles = eastmoney_candles(self.http.as_ref(), &*self.clock, now, &request)?;
            if candles.is_empty() {
                continue;
            }
            self.archive
                .store(&series(id, timeframe), &candles, None)
                .map_err(|error| ProviderError::archive(DataSource::Eastmoney, error))?;
            kept.minutes += candles.len();
        }
        Ok(kept)
    }

    /// The answer of a candle fetch once the live attempt `live` is known: a live answer is
    /// stored for the next outage, and a failed or empty one is answered from the archive.
    pub(super) fn answer_with_archive(
        &self,
        request: &CandleRequest<'_>,
        live: Result<Vec<Kline>, ProviderError>,
    ) -> Result<Vec<Kline>, ProviderError> {
        match live {
            Ok(candles) if !candles.is_empty() => {
                // A failure to write never fails the chart: the candles asked for are here.
                let _ = self
                    .archive
                    .store(&series(request.symbol.as_str(), request.timeframe), &candles, None);
                Ok(candles)
            }
            // An empty live answer (a page older than a fallback reaches, say) may still be kept.
            Ok(empty) => Ok(self
                .archived(request)
                .filter(|kept| !kept.is_empty())
                .unwrap_or(empty)),
            Err(error) => match self.archived(request) {
                Some(kept) if !kept.is_empty() => Ok(kept),
                _ => Err(error),
            },
        }
    }

    /// The kept candles `request` names, or `None` when nothing kept answers it.
    fn archived(&self, request: &CandleRequest<'_>) -> Option<Vec<Kline>> {
        let symbol = request.symbol.as_str();
        let (start_ms, end_ms, max) = match request.span {
            Span::Latest(count) => (i64::MIN, i64::MAX, count),
            Span::Between {
                start_ms,
                end_ms,
                max,
            } => (start_ms, end_ms, max),
        };
        if let Ok(kept) = self
            .archive
            .candles(&series(symbol, request.timeframe), start_ms, end_ms, max)
            && !kept.is_empty()
        {
            return Some(kept);
        }
        // A length not kept itself (a week, a month, a quarter, 45m, 2h) is made from the kept
        // length it folds from, when that one is there.
        let plan = market_plan(request.symbol, request.timeframe).ok()?;
        if plan.is_native() {
            return None;
        }
        let base_end = match request.span {
            Span::Latest(_) => i64::MAX,
            Span::Between { end_ms, .. } => end_ms,
        };
        let base = self
            .archive
            .candles(&series(symbol, plan.base()), i64::MIN, base_end, usize::MAX)
            .ok()?;
        if base.is_empty() {
            return None;
        }
        let folded = plan.fold(base, false);
        let selected: Vec<Kline> = match request.span {
            Span::Latest(count) => {
                let skip = folded.len().saturating_sub(count);
                folded[skip..].to_vec()
            }
            Span::Between {
                start_ms,
                end_ms,
                max,
            } => {
                let mut in_range: Vec<Kline> = folded
                    .into_iter()
                    .filter(|candle| candle.open_time >= start_ms && candle.open_time < end_ms)
                    .collect();
                let skip = in_range.len().saturating_sub(max);
                in_range.drain(..skip);
                in_range
            }
        };
        (!selected.is_empty()).then_some(selected)
    }
}