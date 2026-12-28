//! Eastmoney's wire shapes and requests: kline rows (a day's Shanghai midnight, an intraday bar
//! ending on the Shanghai clock, volumes in lots), the batched quote rows (scaled by `f1`), the
//! suggest table's filtering to mainland A shares and indices, and the folding of hourly bars
//! into two-hour bars on the mainland sessions' grid.

use super::Eastmoney;
use super::search::classify;
use super::wire::{
    day_key, parse_klines, parse_quotes, parse_search, secid, symbol_of,
};
use crate::error::ErrorKind;
use crate::ports::archive::CandleArchive;
use crate::ports::fakes::{FixedClock, Rig};
use crate::venue::candles::{CandleRequest, CandleSource};
use crate::venue::quotes::{QuoteRequest, QuoteSource};
use crate::venue::search::SymbolSearch;
use degenview_market_core::calendar::days_from_civil;
use degenview_market_core::exchange::Market;
use degenview_market_core::{DataSource, Timeframe, VenueSymbol};
use std::sync::Arc;
use std::time::Duration;

const DAY_MS: i64 = 86_400_000;
const HOUR_MS: i64 = 3_600_000;
const MINUTE_MS: i64 = 60_000;

/// Shanghai midnight of a civil date, as UTC milliseconds.
fn shanghai_midnight(year: i64, month: i64, day: i64) -> i64 {
    days_from_civil(year, month, day) * DAY_MS - 8 * HOUR_MS
}

fn venue(rig: &Rig) -> Eastmoney {
    Eastmoney::new(&rig.context())
}

// ---------------------------------------------------------------- symbols and dates

#[test]
fn markets_are_written_code_dot_exchange_and_reduced_to_eastmoney_secids() {
    assert_eq!(secid("600519.SH").as_deref(), Some("1.600519"));
    assert_eq!(secid("000001.SZ").as_deref(), Some("0.000001"));
    assert_eq!(secid("920185.BJ").as_deref(), Some("0.920185"));
    assert_eq!(secid("000001.SH").as_deref(), Some("1.000001"));
    assert_eq!(secid("600519").as_deref(), Some("1.600519"));
    assert_eq!(secid("sh600519").as_deref(), Some("1.600519"));
    assert_eq!(secid("000300.SH").as_deref(), Some("1.000300"));
    assert_eq!(secid("600519.SS").as_deref(), Some("1.600519"));
    assert_eq!(secid("BK1222").as_deref(), Some("90.BK1222"));
    assert_eq!(secid("bk1222").as_deref(), Some("90.BK1222"));
    assert_eq!(secid("BK1222.SH"), None);
    assert_eq!(secid("USDJPY"), None);
    assert_eq!(secid("60051.SH"), None);
}

#[test]
fn a_quote_row_names_its_market_by_market_number_and_code() {
    assert_eq!(symbol_of(1, "600519").as_deref(), Some("600519.SH"));
    assert_eq!(symbol_of(0, "000001").as_deref(), Some("000001.SZ"));
    assert_eq!(symbol_of(0, "399001").as_deref(), Some("399001.SZ"));
    assert_eq!(symbol_of(0, "920185").as_deref(), Some("920185.BJ"));
    assert_eq!(symbol_of(0, "830799").as_deref(), Some("830799.BJ"));
    assert_eq!(symbol_of(0, "899050").as_deref(), Some("899050.BJ"));
    assert_eq!(symbol_of(90, "BK1222").as_deref(), Some("BK1222"));
    assert_eq!(symbol_of(90, "600519"), None);
    assert_eq!(symbol_of(1, "BK1222"), None);
    assert_eq!(symbol_of(2, "600519"), None);
}

#[test]
fn dates_are_written_yyyymmdd_on_the_shanghai_clock() {
    assert_eq!(day_key(days_from_civil(2026, 12, 21)), "20261221");
    assert_eq!(day_key(days_from_civil(2026, 1, 5)), "20260105");
}

// ---------------------------------------------------------------- candles

const DAILY: &str = r#"{"rc":0,"data":{"code":"600519","market":1,"name":"贵州茅台","decimal":2,"dktotal":2,"klines":[
    "2026-12-17,1512.00,1516.44,1520.00,1508.00,25100,3795000000.00",
    "2026-12-18,1517.17,1500.93,1526.50,1492.10,29174,4398782221.00"
]}}"#;

#[test]
fn a_daily_row_opens_at_the_shanghai_midnight_and_counts_lots_as_shares() {
    let bars = parse_klines(DAILY, Timeframe::DAY_1).expect("daily rows");
    assert_eq!(bars.len(), 2);
    assert_eq!(bars[0].open_time, shanghai_midnight(2026, 12, 17));
    assert_eq!(bars[1].open_time, shanghai_midnight(2026, 12, 18));
    assert_eq!(bars[1].close_time - bars[1].open_time, DAY_MS - 1);
    assert_eq!(bars[1].open, 1517.17);
    assert_eq!(bars[1].high, 1526.50);
    assert_eq!(bars[1].low, 1492.10);
    assert_eq!(bars[1].close, 1500.93);
    assert_eq!(bars[1].volume, 2_917_400.0, "lots of 100 shares");
}

const FIVE_MINUTES: &str = r#"{"rc":0,"data":{"code":"600519","market":1,"klines":[
    "2026-12-18 09:35,1517.00,1518.00,1519.00,1516.00,120,18216000.00",
    "2026-12-18 09:40,1518.00,1517.50,1518.50,1517.00,80,12142000.00"
]}}"#;

/// Two bars at the top of the afternoon and at the close, stamped so that every one of Eastmoney's
/// minute lengths opens inside the trading day when read as its own bar (`klt=1/5/15/30/60`).
const BOARD_MINUTES: &str = r#"{"rc":0,"data":{"code":"BK1222","market":90,"klines":[
    "2026-12-18 14:00,4341.00,4342.00,4345.00,4340.00,1000,1000000.00",
    "2026-12-18 15:00,4342.00,4332.46,4392.85,4313.10,2000,2000000.00"
]}}"#;

#[test]
fn an_intraday_row_stamps_the_bars_end_and_opens_a_period_before_it() {
    let bars = parse_klines(FIVE_MINUTES, Timeframe::MINUTE_5).expect("five-minute rows");
    assert_eq!(bars.len(), 2);
    // 09:35 Shanghai is 01:35 UTC; the bar opened five minutes before, at 09:30 Shanghai.
    let open = shanghai_midnight(2026, 12, 18) + 9 * HOUR_MS + 30 * MINUTE_MS;
    assert_eq!(bars[0].open_time, open);
    assert_eq!(bars[0].close_time, open + 5 * MINUTE_MS - 1);
    assert_eq!(bars[1].open_time, open + 5 * MINUTE_MS);
    assert_eq!(bars[0].volume, 12_000.0);
    assert_eq!(bars[1].close, 1517.5);
}

