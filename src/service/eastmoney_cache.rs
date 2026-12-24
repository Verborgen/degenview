//! The background fill of Eastmoney's watchlist candles into the local archive: while the app
//! runs, every market the watchlist holds from Eastmoney — a sector board (`BK1222`), a share, an
//! index — has its whole daily history downloaded into `candle-archive.sqlite` (`Eastmoney::
//! keep_history`), and a sector board its minute histories as well. The Eastmoney venue answers
//! from that archive when `push2his.eastmoney.com` is unreachable (see `degenview_market::
//! eastmoney::keep`), which keeps a board's chart drawing through an outage that Tencent's
//! fallback cannot cover.
//!
//! Adding a market to the watchlist is enough: the thread reads the watchlist from the app's
//! store every few seconds and fills what has no kept history yet. A kept daily history is
//! downloaded again every half hour so the newest day is there, and a fill that cannot reach
//! Eastmoney is tried again after a minute. Nothing here is ever synced or sent anywhere: the
//! archive is a file of this computer only.
//!
//! The thread runs in the app, not in the alert agent, and stops with it.

use crate::model::watchlist::Watchlist;
use crate::service::wiring;
use crate::store::SharedStore;
use degenview_market::ports::archive::{CandleArchive, Series};
use degenview_market_core::lock::lock;
use degenview_market_core::{DataSource, Timeframe};
use std::collections::HashSet;
use std::time::{Duration, Instant};

/// How often the thread looks at the watchlist and at what is due for a refresh.
const TICK: Duration = Duration::from_secs(5);
/// How long after launch the first fill begins, so it never competes with the first charts.
const START_DELAY: Duration = Duration::from_secs(3);
/// How long a kept daily history counts as fresh before it is downloaded again (the fill upserts
/// the newest rows, adding the day's new candle and repairing the latest one).
const REFRESH: Duration = Duration::from_secs(30 * 60);
/// How long to wait after Eastmoney could not be reached before trying again.
const RETRY: Duration = Duration::from_secs(60);
/// The pause between two markets, so a long watchlist is not asked in one burst.
const GAP: Duration = Duration::from_millis(200);

/// Starts the fill's thread.
pub fn launch(store: SharedStore) {
    let _ = std::thread::Builder::new()
        .name("eastmoney-watchlist-archive".to_owned())
        .spawn(move || {
            std::thread::sleep(START_DELAY);
            let mut retry_at: Option<Instant> = None;
            loop {
                if retry_at.is_none_or(|at| Instant::now() >= at) {
                    retry_at = fill_due(&store).err().map(|()| Instant::now() + RETRY);
                }
                std::thread::sleep(TICK);
            }
        });
}

/// One look: imports every watchlist sector board the Eastmoney desktop client has downloaded on
/// this computer, then downloads every remaining Eastmoney market whose kept history is missing or
/// stale, one at a time. `Err(())` when Eastmoney could not be reached, so the caller waits before
/// trying again.
fn fill_due(store: &SharedStore) -> Result<(), ()> {
    let archive = wiring::archive::shared();
    let symbols = watchlist_symbols(store);
    let boards: Vec<String> = symbols
        .iter()
        .filter(|symbol| DataSource::Eastmoney.is_eastmoney_board(symbol))
        .cloned()
        .collect();
    let locally_synced = if boards.is_empty() {
        HashSet::new()
    } else {
        let report = crate::service::eastmoney_local::sync_boards(&boards, false);
        // If the archive was emptied while the process kept its file fingerprint, the cached
        // "already synced" answer would leave the board blank: force a re-read in that case.
        let report = if report
            .boards
            .iter()
            .any(|board| board.has_data() && !has_daily(archive.as_ref(), &board.symbol))
        {
            crate::service::eastmoney_local::sync_boards(&boards, true)
        } else {
            report
        };
        report
            .boards
            .into_iter()
            .filter(|board| board.has_data())
            .map(|board| board.symbol)
            .collect::<HashSet<_>>()
    };
    for symbol in symbols {
        if locally_synced.contains(&symbol) || is_fresh(archive.as_ref(), &symbol) {
            continue;
        }
        if wiring::venues().eastmoney.keep_history(&symbol).is_err() {
            return Err(());
        }
        std::thread::sleep(GAP);
    }
    Ok(())
}

/// Whether the archive holds any daily candles for `symbol`.
fn has_daily(archive: &dyn CandleArchive, symbol: &str) -> bool {
    let daily = Series {
        source: DataSource::Eastmoney,
        symbol: symbol.to_owned(),
        length: Timeframe::DAY_1,
    };
    matches!(
        archive.candles(&daily, i64::MIN, i64::MAX, 1),
        Ok(candles) if !candles.is_empty()
    )
}

