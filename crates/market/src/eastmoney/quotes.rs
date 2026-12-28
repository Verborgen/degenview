//! Prices for a watchlist: `push2.eastmoney.com/api/qt/ulist.np/get?secids=1.600519,0.000001`
//! answers every market it knows in one request; an unknown one is left out, and when none is
//! known it answers `rc:102, data:null`, which is every symbol of the batch refused. The price
//! (`f2`) and the previous close (`f18`) are scaled by `f1` decimal places. When the batch
//! endpoint is refused by the network or the server, each symbol is asked for by name through
//! `api/qt/stock/get`, which stays reachable.

use super::Eastmoney;
use super::wire::{
    QUOTE_FIELDS, QUOTE_SINGLE_FIELDS, QUOTE_SINGLE_URL, QUOTE_URL, get, parse_quotes,
    parse_single_quote, secid,
};
use crate::error::ProviderError;
use crate::venue::quotes::{Fetched, Outcome, QuoteRequest, QuoteSource};
use degenview_market_core::exchange::Market;
use degenview_market_core::market::quote::{SourceQuote, VolumeKind};

/// The most markets one `ulist.np` request carries.
const BATCH: usize = 100;

/// Inserts a parsed quote row under its watchlist symbol.
fn insert_row(outcome: &mut Outcome, symbol: String, row: &super::wire::QuoteRow) {
    outcome.quotes.insert(
        symbol,
        SourceQuote {
            price: row.price,
            previous_day_price: row.previous_close,
            volume_24h: row.volume,
            volume_kind: row.volume.map(|_| VolumeKind::Shares),
            timestamp_ms: row.timestamp_ms,
            ..SourceQuote::default()
        },
    );
}

/// Asks `api/qt/stock/get` for one symbol when the batch endpoint fails.
fn fetch_single(
    http: &dyn crate::ports::http::Http,
    symbol: &str,
) -> Result<Option<super::wire::QuoteRow>, ProviderError> {
    let Some(id) = secid(symbol) else {
        return Ok(None);
    };
    let url = format!("{QUOTE_SINGLE_URL}?secid={id}&fields={QUOTE_SINGLE_FIELDS}");
    parse_single_quote(&get(http, &url)?)
}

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
                            insert_row(&mut outcome, symbol, row);
                        } else {
                            outcome.rejected.insert(symbol);
                        }
                    }
                }
                Err(_) => {
                    // The batch endpoint is often refused (TLS reset or WAF) while the single
                    // endpoint works, so price each symbol of this chunk separately. A symbol the
                    // single endpoint does not know is rejected; only transport failures remain
                    // as a batch failure.
                    let mut failed = Vec::new();
                    let mut first_error = None;
                    for symbol in symbols {
                        match fetch_single(self.http.as_ref(), &symbol) {
                            Ok(Some(row)) => insert_row(&mut outcome, symbol, &row),
                            Ok(None) => {
                                outcome.rejected.insert(symbol);
                            }
                            Err(error) => {
                                if first_error.is_none() {
                                    first_error = Some(error);
                                }
                                failed.push(symbol);
                            }
                        }
                    }
                    if let Some(error) = first_error {
                        outcome.failed.push((failed, error));
                    }
                }
            }
        }
        outcome.complete = true;
        Ok(Fetched::from(outcome))
    }
}