#[test]
fn bad_rows_are_skipped_and_an_empty_kline_list_is_an_empty_range() {
    let body = r#"{"rc":0,"data":{"klines":[
        "garbage",
        "2026-12-18,not-a-number,1,1,1,1",
        "2026-12-18,-,1,1,1,1",
        "2026-12-18 25:99,1,2,3,4,5",
        "2026-12-18,10.00,11.00,12.00,9.00,100"
    ]}}"#;
    let bars = parse_klines(body, Timeframe::DAY_1).expect("rows");
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].close, 11.0);

    let empty = parse_klines(r#"{"rc":0,"data":{"klines":[]}}"#, Timeframe::DAY_1).expect("empty");
    assert!(empty.is_empty());
    let null_klines =
        parse_klines(r#"{"rc":0,"data":{"klines":null}}"#, Timeframe::DAY_1).expect("null");
    assert!(null_klines.is_empty());
}

#[test]
fn an_unknown_market_or_malformed_answer_is_told_apart() {
    let error = parse_klines(r#"{"rc":100,"data":null}"#, Timeframe::DAY_1).expect_err("unknown");
    assert_eq!(error.kind, ErrorKind::UnknownSymbol);

    let error = parse_klines(r#"{"rc":102,"data":null}"#, Timeframe::DAY_1).expect_err("refused");
    assert_eq!(error.kind, ErrorKind::UnknownSymbol);

    let error = parse_klines(r#"{"rc":0,"data":null}"#, Timeframe::DAY_1).expect_err("no data");
    assert_eq!(error.kind, ErrorKind::UnknownSymbol);

    let error = parse_klines(r#"{"rc":5,"data":{"klines":[]}}"#, Timeframe::DAY_1)
        .expect_err("malformed");
    assert!(matches!(error.kind, ErrorKind::Malformed(_)), "{:?}", error.kind);

    let error = parse_klines("not json", Timeframe::DAY_1).expect_err("malformed");
    assert!(matches!(error.kind, ErrorKind::Malformed(_)), "{:?}", error.kind);
}

#[test]
fn an_unknown_symbol_fails_before_any_request_is_sent() {
    let rig = Rig::new();
    let symbol = VenueSymbol::new(DataSource::Eastmoney, "NOSUCH");
    let error = venue(&rig)
        .fetch_candles(&CandleRequest::latest(&symbol, Timeframe::DAY_1, 10))
        .expect_err("unknown");
    assert_eq!(error.kind, ErrorKind::UnknownSymbol);
    assert!(rig.http.sent().is_empty());
}

#[test]
fn the_newest_daily_page_asks_through_today_on_the_shanghai_clock_with_beg_and_end() {
    let rig = Rig::new();
    rig.http.on("kline/get", DAILY);
    let symbol = VenueSymbol::new(DataSource::Eastmoney, "600519.SH");
    let bars = venue(&rig)
        .fetch_candles(&CandleRequest::latest(&symbol, Timeframe::DAY_1, 2))
        .expect("daily candles");
    assert_eq!(bars.len(), 2);
    assert_eq!(bars[1].open_time, shanghai_midnight(2026, 12, 18));

    let sent = rig.http.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].url.starts_with("https://push2his.eastmoney.com/api/qt/stock/kline/get?"));
    assert!(sent[0].url.contains("secid=1.600519"), "{}", sent[0].url);
    assert!(sent[0].url.contains("klt=101"), "{}", sent[0].url);
    assert!(sent[0].url.contains("fqt=0"), "{}", sent[0].url);
    assert!(sent[0].url.contains("beg=0"), "{}", sent[0].url);
    // Rig's clock is noon UTC on 2026-11-16, which is 20:00 in Shanghai.
    assert!(sent[0].url.contains("end=20261116"), "{}", sent[0].url);
    assert!(sent[0].url.contains("lmt=2"), "{}", sent[0].url);
    let headers = &sent[0].headers;
    assert!(
        headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case("User-Agent") && value.contains("Chrome")),
        "{headers:?}"
    );
    assert!(
        headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case("Referer")
                && value == "https://quote.eastmoney.com/"),
        "{headers:?}"
    );
}

#[test]
fn an_older_daily_page_ends_the_day_before_the_cursor_and_drops_the_cursor_bar() {
    let rig = Rig::new();
    rig.http.on("kline/get", DAILY);
    let symbol = VenueSymbol::new(DataSource::Eastmoney, "600519.SH");
    let end = shanghai_midnight(2026, 12, 18);
    let bars = venue(&rig)
        .fetch_candles(&CandleRequest::between(&symbol, Timeframe::DAY_1, 0, end, 5))
        .expect("older daily candles");
    // The 2026-12-18 bar opens exactly at the cursor and is dropped; 2026-12-17 remains.
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].open_time, shanghai_midnight(2026, 12, 17));
    let url = &rig.http.urls()[0];
    assert!(url.contains("end=20261217"), "{url}");
    assert!(url.contains("beg=0"), "{url}");
}

#[test]
fn an_intraday_page_asks_a_date_window_and_keeps_the_newest_bars_before_the_cursor() {
    let rig = Rig::new();
    rig.http.on("kline/get", FIVE_MINUTES);
    let symbol = VenueSymbol::new(DataSource::Eastmoney, "600519.SH");
    let end = shanghai_midnight(2026, 12, 18) + 9 * HOUR_MS + 41 * MINUTE_MS;
    let bars = venue(&rig)
        .fetch_candles(&CandleRequest::between(&symbol, Timeframe::MINUTE_5, 0, end, 1))
        .expect("five-minute candles");
    assert_eq!(bars.len(), 1, "the newest bar before the cursor only");
    let open = shanghai_midnight(2026, 12, 18) + 9 * HOUR_MS + 35 * MINUTE_MS;
    assert_eq!(bars[0].open_time, open, "09:40 row becomes the 09:35–09:40 bar");
    let url = &rig.http.urls()[0];
    assert!(url.contains("klt=5"), "{url}");
    assert!(url.contains("end=20261218"), "{url}");
    assert!(url.contains("beg=2026"), "{url}");
    assert!(!url.contains("beg=0&"), "a window, not the whole history: {url}");
    assert!(url.contains("lmt=100000"), "{url}");
}

#[test]
fn the_newest_intraday_page_asks_the_services_recent_window() {
    let rig = Rig::new();
    rig.http.on("kline/get", FIVE_MINUTES);
    let symbol = VenueSymbol::new(DataSource::Eastmoney, "600519.SH");
    let bars = venue(&rig)
        .fetch_candles(&CandleRequest::latest(&symbol, Timeframe::MINUTE_5, 2))
        .expect("recent five-minute candles");
    assert_eq!(bars.len(), 2, "both rows are already before now");
    let url = &rig.http.urls()[0];
    assert!(url.contains("beg=0"), "{url}");
    assert!(url.contains("end=20500101"), "{url}");
    assert!(url.contains("klt=5"), "{url}");
}

const BOARD_DAILY: &str = r#"{"rc":0,"data":{"code":"BK1222","market":90,"name":"影视院线","decimal":2,"dktotal":2,"klines":[
    "2026-12-23,4342.37,4332.46,4392.85,4313.10,10100042,5680000000.00",
    "2026-12-24,4332.46,4397.79,4413.22,4309.13,9047808,5878775114.00"
]}}"#;

#[test]
fn a_sector_board_is_charted_by_its_market_ninety_secid() {
    let rig = Rig::new();
    rig.http.on("kline/get", BOARD_DAILY);
    let symbol = VenueSymbol::new(DataSource::Eastmoney, "bk1222");
    let bars = venue(&rig)
        .fetch_candles(&CandleRequest::latest(&symbol, Timeframe::DAY_1, 2))
        .expect("board candles");
    assert_eq!(bars.len(), 2);
    assert_eq!(bars[1].close, 4397.79);
    assert_eq!(bars[1].open_time, shanghai_midnight(2026, 12, 24));
    let url = &rig.http.urls()[0];
    assert!(url.contains("secid=90.BK1222"), "{url}");
    assert!(url.contains("klt=101"), "{url}");
}

