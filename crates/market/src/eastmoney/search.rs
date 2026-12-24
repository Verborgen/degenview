//! Symbol search: `searchapi.eastmoney.com/api/suggest/get?input=…&type=14` answers a
//! `QuotationCodeTable` of codes by ticker, company name or pinyin initials (`gzmt` for
//! 贵州茅台), in its own relevance order. Only the Shanghai, Shenzhen and Beijing exchanges'
//! A shares (`沪A`, `深A`, `科创板`, `京A`), their indices (`指数`) and Eastmoney's own sector
//! boards (`板块`, `BK1222` 影视院线) are kept: the table also carries Hong Kong and overseas
//! listings, B shares, funds and bonds, none of which this venue charts.
//!
//! The table's `QuoteID` is Eastmoney's market number and code (`1.600519`, `0.000001`,
//! `90.BK1222`); a Beijing share or index shares market number 0 with Shenzhen and is told by its
//! code (`4…`, `8…`, `9…`, `899…`). Each hit's market is written `600519.SH`, `000001.SZ`,
//! `920185.BJ` or `BK1222` and its label appends the company, index or sector name.

use super::Eastmoney;
use super::wire::{SearchRow, SEARCH_URL, SEARCH_TOKEN, get, parse_search, secid};
use crate::error::ProviderError;
use crate::venue::search::{
    Found, NAME_SEPARATOR, SearchResult, StockListing, SymbolSearch,
};
use degenview_market_core::DataSource;
use degenview_market_core::market::grammar;
use std::collections::HashSet;

/// How many rows one search asks the suggest service for.
const HITS: usize = 30;

impl SymbolSearch for Eastmoney {
    fn search_tickers(&self, query: &str) -> Result<Found, ProviderError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Found::none());
        }
        let rows = self.suggest(query)?;
        Ok(Found::answered(hits_from(rows)))
    }
}

impl Eastmoney {
    /// The company and exchange of the A share `ticker` names, or the name of the sector board
    /// it names, for a chart's header. `None` for an exchange index, another venue's ticker, or
    /// one the suggest service does not find.
    pub fn stock_listing(&self, ticker: &str) -> Result<Option<StockListing>, ProviderError> {
        let ticker = ticker.trim();
        if ticker.is_empty() {
            return Ok(None);
        }
        let canonical = grammar::eastmoney::canonical(ticker);
        if !grammar::eastmoney::is_known(&canonical) {
            return Ok(None);
        }
        let board = grammar::eastmoney::is_board(&canonical);
        let exchange = (!board).then(|| {
            let exchange = canonical
                .split_once('.')
                .map(|(_, exchange)| match exchange {
                    "SH" => "SSE",
                    "SZ" => "SZSE",
                    _ => "BSE",
                })
                .unwrap_or("SSE");
            exchange.to_owned()
        });
        let rows = self.suggest(&canonical)?;
        for row in rows {
            let Some((symbol, is_index)) = classify(&row) else {
                continue;
            };
            if symbol.eq_ignore_ascii_case(&canonical) && (board || !is_index) {
                let company = row.name.trim();
                if company.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(StockListing {
                    company: company.to_owned(),
                    exchange,
                }));
            }
        }
        Ok(None)
    }

    /// Asks the suggest service about `query`, by its code when `query` names a market of this
    /// venue (`600519.SH`, `sh600519` and `600519` all search `600519`; `BK1222` searches
    /// `BK1222`).
    fn suggest(&self, query: &str) -> Result<Vec<SearchRow>, ProviderError> {
        let canonical = grammar::eastmoney::canonical(query);
        let input = if grammar::eastmoney::is_known(&canonical) {
            canonical
                .split_once('.')
                .map_or(canonical.as_str(), |(code, _)| code)
                .to_owned()
        } else {
            query.to_owned()
        };
        let url = format!(
            "{SEARCH_URL}?input={}&type=14&token={SEARCH_TOKEN}&count={HITS}",
            crate::url::encode_component(&input)
        );
        let body = get(self.http.as_ref(), &url)?;
        parse_search(&body)
    }
}

/// The search hits kept from the table's rows, duplicates (the same market listed twice) dropped.
fn hits_from(rows: Vec<SearchRow>) -> Vec<SearchResult> {
    let mut seen = HashSet::new();
    let mut hits = Vec::new();
    for row in rows {
        let Some((symbol, _)) = classify(&row) else {
            continue;
        };
        if !seen.insert(symbol.clone()) {
            continue;
        }
        let name = row.name.trim();
        let label = if name.is_empty() {
            symbol.clone()
        } else {
            format!("{symbol}{NAME_SEPARATOR}{name}")
        };
        hits.push(SearchResult::new(DataSource::Eastmoney, label, symbol));
    }
    hits
}

/// The market a search row names, as `(600519.SH, is_index)` or `(BK1222, is_index)`, for an
/// A share, an index of the Shanghai, Shenzhen or Beijing exchanges or an Eastmoney sector
/// board; `None` for every other security (B shares, funds, bonds, Hong Kong and overseas
/// listings).
pub(super) fn classify(row: &SearchRow) -> Option<(String, bool)> {
    let (market, id_code) = row.quote_id.split_once('.')?;
    let market: i64 = market.parse().ok()?;
    let type_name = row.security_type_name.trim();
    let security_type = row.security_type.trim();
    // Eastmoney's sector boards (行业/概念/地域板块) quote in market 90, code `BK…`, type 板块 (9).
    if market == 90 {
        let code = row.code.as_str();
        let is_board = grammar::eastmoney::is_board(code)
            && id_code.eq_ignore_ascii_case(code)
            && (type_name == "板块" || security_type == "9");
        if !is_board {
            return None;
        }
        let symbol = code.to_uppercase();
        debug_assert!(secid(&symbol).is_some());
        return Some((symbol, true));
    }
    // Only the two mainland quote markets; Hong Kong (116), over-the-counter funds (150) and
    // foreign markets carry other numbers.
    if market != 0 && market != 1 {
        return None;
    }
    let code = row.code.as_str();
    if code.len() != 6
        || !code.bytes().all(|byte| byte.is_ascii_digit())
        || id_code != code
    {
        return None;
    }
    let is_index = type_name == "指数" || security_type == "5";
    let is_stock = matches!(type_name, "沪A" | "深A" | "科创板" | "京A")
        || matches!(security_type, "1" | "2" | "25" | "27");
    if !is_index && !is_stock {
        return None;
    }
    let exchange = if market == 1 {
        "SH"
    } else if is_index {
        // The Beijing exchange's index (899050); Shenzhen's are 399xxx.
        if code.starts_with("899") { "BJ" } else { "SZ" }
    } else if type_name == "京A"
        || row.jys.trim() == "81"
        || code.starts_with('4')
        || code.starts_with('8')
        || code.starts_with('9')
    {
        "BJ"
    } else {
        "SZ"
    };
    let symbol = format!("{code}.{exchange}");
    // The two helpers must agree with how the venue writes a market's `secid`.
    debug_assert!(secid(&symbol).is_some());
    Some((symbol, is_index))
}