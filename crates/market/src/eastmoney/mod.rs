//! Eastmoney (东方财富) for the Shanghai, Shenzhen and Beijing exchanges' A shares and indices
//! and Eastmoney's own sector boards (`BK1222`), with no key. Candles come from the public kline API (`push2his.eastmoney.com`, cut on the
//! Shanghai clock), search from the suggest service (`searchapi.eastmoney.com`), and watchlist
//! prices from the batched list endpoint (`push2.eastmoney.com`). When the kline endpoint is
//! unavailable (HTTP 5xx or a dropped connection), answers a malformed body or cuts a history
//! short, candles fall back to Tencent's public kline service (unadjusted bars, same Shanghai
//! timestamps, three rotating hosts, daily history walked back piece by piece to the listing)
//! for shares and indices, then to 同花顺's public daily series (`ths`); a sector board — which
//! neither quotes as the same series — falls back to the candles kept on this computer
//! (`candle-archive.sqlite`, see `keep`). Every live answer is kept there too, so charts keep
//! drawing through an Eastmoney outage.
//!
//! The venue asks the hosts as a browser on their own quote page does. Both `push2` hosts have
//! been seen to refuse requests from networks whose DNS resolves them to an IPv6 address first
//! (the TLS connection is reset); the HTTP transport resolves addresses itself and falls back
//! from IPv6 to IPv4, so a network with a working IPv4 route reaches them.

mod fallback;
mod keep;
mod klines;
mod quotes;
mod search;
#[cfg(test)]
mod tests;
mod ths;
mod wire;

use super::ports::archive::CandleArchive;
use super::ports::clock::Clock;
use super::ports::context::MarketContext;
use super::ports::http::Http;
use super::venue::Venue;
use super::venue::candles::Candles;
use super::venue::info::{Caching, VenueInfo};
use super::venue::quotes::QuoteSource;
use super::venue::search::SymbolSearch;
use degenview_market_core::DataSource;
use std::sync::Arc;
use std::time::Duration;

pub struct Eastmoney {
    http: Arc<dyn Http>,
    clock: Arc<dyn Clock>,
    archive: Arc<dyn CandleArchive>,
}

impl Eastmoney {
    pub fn new(context: &MarketContext) -> Self {
        Self {
            http: context.http.clone(),
            clock: context.clock.clone(),
            archive: context.archive.clone(),
        }
    }
}

static INFO: VenueInfo = VenueInfo {
    id: DataSource::Eastmoney,
    caching: Caching::Always(Duration::ZERO),
    pace: None,
};

impl Venue for Eastmoney {
    fn info(&self) -> &'static VenueInfo {
        &INFO
    }

    fn candles(&self) -> Candles<'_> {
        Candles::Ranged(self)
    }

    fn search(&self) -> &dyn SymbolSearch {
        self
    }

    fn quotes(&self) -> Option<&dyn QuoteSource> {
        Some(self)
    }
}