const HOURS: &str = r#"{"rc":0,"data":{"code":"600519","market":1,"klines":[
    "2026-11-16 10:30,10.00,11.00,12.00,9.00,100",
    "2026-11-16 11:30,11.00,12.00,13.00,10.00,200",
    "2026-11-16 14:00,12.00,13.00,14.00,11.00,300",
    "2026-11-16 15:00,13.00,14.00,15.00,12.00,400"
]}}"#;

#[test]
fn two_hour_bars_fold_from_hourly_bars_on_the_mainland_sessions() {
    let rig = Rig::new();
    rig.http.on("kline/get", HOURS);
    let symbol = VenueSymbol::new(DataSource::Eastmoney, "600519.SH");
    let bars = venue(&rig)
        .fetch_candles(&CandleRequest::latest(&symbol, Timeframe::HOUR_2, 2))
        .expect("two-hour candles");
    assert_eq!(bars.len(), 2, "the morning session and the afternoon session");
    let open = shanghai_midnight(2026, 11, 16) + 9 * HOUR_MS + 30 * MINUTE_MS;
    assert_eq!(bars[0].open_time, open, "09:30 Shanghai");
    assert_eq!(bars[0].open, 10.0);
    assert_eq!(bars[0].high, 13.0);
    assert_eq!(bars[0].low, 9.0);
    assert_eq!(bars[0].close, 12.0);
    assert_eq!(bars[0].volume, 30_000.0, "100 + 200 lots in shares");
    assert_eq!(bars[1].open_time, open + 3 * HOUR_MS + 30 * MINUTE_MS, "13:00 Shanghai");
    assert_eq!(bars[1].open, 12.0);
    assert_eq!(bars[1].high, 15.0);
    assert_eq!(bars[1].low, 11.0);
    assert_eq!(bars[1].close, 14.0);
    assert_eq!(bars[1].volume, 70_000.0);
    // The base request was for hourly bars.
    assert!(rig.http.urls()[0].contains("klt=60"), "{}", rig.http.urls()[0]);
}

#[test]
fn a_rate_limited_kline_is_told_as_one() {
    let rig = Rig::new();
    rig.http.on_raw("kline/get", 429, "busy", &[]);
    let symbol = VenueSymbol::new(DataSource::Eastmoney, "600519.SH");
    let error = venue(&rig)
        .fetch_candles(&CandleRequest::latest(&symbol, Timeframe::DAY_1, 5))
        .expect_err("rate limited");
    assert_eq!(error.kind, ErrorKind::RateLimited);
}

// ---------------------------------------------------------------- quotes

const QUOTES: &str = r#"{"rc":0,"data":{"total":4,"diff":[
    {"f1":2,"f2":150093,"f3":-101,"f4":-153,"f5":29174,"f6":4398782221,"f12":"600519","f13":1,"f14":"贵州茅台","f15":152650,"f16":149210,"f17":151717,"f18":151644,"f59":2,"f124":1797567600},
    {"f1":2,"f2":1123,"f3":25,"f4":3,"f5":100000,"f6":1123000,"f12":"000001","f13":0,"f14":"平安银行","f15":1130,"f16":1110,"f17":1120,"f18":1120,"f59":2,"f124":1797567600},
    {"f1":2,"f2":"-","f3":"-","f4":"-","f5":0,"f6":0,"f12":"600000","f13":1,"f14":"浦发银行","f15":"-","f16":"-","f17":"-","f18":1000,"f124":1797567600},
    {"f1":2,"f2":339779,"f3":96,"f4":3225,"f5":9047808,"f6":5878775114,"f12":"BK1222","f13":90,"f14":"影视院线","f15":343022,"f16":334313,"f17":338945,"f18":336554,"f59":0,"f124":1798097997}
]}}"#;

#[test]
fn quotes_are_scaled_by_their_decimal_column_and_fall_back_to_the_previous_close() {
    let rows = parse_quotes(QUOTES).expect("quotes");
    assert_eq!(rows["600519.SH"].price, 1500.93);
    assert_eq!(rows["600519.SH"].previous_close, Some(1516.44));
    assert_eq!(rows["600519.SH"].timestamp_ms, Some(1_797_567_600_000));
    assert_eq!(rows["600519.SH"].volume, Some(2_917_400.0), "lots in shares");
    assert_eq!(rows["000001.SZ"].price, 11.23);
    assert_eq!(rows["000001.SZ"].previous_close, Some(11.20));
    // A suspended share has no last price and quotes its previous close.
    assert_eq!(rows["600000.SH"].price, 10.0);
    assert_eq!(rows["600000.SH"].previous_close, Some(10.0));
    // A sector board comes in market 90 and is kept as its own symbol.
    assert_eq!(rows["BK1222"].price, 3397.79);
    assert_eq!(rows["BK1222"].previous_close, Some(3365.54));
}

#[test]
fn an_unknown_market_in_a_batch_is_rejected_and_the_others_are_quoted() {
    let rig = Rig::new();
    rig.http.on("ulist.np/get", QUOTES);
    let asked = [
        QuoteRequest::plain(DataSource::Eastmoney, "600519.SH"),
        QuoteRequest::plain(DataSource::Eastmoney, "000001.SZ"),
        QuoteRequest::plain(DataSource::Eastmoney, "600999.SH"),
        QuoteRequest::plain(DataSource::Eastmoney, "NOTAMARKET"),
    ];
    let fetched = venue(&rig)
        .fetch_quotes(Market::Spot, &asked)
        .expect("quotes");
    assert_eq!(fetched.outcome.quotes.len(), 2);
    assert_eq!(fetched.outcome.quotes["600519.SH"].price, 1500.93);
    assert_eq!(
        fetched.outcome.quotes["600519.SH"].previous_day_price,
        Some(1516.44)
    );
    assert_eq!(
        fetched.outcome.quotes["600519.SH"].volume_24h,
        Some(2_917_400.0)
    );
    assert_eq!(
        fetched.outcome.quotes["600519.SH"].volume_kind,
        Some(degenview_market_core::market::quote::VolumeKind::Shares)
    );
    assert_eq!(
        fetched.outcome.quotes["600519.SH"].timestamp_ms,
        Some(1_797_567_600_000)
    );
    assert!(fetched.outcome.rejected.contains("600999.SH"));
    assert!(fetched.outcome.rejected.contains("NOTAMARKET"));
    assert!(fetched.outcome.failed.is_empty());
    assert!(fetched.outcome.complete);
    let url = &rig.http.urls()[0];
    assert!(url.starts_with("https://push2.eastmoney.com/api/qt/ulist.np/get?"));
    assert!(
        url.contains("secids=1.600519,0.000001,1.600999"),
        "{url}"
    );
    assert!(url.contains("fields=f1,f2,"), "{url}");
}