/// The Eastmoney markets every watchlist holds, in order, each once. Portfolio cards are not
/// markets and are left out.
fn watchlist_symbols(store: &SharedStore) -> Vec<String> {
    let lists = match lock(store).documents_strict::<Watchlist>("watchlist") {
        Ok(lists) => lists,
        Err(_) => return Vec::new(),
    };
    let mut seen = HashSet::new();
    let mut symbols = Vec::new();
    for list in &lists {
        for item in list.instruments() {
            if item.card.is_some() || item.instrument.source != DataSource::Eastmoney {
                continue;
            }
            let symbol = item.instrument.canonical_symbol();
            if seen.insert(symbol.clone()) {
                symbols.push(symbol);
            }
        }
    }
    symbols
}

/// Whether the archive already holds a fresh fill of `symbol`: its daily history downloaded
/// within [`REFRESH`] and, for a sector board, its minute histories there as well.
fn is_fresh(archive: &dyn CandleArchive, symbol: &str) -> bool {
    let fresh = |length: Timeframe| {
        let series = Series {
            source: DataSource::Eastmoney,
            symbol: symbol.to_owned(),
            length,
        };
        archive
            .coverage(&series)
            .ok()
            .flatten()
            .is_some_and(|coverage| {
                let age = crate::clock::now_ms().saturating_sub(coverage.end_ms);
                age < REFRESH.as_millis() as i64
            })
    };
    if !fresh(Timeframe::DAY_1) {
        return false;
    }
    if !DataSource::Eastmoney.is_eastmoney_board(symbol) {
        return true;
    }
    let kept = Series {
        source: DataSource::Eastmoney,
        symbol: symbol.to_owned(),
        length: Timeframe::MINUTE_15,
    };
    matches!(
        archive.candles(&kept, i64::MIN, i64::MAX, 1),
        Ok(candles) if !candles.is_empty()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use degenview_market::ports::archive::{Coverage, Error as ArchiveError, Merge};
    use degenview_market_core::Kline;
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Kept {
        coverage: Mutex<HashMap<Series, Coverage>>,
        candles: Mutex<HashMap<Series, Vec<Kline>>>,
    }

    impl CandleArchive for Kept {
        fn candles(
            &self,
            series: &Series,
            _start_ms: i64,
            _end_ms: i64,
            _max: usize,
        ) -> Result<Vec<Kline>, ArchiveError> {
            Ok(self
                .candles
                .lock()
                .unwrap()
                .get(series)
                .cloned()
                .unwrap_or_default())
        }

        fn store(
            &self,
            _series: &Series,
            _candles: &[Kline],
            _downloaded: Option<Coverage>,
        ) -> Result<(), ArchiveError> {
            Ok(())
        }

        fn merge(
            &self,
            _series: &Series,
            _open_time: i64,
            _merge: &mut Merge<'_>,
        ) -> Result<(), ArchiveError> {
            Ok(())
        }

        fn coverage(&self, series: &Series) -> Result<Option<Coverage>, ArchiveError> {
            Ok(self.coverage.lock().unwrap().get(series).copied())
        }
    }

    fn key(symbol: &str, length: Timeframe) -> Series {
        Series {
            source: DataSource::Eastmoney,
            symbol: symbol.to_owned(),
            length,
        }
    }

    fn candle() -> Kline {
        Kline {
            open_time: 0,
            close_time: 1,
            open: 1.0,
            high: 1.0,
            low: 1.0,
            close: 1.0,
            volume: 1.0,
        }
    }

    #[test]
    fn a_kept_history_is_fresh_for_half_an_hour_and_a_board_needs_its_minutes_too() {
        let archive = Kept::default();
        let now = crate::clock::now_ms();
        for symbol in ["600519.SH", "BK1222"] {
            archive.coverage.lock().unwrap().insert(
                key(symbol, Timeframe::DAY_1),
                Coverage {
                    start_ms: 0,
                    end_ms: now,
                },
            );
        }
        assert!(is_fresh(&archive, "600519.SH"));
        // A board without its minute history is not fresh: the fill keeps them together.
        assert!(!is_fresh(&archive, "BK1222"));
        archive
            .candles
            .lock()
            .unwrap()
            .insert(key("BK1222", Timeframe::MINUTE_15), vec![candle()]);
        assert!(is_fresh(&archive, "BK1222"));

        // Half an hour later the days are downloaded again.
        archive.coverage.lock().unwrap().insert(
            key("600519.SH", Timeframe::DAY_1),
            Coverage {
                start_ms: 0,
                end_ms: now - REFRESH.as_millis() as i64 - 1,
            },
        );
        assert!(!is_fresh(&archive, "600519.SH"));
        assert!(!is_fresh(&archive, "000001.SZ"), "never kept is not fresh");
    }
}