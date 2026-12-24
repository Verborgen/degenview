//! Eastmoney (东方财富) charts the Shanghai, Shenzhen and Beijing exchanges' A shares, funds and
//! indices. A market is written with its exchange suffix, as TradingView writes it: `600519.SH`
//! (Shanghai), `000001.SZ` (Shenzhen), `920185.BJ` (Beijing); `000001.SH` is the Shanghai
//! Composite and `000001.SZ` the Ping An Bank, the two told apart by the suffix.
//!
//! A person may type a bare six-digit code, or a market prefix (`SH600519`, `sz000001`): a bare
//! code is read as a share, by the exchange its first digit belongs to (`6` and `5` Shanghai,
//! `0`, `1`, `2` and `3` Shenzhen, `4`, `8` and `9` Beijing). Indices without a company behind
//! them keep their suffix when typed (`000300.SH`).
//!
//! An index is a `.SH` code beginning with `0` (the Shanghai indices: 000001, 000300, 000688),
//! a `.SZ` code beginning with `399` (the Shenzhen indices) or a `.BJ` code beginning with `899`
//! (the Beijing index 899050).
//!
//! Eastmoney's own sector boards (板块) are written `BK` and digits as the venue names them,
//! `BK1222` (影视院线), with no exchange suffix: they have no exchange and no company behind
//! them, and are read as indices quoted in points.

use super::SymbolGrammar;

const EXCHANGES: [&str; 3] = ["SH", "SZ", "BJ"];

/// Whether `id` names one of Eastmoney's sector boards: `BK` and up to six digits, like `BK1222`.
pub fn is_board(id: &str) -> bool {
    let id = canonical(id);
    let Some(digits) = id.strip_prefix("BK") else {
        return false;
    };
    !digits.is_empty()
        && digits.len() <= 6
        && digits.bytes().all(|byte| byte.is_ascii_digit())
}

/// Whether `id` names an index of one of the three exchanges, or a sector board.
pub fn is_index(id: &str) -> bool {
    if is_board(id) {
        return true;
    }
    let id = canonical(id);
    let Some((code, exchange)) = split(&id) else {
        return false;
    };
    match exchange {
        "SH" => code.starts_with('0'),
        "SZ" => code.starts_with("399"),
        "BJ" => code.starts_with("899"),
        _ => false,
    }
}

/// Whether `id` names a market of the three exchanges or a sector board.
pub fn is_known(id: &str) -> bool {
    let canonical = canonical(id);
    is_board(&canonical) || split(&canonical).is_some()
}

/// `id` as this venue writes it: `600519.SH`, `000001.SZ`, `920185.BJ`. Text that is not an
/// exchange code is upper-cased as typed (the venue then finds no such market).
pub fn canonical(id: &str) -> String {
    let upper = id.trim().to_uppercase();
    if upper.is_empty() {
        return upper;
    }
    if let Some((code, exchange)) = split(&upper) {
        return format!("{code}.{exchange}");
    }
    // A prefix (`SH600519`) or a Yahoo-style suffix (`600519.SS`) is read into the same form.
    if upper.len() == 8
        && let Some(exchange) = EXCHANGES
            .iter()
            .copied()
            .find(|exchange| upper.starts_with(*exchange))
        && upper[2..].bytes().all(|byte| byte.is_ascii_digit())
    {
        return format!("{}.{exchange}", &upper[2..]);
    }
    // A bare six-digit code is a share of the exchange its first digit belongs to.
    if upper.len() == 6 && upper.bytes().all(|byte| byte.is_ascii_digit()) {
        let exchange = match upper.as_bytes()[0] {
            b'6' | b'5' => "SH",
            b'4' | b'8' | b'9' => "BJ",
            _ => "SZ",
        };
        return format!("{upper}.{exchange}");
    }
    upper
}

/// The six digits and the exchange of a code written `NNNNNN.EX`.
fn split(upper: &str) -> Option<(&str, &'static str)> {
    let (code, suffix) = upper.split_once('.')?;
    if code.len() != 6 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let exchange = match suffix {
        "SH" | "SS" => "SH",
        "SZ" => "SZ",
        "BJ" => "BJ",
        _ => return None,
    };
    Some((code, exchange))
}

pub struct Grammar;

impl SymbolGrammar for Grammar {
    fn id(&self, symbol: &str) -> String {
        canonical(symbol)
    }

    fn display(&self, symbol: &str) -> String {
        canonical(symbol)
    }
}