#[test]
fn a_quote_answer_that_knows_none_of_the_markets_rejects_them_all() {
    let rig = Rig::new();
    rig.http.on("ulist.np/get", r#"{"rc":102,"data":null}"#);
    let asked = [QuoteRequest::plain(DataSource::Eastmoney, "600999.SH")];
    let fetched = venue(&rig)
        .fetch_quotes(Market::Spot, &asked)
        .expect("quotes");
    assert!(fetched.outcome.quotes.is_empty());
    assert!(fetched.outcome.rejected.contains("600999.SH"));
    assert!(fetched.outcome.failed.is_empty());
    assert!(fetched.outcome.complete);
}

#[test]
fn a_failed_quote_batch_fails_the_symbols_it_asked_for() {
    let rig = Rig::new();
    rig.http.on_raw("ulist.np/get", 500, "broken", &[]);
    let asked = [
        QuoteRequest::plain(DataSource::Eastmoney, "600519.SH"),
        QuoteRequest::plain(DataSource::Eastmoney, "000001.SZ"),
    ];
    let fetched = venue(&rig)
        .fetch_quotes(Market::Spot, &asked)
        .expect("quotes");
    assert!(fetched.outcome.quotes.is_empty());
    assert_eq!(fetched.outcome.failed.len(), 1);
    assert_eq!(fetched.outcome.failed[0].0, ["600519.SH", "000001.SZ"]);
    assert!(fetched.outcome.failed[0].1.is_transient());
}

#[test]
fn a_refused_quote_batch_falls_back_to_single_symbol_quotes() {
    let rig = Rig::new();
    rig.http.on_raw("ulist.np/get", 500, "broken", &[]);
    rig.http.on_raw("qt.gtimg.cn", 500, "broken", &[]);
    rig.http.on(
        "secid=1.600519",
        r#"{"rc":0,"data":{"f43":150093,"f47":29174,"f59":2,"f60":151644,"f86":1797567600}}"#,
    );
    rig.http.on(
        "secid=0.000001",
        r#"{"rc":0,"data":{"f43":1123,"f47":100000,"f59":2,"f60":1120,"f86":1797567600}}"#,
    );
    let asked = [
        QuoteRequest::plain(DataSource::Eastmoney, "600519.SH"),
        QuoteRequest::plain(DataSource::Eastmoney, "000001.SZ"),
    ];
    let fetched = venue(&rig)
        .fetch_quotes(Market::Spot, &asked)
        .expect("quotes");
    assert_eq!(fetched.outcome.quotes.len(), 2);
    assert_eq!(fetched.outcome.quotes["600519.SH"].price, 1500.93);
    assert_eq!(
        fetched.outcome.quotes["600519.SH"].previous_day_price,
        Some(1516.44)
    );
    assert_eq!(
        fetched.outcome.quotes["600519.SH"].timestamp_ms,
        Some(1_797_567_600_000)
    );
    assert_eq!(fetched.outcome.quotes["000001.SZ"].price, 11.23);
    assert_eq!(
        fetched.outcome.quotes["000001.SZ"].volume_24h,
        Some(10_000_000.0)
    );
    assert!(fetched.outcome.failed.is_empty());
    assert!(fetched.outcome.complete);
    let urls = rig.http.urls();
    assert!(urls[0].starts_with("https://push2.eastmoney.com/api/qt/ulist.np/get?"));
    assert_eq!(urls[1], "https://qt.gtimg.cn/q=sh600519,sz000001");
    assert_eq!(
        urls[2],
        "https://push2.eastmoney.com/api/qt/stock/get?secid=1.600519&fields=f43,f47,f59,f60,f86"
    );
    assert_eq!(
        urls[3],
        "https://push2.eastmoney.com/api/qt/stock/get?secid=0.000001&fields=f43,f47,f59,f60,f86"
    );
}

#[test]
fn a_refused_quote_batch_is_priced_from_tencent_when_its_host_answers() {
    let rig = Rig::new();
    rig.http.on_raw("ulist.np/get", 500, "broken", &[]);
    let mut first = vec!["0"; 40];
    first[3] = "1528.00";
    first[4] = "1531.49";
    first[6] = "27727";
    first[30] = "20261228161448";
    let mut second = vec!["0"; 40];
    second[3] = "11.23";
    second[4] = "11.20";
    second[6] = "100000";
    second[30] = "20261228161445";
    let body = format!(
        "v_sh600519=\"{}\";\nv_sz000001=\"{}\";",
        first.join("~"),
        second.join("~")
    );
    rig.http.on("qt.gtimg.cn", &body);
    let asked = [
        QuoteRequest::plain(DataSource::Eastmoney, "600519.SH"),
        QuoteRequest::plain(DataSource::Eastmoney, "000001.SZ"),
        QuoteRequest::plain(DataSource::Eastmoney, "BK1222"),
    ];
    let fetched = venue(&rig)
        .fetch_quotes(Market::Spot, &asked)
        .expect("quotes");
    assert_eq!(fetched.outcome.quotes.len(), 2);
    assert_eq!(fetched.outcome.quotes["600519.SH"].price, 1528.0);
    assert_eq!(
        fetched.outcome.quotes["600519.SH"].previous_day_price,
        Some(1531.49)
    );
    assert_eq!(
        fetched.outcome.quotes["600519.SH"].volume_24h,
        Some(2_772_700.0)
    );
    let expected = shanghai_midnight(2026, 12, 28)
        + 16 * HOUR_MS
        + 14 * MINUTE_MS
        + 48 * 1_000;
    assert_eq!(
        fetched.outcome.quotes["600519.SH"].timestamp_ms,
        Some(expected)
    );
    assert_eq!(fetched.outcome.quotes["000001.SZ"].price, 11.23);
    assert_eq!(
        fetched.outcome.quotes["000001.SZ"].volume_24h,
        Some(10_000_000.0)
    );
    let urls = rig.http.urls();
    assert!(urls[0].starts_with("https://push2.eastmoney.com"));
    assert_eq!(urls[1], "https://qt.gtimg.cn/q=sh600519,sz000001");
    // The board is not covered by Tencent, so only it goes on to Eastmoney's single endpoint.
    assert!(urls.iter().skip(2).all(|url| url.contains("secid=90.BK1222")));
    // Its failure must not back off the source whose stocks Tencent just priced.
    assert!(fetched.outcome.failed.is_empty());
}

#[test]
fn quotes_are_asked_in_batches_of_a_hundred() {
    let rig = Rig::new();
    for _ in 0..3 {
        rig.http.on("ulist.np/get", r#"{"rc":0,"data":{"total":0,"diff":[]}}"#);
    }
    let asked: Vec<QuoteRequest> = (0..250)
        .map(|index| {
            QuoteRequest::plain(
                DataSource::Eastmoney,
                &format!("{:06}.SH", 600_000 + index),
            )
        })
        .collect();
    let fetched = venue(&rig)
        .fetch_quotes(Market::Spot, &asked)
        .expect("quotes");
    assert_eq!(rig.http.sent().len(), 3, "100 + 100 + 50");
    assert_eq!(fetched.outcome.rejected.len(), 250);
}

// ---------------------------------------------------------------- search

const SEARCH: &str = r#"{"QuotationCodeTable":{"Data":[
    {"Code":"600519","Name":"贵州茅台","PinYin":"GZMT","JYS":"2","Classify":"AStock","SecurityTypeName":"沪A","SecurityType":"1","MktNum":"1","QuoteID":"1.600519"},
    {"Code":"000001","Name":"平安银行","PinYin":"PAYH","JYS":"6","Classify":"AStock","SecurityTypeName":"深A","SecurityType":"2","MktNum":"0","QuoteID":"0.000001"},
    {"Code":"000001","Name":"上证指数","PinYin":"SZZS","JYS":"1","Classify":"Index","SecurityTypeName":"指数","SecurityType":"5","MktNum":"1","QuoteID":"1.000001"},
    {"Code":"000300","Name":"沪深300","PinYin":"HS300","JYS":"1","Classify":"Index","SecurityTypeName":"指数","SecurityType":"5","MktNum":"1","QuoteID":"1.000300"},
    {"Code":"920185","Name":"贝特瑞","PinYin":"BTR","JYS":"81","Classify":"NEEQ","SecurityTypeName":"京A","SecurityType":"27","MktNum":"0","QuoteID":"0.920185"},
    {"Code":"688981","Name":"中芯国际","PinYin":"ZXGJ","JYS":"23","Classify":"23","SecurityTypeName":"科创板","SecurityType":"25","MktNum":"1","QuoteID":"1.688981"},
    {"Code":"399001","Name":"深证成指","PinYin":"SZCZ","JYS":"5","Classify":"Index","SecurityTypeName":"指数","SecurityType":"5","MktNum":"0","QuoteID":"0.399001"},
    {"Code":"899050","Name":"北证50","PinYin":"BZ50","JYS":"34","Classify":"34","SecurityTypeName":"指数","SecurityType":"5","MktNum":"0","QuoteID":"0.899050"},
    {"Code":"BK1222","Name":"影视院线","PinYin":"YSYX","JYS":"2","Classify":"BK","SecurityTypeName":"板块","SecurityType":"9","MktNum":"90","QuoteID":"90.BK1222"},
    {"Code":"900901","Name":"云赛B股","PinYin":"YSBG","JYS":"3","Classify":"BStock","SecurityTypeName":"沪B","SecurityType":"3","MktNum":"1","QuoteID":"1.900901"},
    {"Code":"200002","Name":"万科B","PinYin":"WKB","JYS":"7","Classify":"BStock","SecurityTypeName":"深B","SecurityType":"4","MktNum":"0","QuoteID":"0.200002"},
    {"Code":"512100","Name":"中证1000ETF南方","PinYin":"ZZ1000ETFNF","JYS":"9","Classify":"Fund","SecurityTypeName":"基金","SecurityType":"8","MktNum":"1","QuoteID":"1.512100"},
    {"Code":"00700","Name":"腾讯控股","PinYin":"TXKG","JYS":"116","Classify":"Stock","SecurityTypeName":"港股","SecurityType":"29","MktNum":"116","QuoteID":"116.00700"},
    {"Code":"000300","Name":"DHAutoNex","PinYin":"DHAUTONEX","JYS":"KRX","Classify":"KRX","SecurityTypeName":"韩股","SecurityType":"51","MktNum":"177","QuoteID":"177.000300"},
    {"Code":"600519","Name":"贵州茅台","PinYin":"GZMT","JYS":"2","Classify":"AStock","SecurityTypeName":"沪A","SecurityType":"1","MktNum":"1","QuoteID":"1.600519"}
],"Status":0,"Message":"成功","Count":14}}"#;

