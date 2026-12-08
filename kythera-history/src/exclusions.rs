//! The list of TradFi perpetuals below the data root.
//!
//! Binance lists stock, index and commodity contracts with the contract type
//! `TRADIFI_PERPETUAL`. Strategies exclude them. The public endpoint
//! `exchangeInfo` needs no API key. It shows only symbols that exist now, so
//! the list keeps every symbol that it held before.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, Result, bail};
use reqwest::Client;

use crate::is_usdt_perpetual;
use crate::sync::get;

/// File below the data root, one symbol per line.
pub const EXCLUDED_SYMBOLS: &str = "excluded_symbols.txt";

const EXCHANGE_INFO: &str = "https://fapi.binance.com/fapi/v1/exchangeInfo";
const TRADFI: &str = "TRADIFI_PERPETUAL";

/// USDT symbols of the contract type `TRADIFI_PERPETUAL` in an `exchangeInfo`
/// response, ascending.
pub fn tradfi_symbols(json: &str) -> Result<Vec<String>> {
    let info: serde_json::Value = serde_json::from_str(json).context("exchangeInfo is not JSON")?;
    let list = info
        .get("symbols")
        .and_then(serde_json::Value::as_array)
        .context("exchangeInfo without a symbols list")?;
    let mut out = BTreeSet::new();
    for entry in list {
        let field = |name: &str| entry.get(name).and_then(serde_json::Value::as_str);
        if field("contractType") == Some(TRADFI)
            && let Some(symbol) = field("symbol")
            && is_usdt_perpetual(symbol)
        {
            out.insert(symbol.to_owned());
        }
    }
    // An empty result means a changed response, not a market without TradFi.
    if out.is_empty() {
        bail!("exchangeInfo lists no USDT symbol of type {TRADFI}");
    }
    Ok(out.into_iter().collect())
}

/// The symbols of the old file content and of `new`, one per line, ascending.
pub fn merge(old: &str, new: &[String]) -> String {
    let all: BTreeSet<&str> = old
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .chain(new.iter().map(String::as_str))
        .collect();
    let mut out = String::new();
    for symbol in all {
        out.push_str(symbol);
        out.push('\n');
    }
    out
}

/// Adds the current TradFi symbols to `<root>/excluded_symbols.txt`.
/// Returns the number of symbols in the file.
pub async fn update_excluded(client: &Client, root: &Path) -> Result<usize> {
    let body = get(client, EXCHANGE_INFO, &[]).await?;
    let current = tradfi_symbols(&String::from_utf8(body)?)?;
    let path = root.join(EXCLUDED_SYMBOLS);
    let old = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| path.display().to_string()),
    };
    let text = merge(&old, &current);
    std::fs::create_dir_all(root)?;
    let partial = root.join(format!("{EXCLUDED_SYMBOLS}.part"));
    std::fs::write(&partial, &text)?;
    std::fs::rename(&partial, &path)?;
    Ok(text.lines().count())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_usdt_tradfi_symbols_are_taken() -> Result<()> {
        let json = r#"{"symbols":[
            {"symbol":"XAUUSDT","contractType":"TRADIFI_PERPETUAL","quoteAsset":"USDT"},
            {"symbol":"BTCUSDT","contractType":"PERPETUAL","quoteAsset":"USDT"},
            {"symbol":"TSLAUSDC","contractType":"TRADIFI_PERPETUAL","quoteAsset":"USDC"},
            {"symbol":"AAPLUSDT","contractType":"TRADIFI_PERPETUAL","quoteAsset":"USDT"},
            {"contractType":"TRADIFI_PERPETUAL"}
        ]}"#;
        assert_eq!(tradfi_symbols(json)?, ["AAPLUSDT", "XAUUSDT"]);
        Ok(())
    }

    #[test]
    fn a_response_without_tradfi_symbols_is_an_error() {
        assert!(tradfi_symbols(r#"{"symbols":[]}"#).is_err());
        assert!(tradfi_symbols(r#"{"code":-1}"#).is_err());
        assert!(tradfi_symbols("<html>").is_err());
    }

    #[test]
    fn the_merge_keeps_old_symbols() {
        let new = vec!["XAUUSDT".to_owned(), "AAPLUSDT".to_owned()];
        assert_eq!(
            merge("OLDUSDT\r\n\nXAUUSDT\n", &new),
            "AAPLUSDT\nOLDUSDT\nXAUUSDT\n"
        );
        assert_eq!(merge("", &new), "AAPLUSDT\nXAUUSDT\n");
    }
}
