//! Gap report over the local archive.

use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result};

use crate::read::{read_bars, read_funding};
use crate::time_util::format_date;
use crate::{Dataset, local_symbols};

/// Coverage of one symbol in one dataset.
#[derive(Debug, Default, PartialEq)]
pub struct Coverage {
    pub rows: usize,
    pub first: i64,
    pub last: i64,
    pub missing: usize,
    pub longest_gap: usize,
    pub gaps: usize,
}

/// `times` ascending, `step` the expected distance. A distance is rounded to
/// whole steps because funding times jitter by milliseconds.
pub fn coverage(times: &[i64], step: i64) -> Coverage {
    let (Some(&first), Some(&last)) = (times.first(), times.last()) else {
        return Coverage::default();
    };
    let mut c = Coverage {
        rows: times.len(),
        first,
        last,
        ..Coverage::default()
    };
    for pair in times.windows(2) {
        let steps = (pair[1] - pair[0] + step / 2) / step;
        let missing = usize::try_from(steps - 1).unwrap_or(0);
        if missing > 0 {
            c.gaps += 1;
            c.missing += missing;
            c.longest_gap = c.longest_gap.max(missing);
        }
    }
    c
}

/// Writes `reports/gaps.csv` and returns a summary per dataset.
///
/// Rows without a trade count as missing. Funding has no fixed grid, so a gap
/// there means a distance of more than 8 hours.
pub fn write_gap_report(root: &Path) -> Result<String> {
    const FUNDING_STEP: i64 = 8 * 3_600_000;
    let mut csv = String::from("dataset,symbol,first,last,rows,missing,gaps,longest_gap\n");
    let mut summary = String::new();
    for dataset in Dataset::ALL {
        let symbols = local_symbols(root, dataset)
            .with_context(|| format!("cannot read {} below the data root", dataset.name()))?;
        let (mut with_gaps, mut rows, mut missing) = (0, 0, 0);
        for symbol in &symbols {
            let times: Vec<i64> = match dataset.bar_ms() {
                Some(_) => read_bars(root, dataset, symbol, 0, i64::MAX)?
                    .iter()
                    .map(|b| b.open_time)
                    .collect(),
                None => read_funding(root, symbol, 0, i64::MAX)?
                    .iter()
                    .map(|f| f.time)
                    .collect(),
            };
            let c = coverage(&times, dataset.bar_ms().unwrap_or(FUNDING_STEP));
            rows += c.rows;
            missing += c.missing;
            with_gaps += usize::from(c.gaps > 0);
            writeln!(
                csv,
                "{},{symbol},{},{},{},{},{},{}",
                dataset.name(),
                format_date(c.first),
                format_date(c.last),
                c.rows,
                c.missing,
                c.gaps,
                c.longest_gap
            )?;
        }
        writeln!(
            summary,
            "{}: {} symbols, {rows} rows, {missing} missing, {with_gaps} symbols with gaps",
            dataset.name(),
            symbols.len()
        )?;
    }
    let dir = root.join("reports");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("gaps.csv"), csv)?;
    std::fs::write(dir.join("gaps_summary.txt"), &summary)?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gaps_are_counted_with_jitter_ignored() {
        let c = coverage(&[0, 101, 200, 500, 600], 100);
        assert_eq!((c.missing, c.gaps, c.longest_gap), (2, 1, 2));
        assert_eq!(coverage(&[], 100), Coverage::default());
    }
}