fn labels(found: crate::venue::search::Found) -> Vec<String> {
    found.hits.into_iter().map(|hit| hit.symbol).collect()
}

#[test]
fn only_mainland_a_shares_and_indices_survive_the_search_filter() {
    let rows = parse_search(SEARCH).expect("search rows");
    let kept: Vec<(String, bool)> = rows
        .iter()
        .filter_map(classify)
        .collect();
    assert_eq!(
        kept,
        [
            ("600519.SH".to_owned(), false),
            ("000001.SZ".to_owned(), false),
            ("000001.SH".to_owned(), true),
            ("000300.SH".to_owned(), true),
            ("920185.BJ".to_owned(), false),
            ("688981.SH".to_owned(), false),
            ("399001.SZ".to_owned(), true),
            ("899050.BJ".to_owned(), true),
            ("BK1222".to_owned(), true),
            ("600519.SH".to_owned(), false),
        ],
        "B shares, the fund, Hong Kong and the Korean listing are dropped"
    );
}

#[test]
fn a_search_lists_each_market_once_with_its_name_in_the_service_order() {
    let rig = Rig::new();
    rig.http.on("searchapi.eastmoney.com", SEARCH);
    let found = venue(&rig)
        .search_tickers("000001")
        .expect("search results");
    assert_eq!(
        labels(found),
        [
            "600519.SH — 贵州茅台",
            "000001.SZ — 平安银行",
            "000001.SH — 上证指数",
            "000300.SH — 沪深300",
            "920185.BJ — 贝特瑞",
            "688981.SH — 中芯国际",
            "399001.SZ — 深证成指",
            "899050.BJ — 北证50",
            "BK1222 — 影视院线",
        ],
        "the service's order stands; the duplicate 600519 row is dropped"
    );
    let url = &rig.http.urls()[0];
    assert!(url.contains("input=000001"), "{url}");
    assert!(url.contains("type=14"), "{url}");
    assert!(url.contains("token=D43BF722C8E33BDC906FB84D85E326E8"), "{url}");
    assert!(url.contains("count=30"), "{url}");
}

#[test]
fn a_search_for_a_board_code_asks_by_the_board_code() {
    let rig = Rig::new();
    rig.http.on("searchapi.eastmoney.com", SEARCH);
    let found = venue(&rig)
        .search_tickers("bk1222")
        .expect("board search");
    let hit = found
        .hits
        .iter()
        .find(|hit| hit.full_symbol == "BK1222")
        .expect("the board is listed");
    assert_eq!(hit.symbol, "BK1222 — 影视院线");
    assert!(rig.http.urls()[0].contains("input=BK1222"), "{}", rig.http.urls()[0]);
}

#[test]
fn a_search_for_a_pinyin_or_chinese_name_is_sent_as_typed() {
    let rig = Rig::new();
    rig.http.on("searchapi.eastmoney.com", SEARCH);
    rig.http.on("searchapi.eastmoney.com", SEARCH);
    let _ = venue(&rig).search_tickers("gzmt").expect("pinyin");
    let _ = venue(&rig).search_tickers("贵州茅台").expect("chinese");
    let urls = rig.http.urls();
    assert!(urls[0].contains("input=gzmt"), "{}", urls[0]);
    assert!(urls[1].contains("input=%E8%B4%B5%E5%B7%9E%E8%8C%85%E5%8F%B0"), "{}", urls[1]);
}

#[test]
fn a_search_for_a_code_with_a_suffix_asks_by_its_six_digits() {
    let rig = Rig::new();
    rig.http.on("searchapi.eastmoney.com", SEARCH);
    rig.http.on("searchapi.eastmoney.com", SEARCH);
    let _ = venue(&rig).search_tickers("600519.SH").expect("suffixed");
    let _ = venue(&rig).search_tickers("sh600519").expect("prefixed");
    let urls = rig.http.urls();
    assert!(urls[0].contains("input=600519&"), "{}", urls[0]);
    assert!(urls[1].contains("input=600519&"), "{}", urls[1]);
}

