//! The public Binance archive `data.binance.vision`, USDT-M perpetual futures.
//!
//! The archive keeps delisted symbols. No API key is necessary.
//!
//! Local layout below the data root:
//!
//! ```text
//! klines/<interval>/<SYMBOL>/<SYMBOL>-<interval>-<YYYY-MM>.zip(.CHECKSUM)
//! funding/<SYMBOL>/<SYMBOL>-fundingRate-<YYYY-MM>.zip(.CHECKSUM)
//! ```

pub mod read;
pub mod report;
pub mod sync;
pub mod time_util;

use std::path::{Path, PathBuf};

/// Written below the data root after a full sync without a failed file.
pub const SYNC_STATUS: &str = "sync_complete.txt";

/// One kind of archive data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dataset {
    Klines15m,
    Klines1h,
    Funding,
}

impl Dataset {
    pub const ALL: [Self; 3] = [Self::Klines15m, Self::Klines1h, Self::Funding];

    /// Distance of two rows, for klines.
    pub fn bar_ms(self) -> Option<i64> {
        match self {
            Self::Klines15m => Some(900_000),
            Self::Klines1h => Some(3_600_000),
            Self::Funding => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Klines15m => "klines-15m",
            Self::Klines1h => "klines-1h",
            Self::Funding => "funding",
        }
    }

    pub fn remote_prefix(self, symbol: &str) -> String {
        const BASE: &str = "data/futures/um/monthly";
        match self {
            Self::Klines15m => format!("{BASE}/klines/{symbol}/15m/"),
            Self::Klines1h => format!("{BASE}/klines/{symbol}/1h/"),
            Self::Funding => format!("{BASE}/fundingRate/{symbol}/"),
        }
    }

    pub fn local_dir(self, root: &Path) -> PathBuf {
        match self {
            Self::Klines15m => root.join("klines").join("15m"),
            Self::Klines1h => root.join("klines").join("1h"),
            Self::Funding => root.join("funding"),
        }
    }
}

/// A USDT-margined perpetual. Delivery contracts carry a `_YYMMDD` suffix.
/// The name also becomes a directory, so path characters are refused.
pub fn is_usdt_perpetual(symbol: &str) -> bool {
    symbol.len() > 4 && symbol.ends_with("USDT") && symbol.chars().all(char::is_alphanumeric)
}

/// Symbols with local data of `dataset`, ascending.
pub fn local_symbols(root: &Path, dataset: Dataset) -> std::io::Result<Vec<String>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dataset.local_dir(root))? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Some(name) = entry.file_name().to_str()
        {
            out.push(name.to_owned());
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_usdt_perpetuals_with_safe_names_pass() {
        assert!(is_usdt_perpetual("BTCUSDT"));
        assert!(is_usdt_perpetual("1000PEPEUSDT"));
        assert!(is_usdt_perpetual("币安人生USDT"));
        assert!(!is_usdt_perpetual("BTCUSDT_210326"));
        assert!(!is_usdt_perpetual("BTCBUSD"));
        assert!(!is_usdt_perpetual("../xUSDT"));
        assert!(!is_usdt_perpetual("USDT"));
    }
}
