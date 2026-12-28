//! Prices for a watchlist: `push2.eastmoney.com/api/qt/ulist.np/get?secids=1.600519,0.000001`
//! answers every market it knows in one request; an unknown one is left out, and when none is
//! known it answers `rc:102, data:null`, which is every symbol of the batch refused. The price
//! (`f2`) and the previous close (`f18`) are scaled by `f1` decimal places. When the batch
//! endpoint is refused by the network or the server, each symbol is asked for by name through
//! `api/qt/stock/get`, which stays reachable.

use super::Eastmoney;
use super::wire::{
    QUOTE_FIELDS, QUOTE_SINGLE_FIELDS, QUOTE_SINGLE_URL, QUOTE_TENCENT_URL, QUOTE_URL,
    TENCENT_HEADERS, get, parse_quotes, parse_single_quote, parse_tencent_quotes, secid,
    tencent_code,
};
use crate::error::ProviderError;
use crate::ports::archive::Series;
use crate::ports::http::{Http, Request};
use crate::venue::quotes::{Fetched, Outcome, QuoteRequest, QuoteSource};
use degenview_market_core::exchange::Market;
use degenview_market_core::market::quote::{SourceQuote, VolumeKind};
use degenview_market_core::{DataSource, Timeframe};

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

impl Eastmoney {
    /// A sector board's quote read from the local daily archive when every quote host is down:
    /// the newest kept daily close, previous close and volume. Only candles kept for Eastmoney
    /// itself are used, so this never invents a quote.
    fn archived_quote(&self, symbol: &str) -> Option<super::wire::QuoteRow> {
        if !degenview_market_core::market::grammar::eastmoney::is_board(symbol) {
            return None;
        }
        let key = Series {
            source: DataSource::Eastmoney,
            symbol: symbol.to_owned(),
            length: Timeframe::DAY_1,
        };
        let candles = self.archive.candles(&key, i64::MIN, i64::MAX, 2).ok()?;
        let last = candles.last()?;
        if !last.close.is_finite() || last.close <= 0.0 {
            return None;
        }
        let previous_close = candles
            .len()
            .checked_sub(2)
            .map(|index| candles[index].close)
            .filter(|close| close.is_finite() && *close > 0.0);
        let volume = (last.volume.is_finite() && last.volume > 0.0).then_some(last.volume);
        // A daily candle opens at Shanghai midnight; quote it at the 15:00 close.
        let timestamp_ms = Some(last.open_time + 15 * 3_600_000);
        Some(super::wire::QuoteRow {
            price: last.close,
            previous_close,
            volume,
            timestamp_ms,
        })
    }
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

/// Asks Tencent's batched quote host for mainland stocks and indices.
fn get_tencent(http: &dyn Http, url: &str) -> Result<String, ProviderError> {
    http.fetch(
        DataSource::Eastmoney,
        &Request::get(url).headers(&TENCENT_HEADERS),
    )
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
                    // Eastmoney's quote hosts reset TLS on some networks. Ask Tencent in one
                    // batch for the stocks and indices (its response is GBK, read lossily); what
                    // it does not cover — Eastmoney sector boards — is then asked for singly.
                    let mut unresolved = Vec::new();
                    let mut tencent_codes = Vec::new();
                    for symbol in symbols {
                        match tencent_code(&symbol) {
                            Some(code) => tencent_codes.push((symbol, code)),
                            None => unresolved.push(symbol),
                        }
                    }
                    let mut tencent_answered = false;
                    if !tencent_codes.is_empty() {
                        let query = tencent_codes
                            .iter()
                            .map(|(_, code)| code.as_str())
                            .collect::<Vec<_>>()
                            .join(",");
                        let url = format!("{QUOTE_TENCENT_URL}{query}");
                        match get_tencent(self.http.as_ref(), &url) {
                            Ok(body) => {
                                let rows = parse_tencent_quotes(&body);
                                tencent_answered = !rows.is_empty();
                                for (symbol, _) in tencent_codes {
                                    if let Some(row) = rows.get(&symbol) {
                                        insert_row(&mut outcome, symbol, row);
                                    } else {
                                        unresolved.push(symbol);
                                    }
                                }
                            }
                            Err(_) => {
                                unresolved.extend(
                                    tencent_codes.into_iter().map(|(symbol, _)| symbol),
                                );
                            }
                        }
                    }
                    // A symbol neither endpoint knows is rejected; only transport failures
                    // remain as a batch failure. When Tencent already priced most of the chunk,
                    // an Eastmoney-host failure on the remaining boards must not put the whole
                    // source into backoff (and hide the quotes that did arrive).
                    let mut failed = Vec::new();
                    let mut first_error = None;
                    for symbol in unresolved {
                        match fetch_single(self.http.as_ref(), &symbol) {
                            Ok(Some(row)) => insert_row(&mut outcome, symbol, &row),
                            Ok(None) => {
                                outcome.rejected.insert(symbol);
                            }
                            Err(error) => {
                                if tencent_answered || tencent_code(&symbol).is_none() {
                                    if let Some(row) = self.archived_quote(&symbol) {
                                        insert_row(&mut outcome, symbol, &row);
                                        continue;
                                    }
                                }
                                if tencent_answered {
                                    continue;
                                }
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