#[test]
fn an_empty_search_asks_nothing_and_a_null_table_is_no_hits() {
    let rig = Rig::new();
    let empty = venue(&rig).search_tickers("   ").expect("blank");
    assert!(empty.hits.is_empty());
    assert!(rig.http.sent().is_empty());

    rig.http.on(
        "searchapi.eastmoney.com",
        r#"{"QuotationCodeTable":{"Data":null,"Status":0,"TotalCount":0}}"#,
    );
    let none = venue(&rig).search_tickers("zzzzzz").expect("nothing");
    assert!(none.hits.is_empty());
}

#[test]
fn a_failed_or_malformed_search_is_an_error() {
    let rig = Rig::new();
    rig.http.on_raw("searchapi.eastmoney.com", 429, "busy", &[]);
    let error = venue(&rig).search_tickers("600519").expect_err("rate limited");
    assert_eq!(error.kind, ErrorKind::RateLimited);

    let rig = Rig::new();
    rig.http.on("searchapi.eastmoney.com", "not json");
    let error = venue(&rig).search_tickers("600519").expect_err("malformed");
    assert!(matches!(error.kind, ErrorKind::Malformed(_)), "{:?}", error.kind);
}

#[test]
fn a_listing_names_a_share_and_its_exchange_but_not_an_index() {
    let rig = Rig::new();
    for _ in 0..5 {
        rig.http.on("searchapi.eastmoney.com", SEARCH);
    }
    let venue = venue(&rig);
    let listing = venue
        .stock_listing("600519.SH")
        .expect("listing")
        .expect("a share");
    assert_eq!(listing.company, "贵州茅台");
    assert_eq!(listing.exchange.as_deref(), Some("SSE"));

    let listing = venue
        .stock_listing("920185.BJ")
        .expect("listing")
        .expect("a share");
    assert_eq!(listing.company, "贝特瑞");
    assert_eq!(listing.exchange.as_deref(), Some("BSE"));

    // A sector board has a name but no exchange to name.
    let listing = venue
        .stock_listing("bk1222")
        .expect("listing")
        .expect("a sector board");
    assert_eq!(listing.company, "影视院线");
    assert_eq!(listing.exchange, None);

    assert!(venue.stock_listing("000300.SH").expect("index").is_none());
    assert!(venue.stock_listing("NOTAMARKET").expect("bad").is_none());
    assert!(venue.stock_listing("").expect("blank").is_none());
}

#[test]
fn the_capability_lists_name_eastmoney_as_expected() {
    let rig = Rig::new();
    let venue = venue(&rig);
    assert_eq!(venue.search_tickers("  ").expect("blank").hits.len(), 0);
    let source = degenview_market_core::market::venue::parse("EASTMONEY:600519", DataSource::Alpaca);
    assert_eq!(source.map(|place| place.source), Some(Some(DataSource::Eastmoney)));
}

const TENCENT_DAILY: &str = r#"{"code":0,"data":{"sz300133":{"day":[
    ["2026-12-18","7.720","7.510","7.790","7.480","586539.000"],
    ["2026-12-21","7.520","7.970","8.060","7.500","1149750.000"]
]}}}"#;

const TENCENT_FIVE_MINUTES: &str = r#"{"code":0,"data":{"sz300133":{"m5":[
    ["202612211455","7.94","7.96","7.96","7.94","25420.00",{},"15.28"],
    ["202612211500","7.96","7.97","7.97","7.96","26837.00",{},"16.13"]
]}}}"#;

#[test]
fn when_eastmoney_kline_is_down_daily_candles_fall_back_to_tencent() {
    let rig = Rig::new();
    rig.http.fail(
        "push2his.eastmoney.com",
        crate::ports::http::Error::Status(503),
    );
    rig.http.on("ifzq.gtimg.cn", TENCENT_DAILY);
    let symbol = VenueSymbol::new(DataSource::Eastmoney, "300133.SZ");
    let bars = venue(&rig)
        .fetch_candles(&CandleRequest::latest(&symbol, Timeframe::DAY_1, 2))
        .expect("fallback candles");
    assert_eq!(bars.len(), 2);
    assert_eq!(bars[1].open_time, shanghai_midnight(2026, 12, 21));
    assert_eq!(bars[1].open, 7.52);
    assert_eq!(bars[1].close, 7.97);
    assert_eq!(bars[1].volume, 114_975_000.0, "lots of 100 shares");
    let urls = rig.http.urls();
    assert!(urls[0].contains("push2his.eastmoney.com"), "{urls:?}");
    assert!(urls[1].starts_with("https://ifzq.gtimg.cn/"), "{urls:?}");
    assert!(urls[1].contains("param=sz300133,day"), "{urls:?}");
}

#[test]
fn when_eastmoney_kline_is_down_intraday_candles_fall_back_to_tencent() {
    let rig = Rig::new();
    rig.http.fail(
        "push2his.eastmoney.com",
        crate::ports::http::Error::Status(503),
    );
    rig.http.on("ifzq.gtimg.cn", TENCENT_FIVE_MINUTES);
    let symbol = VenueSymbol::new(DataSource::Eastmoney, "300133.SZ");
    let bars = venue(&rig)
        .fetch_candles(&CandleRequest::latest(&symbol, Timeframe::MINUTE_5, 2))
        .expect("fallback intraday candles");
    assert_eq!(bars.len(), 2);
    let open = shanghai_midnight(2026, 12, 21) + 14 * HOUR_MS + 50 * MINUTE_MS;
    assert_eq!(bars[0].open_time, open, "14:55 row becomes the 14:50–14:55 bar");
    assert_eq!(bars[1].close, 7.97);
    assert_eq!(bars[1].volume, 2_683_700.0, "lots of 100 shares");
    assert!(
        rig.http.urls()[1].contains("param=sz300133,m5"),
        "{:?}",
        rig.http.urls()
    );
}

// ---------------------------------------------------------------- backup sources

