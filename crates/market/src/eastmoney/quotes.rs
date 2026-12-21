//! Prices for a watchlist: `push2.eastmoney.com/api/qt/ulist.np/get?secids=1.600519,0.000001`
//! answers every market it knows in one request; an unknown one is left out, and when none is
//! known it answers `rc:102, data:null`, which is every symbol of the batch refused. The price
//! (`f2`) and the previous close (`f18`) are scaled by `f1` decimal places.

use super::Eastmoney;
use super::wire::{QUOTE_FIELDS, QUOTE_URL, get, parse_quotes, secid};
use crate::error::ProviderError;
use crate::venue::quotes::{Fetched, Outcome, QuoteRequest, QuoteSource};
use degenview_market_core::exchange::Market;
use degenview_market_core::market::quote::SourceQuote;

/// The most markets one `ulist.np` request carries.
const BATCH: usize = 100;

impl QuoteSource for Eastmoney {
    fn batch_size(&self, _: Market) -> usize {
        BATCH
    }

    fn fetch_quotes(&self, _: Market, requests: &[QuoteRequest]) -> Result<Fetched, ProviderError> {
        let mut outcome = Outcome::default();
        for chunk in requests.chunks(BATCH) {
            let mut symbols = Vec::with_capacity(chunk.len());
            let mut secids = Vec::with_capacity(chunk.len());
            for request in chunk {
                let symbol = request.symbol.as_str().to_owned();
                match secid(&symbol) {
                    Some(id) => {
                        secids.push(id);
                        symbols.push(symbol);
                    }
                    None => {
                        outcome.rejected.insert(symbol);
                    }
                }
            }
            if secids.is_empty() {
                continue;
            }
            let url = format!("{QUOTE_URL}?secids={}&fields={QUOTE_FIELDS}", secids.join(","));
            match get(self.http.as_ref(), &url).and_then(|body| parse_quotes(&body)) {
                Ok(rows) => {
                    for symbol in symbols {
                        if let Some(row) = rows.get(&symbol) {
                            outcome.quotes.insert(
                                symbol,
                                SourceQuote {
                                    price: row.price,
                                    previous_day_price: row.previous_close,
                                    timestamp_ms: row.timestamp_ms,
                                    ..SourceQuote::default()
                                },
                            );
                        } else {
                            outcome.rejected.insert(symbol);
                        }
                    }
                }
                Err(error) => outcome.failed.push((symbols, error)),
            }
        }
        outcome.complete = true;
        Ok(Fetched::from(outcome))
    }
}