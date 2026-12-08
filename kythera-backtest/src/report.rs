//! Statistics over weekly returns.

use crate::engine::Week;

#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub n: usize,
    pub mean: f64,
    pub median: f64,
    pub std: f64,
    pub t_stat: f64,
    pub share_positive: f64,
    /// Compounded return over all weeks.
    pub total: f64,
    pub worst: f64,
    pub best: f64,
}

pub fn stats(returns: &[f64]) -> Stats {
    let n = returns.len();
    if n == 0 {
        return Stats::default();
    }
    let mean = returns.iter().sum::<f64>() / n as f64;
    let var = if n > 1 {
        returns.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (n - 1) as f64
    } else {
        0.0
    };
    let std = var.sqrt();
    let mut sorted = returns.to_vec();
    sorted.sort_by(f64::total_cmp);
    let median = if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    };
    Stats {
        n,
        mean,
        median,
        std,
        t_stat: if std > 0.0 {
            mean / std * (n as f64).sqrt()
        } else {
            0.0
        },
        share_positive: returns.iter().filter(|r| **r > 0.0).count() as f64 / n as f64,
        total: returns.iter().map(|r| 1.0 + r).product::<f64>() - 1.0,
        worst: sorted[0],
        best: sorted[n - 1],
    }
}

/// Mean after the `k` best returns are removed.
pub fn mean_without_best(returns: &[f64], k: usize) -> f64 {
    let mut sorted = returns.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted.truncate(sorted.len().saturating_sub(k));
    stats(&sorted).mean
}

/// Largest fall from a peak, as a positive fraction.
pub fn max_drawdown(equity: impl IntoIterator<Item = f64>) -> f64 {
    let mut peak = f64::MIN;
    let mut worst: f64 = 0.0;
    for e in equity {
        peak = peak.max(e);
        if peak > 0.0 {
            worst = worst.max((peak - e) / peak);
        }
    }
    worst
}

pub fn net_returns<'a>(weeks: impl IntoIterator<Item = &'a Week>) -> Vec<f64> {
    weeks.into_iter().map(|w| w.net).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statistics_of_a_small_sample() {
        let s = stats(&[0.1, -0.1, 0.3]);
        assert!((s.mean - 0.1).abs() < 1e-12);
        assert!((s.median - 0.1).abs() < 1e-12);
        assert!((s.std - 0.2).abs() < 1e-12);
        assert!((s.total - (1.1 * 0.9 * 1.3 - 1.0)).abs() < 1e-12);
        assert!((mean_without_best(&[0.1, -0.1, 0.3], 1) - 0.0).abs() < 1e-12);
    }

    #[test]
    fn drawdown_is_measured_from_the_running_peak() {
        let dd = max_drawdown([100.0, 120.0, 90.0, 130.0, 117.0]);
        assert!((dd - 0.25).abs() < 1e-12);
    }
}