/// A Tencent `newfqkline/get` body of `count` daily bars ending on `last_day` (inclusive), one
/// calendar day per bar, prices 10.00/10.50/10.80/9.90 and volume 1000 lots.
fn tencent_daily_page(symbol: &str, last_day: i64, count: usize) -> String {
    let rows: Vec<String> = (0..count)
        .map(|offset| {
            let key = day_key(last_day - count as i64 + 1 + offset as i64);
            let date = format!("{}-{}-{}", &key[0..4], &key[4..6], &key[6..8]);
            format!(r#"["{date}","10.00","10.50","10.80","9.90","1000.00",{{}}]"#)
        })
        .collect();
    format!(
        r#"{{"code":0,"data":{{"{symbol}":{{"day":[{}]}}}}}}"#,
        rows.join(",")
    )
}

#[test]
fn tencent_daily_history_is_walked_back_piece_by_piece_to_the_listing() {
    let rig = rig_after_fixtures();
    rig.http.fail(
        "push2his.eastmoney.com",
        crate::ports::http::Error::Status(503),
    );
    let last_day = days_from_civil(2026, 12, 24);
    let newest = tencent_daily_page("sz300133", last_day, 640);
    let older = tencent_daily_page("sz300133", last_day - 640, 20);
    rig.http.on("ifzq.gtimg.cn", &newest);
    rig.http.on("ifzq.gtimg.cn", &older);

    let symbol = VenueSymbol::new(DataSource::Eastmoney, "300133.SZ");
    let now = shanghai_midnight(2026, 12, 25) + 12 * HOUR_MS;
    let bars = super::fallback::fetch(rig.http.as_ref(), symbol.as_str(), Timeframe::DAY_1, 660, None, now)
        .expect("full tencent history");
    assert_eq!(bars.len(), 660);
    assert_eq!(bars[0].open_time, shanghai_midnight(2025, 3, 5));
    assert_eq!(bars[659].open_time, shanghai_midnight(2026, 12, 24));
    assert!(
        bars.windows(2).all(|pair| pair[0].open_time < pair[1].open_time),
        "oldest first, no repeats"
    );
    let urls = rig.http.urls();
    assert_eq!(urls.len(), 2, "{urls:?}");
    assert!(
        urls[0].contains("newfqkline/get?param=sz300133,day,,2026-12-25,640,"),
        "{}",
        urls[0]
    );
    assert!(
        urls[1].contains("newfqkline/get?param=sz300133,day,,2025-03-24,20,"),
        "{}",
        urls[1]
    );
}

#[test]
fn tencent_rotates_hosts_when_the_first_answers_without_data() {
    let rig = rig_after_fixtures();
    rig.http.fail(
        "push2his.eastmoney.com",
        crate::ports::http::Error::Status(503),
    );
    rig.http
        .on("https://ifzq.gtimg.cn/", r#"{"code":0,"msg":"param error","data":[]}"#);
    let last_day = days_from_civil(2026, 12, 24);
    rig.http.on(
        "proxy.finance.qq.com",
        &tencent_daily_page("sz300133", last_day, 1),
    );

    let symbol = VenueSymbol::new(DataSource::Eastmoney, "300133.SZ");
    let bars = venue(&rig)
        .fetch_candles(&CandleRequest::latest(&symbol, Timeframe::DAY_1, 1))
        .expect("second host answers");
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].close, 10.50);
    let urls = rig.http.urls();
    assert!(urls[1].starts_with("https://ifzq.gtimg.cn/"), "{urls:?}");
    assert!(
        urls[2].starts_with("https://proxy.finance.qq.com/ifzqgtimg/appstock/"),
        "{urls:?}"
    );
    assert_eq!(urls.len(), 3, "the working host ends the rotation: {urls:?}");
}

#[test]
fn a_star_share_daily_volume_is_already_in_shares() {
    let rig = rig_after_fixtures();
    rig.http.fail(
        "push2his.eastmoney.com",
        crate::ports::http::Error::Status(503),
    );
    rig.http.on(
        "ifzq.gtimg.cn",
        r#"{"code":0,"data":{"sh688981":{"day":[["2026-12-24","93.81","95.09","96.00","92.50","99212745.00",{}]]}}}"#,
    );
    let symbol = VenueSymbol::new(DataSource::Eastmoney, "688981.SH");
    let bars = venue(&rig)
        .fetch_candles(&CandleRequest::latest(&symbol, Timeframe::DAY_1, 1))
        .expect("star fallback");
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].volume, 99_212_745.0, "not scaled again");
}

#[test]
fn a_short_eastmoney_page_is_completed_from_the_backup() {
    let rig = rig_after_fixtures();
    rig.http.on(
        "kline/get",
        r#"{"rc":0,"data":{"code":"600519","market":1,"klines":[
            "2026-12-18,1517.17,1500.93,1526.50,1492.10,29174,4398782221.00"
        ]}}"#,
    );
    rig.http.on(
        "ifzq.gtimg.cn",
        r#"{"code":0,"data":{"sh600519":{"day":[
            ["2026-12-18","1517.17","1500.93","1526.50","1492.10","29174.00",{}],
            ["2026-12-21","1505.00","1520.00","1525.00","1500.00","31000.00",{}]
        ]}}}"#,
    );
    let symbol = VenueSymbol::new(DataSource::Eastmoney, "600519.SH");
    let bars = venue(&rig)
        .fetch_candles(&CandleRequest::latest(&symbol, Timeframe::DAY_1, 2))
        .expect("short answer filled");
    assert_eq!(bars.len(), 2, "both rows, not Eastmoney's throttled one");
    assert_eq!(bars[1].close, 1520.0);
    let urls = rig.http.urls();
    assert!(urls[0].contains("push2his.eastmoney.com"), "{urls:?}");
    assert!(urls[1].contains("newfqkline/get"), "{urls:?}");
}

const THS_RECENT_600519: &str = concat!(
    r#"quotebridge_v6_line_hs_600519_01_last({"data":""#,
    "20261218,1500.00,1510.00,1490.00,1505.00,5000000,7500000000.00,0.4,,,0;",
    "20261224,1520.00,1530.00,1510.00,1526.75,4800000,7300000000.00,0.3,,,0",
    r#"","year":{"2025":2,"2026":2}})"#
);

#[test]
fn when_eastmoney_and_tencent_are_down_ths_serves_daily_candles() {
    super::ths::clear_cache();
    let rig = rig_after_fixtures();
    rig.http.fail(
        "push2his.eastmoney.com",
        crate::ports::http::Error::Status(503),
    );
    rig.http.on("d.10jqka.com.cn", THS_RECENT_600519);
    let symbol = VenueSymbol::new(DataSource::Eastmoney, "600519.SH");
    let bars = venue(&rig)
        .fetch_candles(&CandleRequest::latest(&symbol, Timeframe::DAY_1, 2))
        .expect("ths fallback");
    assert_eq!(bars.len(), 2);
    assert_eq!(bars[0].open_time, shanghai_midnight(2026, 12, 18));
    assert_eq!(bars[1].open_time, shanghai_midnight(2026, 12, 24));
    assert_eq!(bars[1].close, 1526.75);
    assert_eq!(bars[1].volume, 4_800_000.0, "ths volume is already in shares");
    let urls = rig.http.urls();
    assert_eq!(urls.len(), 5, "eastmoney, three tencent hosts, then ths: {urls:?}");
    assert!(
        urls[4].ends_with("https://d.10jqka.com.cn/v6/line/hs_600519/01/last.js"),
        "{}",
        urls[4]
    );
}

#[test]
fn ths_older_years_are_fetched_only_as_far_as_the_request_needs() {
    super::ths::clear_cache();
    let rig = rig_after_fixtures();
    rig.http.fail(
        "push2his.eastmoney.com",
        crate::ports::http::Error::Status(503),
    );
    rig.http.on(
        "hs_600519/01/last.js",
        concat!(
            r#"quotebridge_v6_line_hs_600519_01_last({"data":""#,
            "20261218,1500.00,1510.00,1490.00,1505.00,5000000,7500000000.00,0.4,,,0;",
            "20261224,1520.00,1530.00,1510.00,1526.75,4800000,7300000000.00,0.3,,,0",
            r#"","year":{"2025":2,"2026":2}})"#
        ),
    );
    rig.http.on(
        "hs_600519/01/2026.js",
        concat!(
            r#"quotebridge_v6_line_hs_600519_01_2026({"data":""#,
            "20260105,1400.00,1420.00,1390.00,1410.00,4200000,5900000000.00,0.35,,,0;",
            "20261224,1520.00,1530.00,1510.00,1526.75,4800000,7300000000.00,0.3,,,0",
            r#""})"#
        ),
    );
    let symbol = VenueSymbol::new(DataSource::Eastmoney, "600519.SH");
    let bars = venue(&rig)
        .fetch_candles(&CandleRequest::latest(&symbol, Timeframe::DAY_1, 3))
        .expect("older ths row");
    assert_eq!(bars.len(), 3);
    assert_eq!(bars[0].open_time, shanghai_midnight(2026, 1, 5));
    assert_eq!(bars[0].close, 1410.0);
    let urls = rig.http.urls();
    assert!(
        urls.iter().any(|url| url.ends_with("/01/2026.js")),
        "{urls:?}"
    );
    assert!(
        urls.iter().all(|url| !url.ends_with("/01/2025.js")),
        "the request was already filled: {urls:?}"
    );
}

