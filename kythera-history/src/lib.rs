//! The public Binance archive `data.binance.vision`, USDT-M perpetual futures.
//!
//! The archive keeps delisted symbols. No API key is necessary.
//!
//! Local layout below the data root:
//!
//! ```text
//! klines/<interval>/<SYMBOL>/<SYMBOL>-<interval>-<YYYY-MM>.zip(.CHECKSUM)
//! funding/<SYMBOL>/<SYMBOL>-fundingRate-<YYYY-MM>.zip(.CHECKSUM)
//! excluded_symbols.txt
//! sync_complete.txt
//! ```

pub mod exclusions;
pub mod read;
pub mod report;
pub mod sync;
pub mod time_util;

use std::path::{Path, PathBuf};

#[cfg(test)]
mod test_dir {
    use std::path::{Path, PathBuf};

    /// Empty directory below the temporary directory, removed on drop.
    pub struct TestDir(PathBuf);

    impl TestDir {
        pub fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "kythera-history-test-{}-{name}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// Written below the data root after a full sync without a failed file.
/// Its content is `N symbols from YYYY-MM`.
pub const SYNC_STATUS: &str = "sync_complete.txt";

/// Content of the completeness marker.
pub fn sync_status_text(symbols: usize, from_month: &str) -> String {
    format!("{symbols} symbols from {from_month}\n")
}

/// First month of the full sync that wrote the completeness marker `text`.
/// `None` when the text does not have the form `N symbols from YYYY-MM`.
pub fn sync_from_month(text: &str) -> Option<&str> {
    let (count, month) = text.trim().split_once(" symbols from ")?;
    (!count.is_empty() && count.bytes().all(|b| b.is_ascii_digit()) && is_month(month))
        .then_some(month)
}

/// `YYYY-MM` with a month from 01 to 12. Months of this shape compare
/// correctly as text.
pub fn is_month(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() == 7
        && b[4] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || c.is_ascii_digit())
        && ("01"..="12").contains(&&text[5..])
}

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

    #[test]
    fn the_marker_gives_its_first_month() {
        assert_eq!(
            sync_from_month("712 symbols from 2020-01\n"),
            Some("2020-01")
        );
        assert_eq!(
            sync_from_month(&sync_status_text(5, "2019-12")),
            Some("2019-12")
        );
        assert_eq!(sync_from_month("712 symbols from 2020-13"), None);
        assert_eq!(sync_from_month("symbols from 2020-01"), None);
        assert_eq!(sync_from_month("x symbols from 2020-01"), None);
        assert_eq!(sync_from_month("712 symbols from 2020-01 extra"), None);
        assert_eq!(sync_from_month(""), None);
    }

    #[test]
    fn months_need_the_full_shape() {
        assert!(is_month("2020-01"));
        assert!(!is_month("2020-1"));
        assert!(!is_month("2020-00"));
        assert!(!is_month("20a0-01"));
    }
}