// ---------------------------------------------------------------- kept candles (the archive)

/// A rig whose clock is past the fixture rows (noon in Shanghai on 2026-12-25), so a fill paging
/// back from "now" finds them.
fn rig_after_fixtures() -> Rig {
    let mut rig = Rig::new();
    rig.clock = Arc::new(FixedClock::at(
        shanghai_midnight(2026, 12, 25) + 12 * HOUR_MS,
    ));
    rig
}

fn series(symbol: &str, length: Timeframe) -> crate::ports::archive::Series {
    crate::ports::archive::Series {
        source: DataSource::Eastmoney,
        symbol: symbol.into(),
        length,
    }
}

#[test]
fn a_live_answer_is_kept_and_served_when_eastmoney_and_tencent_are_down() {
    let rig = Rig::new();
    rig.http.on("kline/get", DAILY);
    let symbol = VenueSymbol::new(DataSource::Eastmoney, "600519.SH");
    let live = venue(&rig)
        .fetch_candles(&CandleRequest::latest(&symbol, Timeframe::DAY_1, 2))
        .expect("live candles");
    assert_eq!(live.len(), 2);
    let archive = rig
        .archive
        .candles(&series("600519.SH", Timeframe::DAY_1), 0, i64::MAX, 10)
        .expect("kept candles");
    assert_eq!(archive, live, "the live answer was stored");

    rig.http.fail(
        "push2his.eastmoney.com",
        crate::ports::http::Error::Status(503),
    );
    let again = venue(&rig)
        .fetch_candles(&CandleRequest::latest(&symbol, Timeframe::DAY_1, 2))
        .expect("kept candles through the outage");
    assert_eq!(again, live);
}

#[test]
fn a_first_fill_walks_the_daily_history_back_page_by_page_and_records_the_span() {
    let rig = rig_after_fixtures();
    rig.http.on("kline/get", DAILY);
    let kept = venue(&rig).keep_history("600519.SH").expect("kept");
    assert_eq!(kept.daily, 2);
    assert_eq!(kept.minutes, 0, "a share keeps its days only");
    let urls = rig.http.urls();
    assert_eq!(urls.len(), 1, "a page shorter than asked ends at the listing: {urls:?}");
    assert!(urls[0].contains("secid=1.600519"), "{}", urls[0]);
    assert!(urls[0].contains("klt=101"), "{}", urls[0]);
    assert!(urls[0].contains("lmt=1000"), "{}", urls[0]);
    assert!(urls[0].contains("beg=0"), "{}", urls[0]);
    let coverage = rig
        .archive
        .coverage(&series("600519.SH", Timeframe::DAY_1))
        .expect("coverage")
        .expect("downloaded");
    assert_eq!(coverage.end_ms, shanghai_midnight(2026, 12, 25) + 12 * HOUR_MS);
    assert_eq!(coverage.start_ms, shanghai_midnight(2026, 12, 17));
}

#[test]
fn a_later_fill_asks_only_for_the_newest_daily_page_and_stretches_the_span() {
    let rig = rig_after_fixtures();
    let start = shanghai_midnight(2026, 12, 25) + 12 * HOUR_MS;
    rig.http.on("kline/get", DAILY);
    venue(&rig).keep_history("600519.SH").expect("first fill");
    rig.clock.advance(Duration::from_secs(31 * 60));
    rig.http.on("kline/get", DAILY);
    venue(&rig).keep_history("600519.SH").expect("refresh");
    let urls = rig.http.urls();
    assert_eq!(urls.len(), 2, "{urls:?}");
    assert!(urls[1].contains("lmt=1000"), "{}", urls[1]);
    let coverage = rig
        .archive
        .coverage(&series("600519.SH", Timeframe::DAY_1))
        .expect("coverage")
        .expect("downloaded");
    assert_eq!(coverage.start_ms, shanghai_midnight(2026, 12, 17), "the old start holds");
    assert_eq!(coverage.end_ms, start + 31 * 60 * 1000, "the span stretches to now");
}

#[test]
fn a_fill_fails_rather_than_keeping_the_shorter_tencent_fallback() {
    let rig = rig_after_fixtures();
    rig.http.fail(
        "push2his.eastmoney.com",
        crate::ports::http::Error::Status(503),
    );
    rig.http.on("ifzq.gtimg.cn", TENCENT_DAILY);
    assert!(venue(&rig).keep_history("300133.SZ").is_err());
    assert!(
        rig.archive
            .coverage(&series("300133.SZ", Timeframe::DAY_1))
            .expect("coverage")
            .is_none(),
        "nothing was recorded as the market's whole history"
    );
}

#[test]
fn a_sector_board_keeps_its_days_and_minutes_and_draws_from_them_through_an_outage() {
    let rig = rig_after_fixtures();
    rig.http.on("kline/get", BOARD_DAILY);
    for _ in 0..5 {
        rig.http.on("kline/get", BOARD_MINUTES);
    }
    let kept = venue(&rig).keep_history("BK1222").expect("kept");
    assert_eq!(kept.daily, 2);
    assert_eq!(kept.minutes, 10, "two bars of each minute length");
    let urls = rig.http.urls();
    assert_eq!(urls.len(), 6, "one daily request and five minute lengths: {urls:?}");
    assert!(urls[0].contains("secid=90.BK1222"), "{}", urls[0]);
    assert!(urls[0].contains("klt=101"), "{}", urls[0]);
    for (url, klt) in urls[1..].iter().zip(["1", "5", "15", "30", "60"]) {
        assert!(url.contains("secid=90.BK1222"), "{url}");
        assert!(url.contains(&format!("klt={klt}")), "{url}");
    }

    // Eastmoney answers every kline request with a gateway error from here on; Tencent has no
    // sector board, so only the kept candles can draw the chart.
    for _ in 0..4 {
        rig.http.fail(
            "push2his.eastmoney.com",
            crate::ports::http::Error::Status(503),
        );
    }
    let symbol = VenueSymbol::new(DataSource::Eastmoney, "BK1222");
    let days = venue(&rig)
        .fetch_candles(&CandleRequest::latest(&symbol, Timeframe::DAY_1, 2))
        .expect("kept daily candles");
    assert_eq!(days.len(), 2);
    assert_eq!(days[1].close, 4397.79);
    assert_eq!(days[1].open_time, shanghai_midnight(2026, 12, 24));

    // Weeks are not kept themselves: they fold from the kept days.
    let weeks = venue(&rig)
        .fetch_candles(&CandleRequest::latest(&symbol, Timeframe::WEEK_1, 5))
        .expect("kept days folded into weeks");
    assert!(!weeks.is_empty());
    assert_eq!(weeks.last().map(|candle| candle.close), Some(4397.79));

    // A page of minutes comes straight from the kept minutes.
    let minutes = venue(&rig)
        .fetch_candles(&CandleRequest::latest(&symbol, Timeframe::MINUTE_5, 1))
        .expect("kept minute candles");
    assert_eq!(minutes.len(), 1);
}