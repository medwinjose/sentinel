//! Statistics of a run's mid path and order flow, for comparing the simulated
//! market with stylised facts of real limit order books: changes over a
//! sampling step, autocorrelations pooled over runs, excess kurtosis, and
//! least squares of the mid change on the order-flow imbalance.

/// Changes of `series` over non-overlapping steps of `step` samples:
/// x[step] − x[0], x[2·step] − x[step], …
pub fn changes(series: &[f64], step: usize) -> Vec<f64> {
    if step == 0 {
        return Vec::new();
    }
    series
        .iter()
        .step_by(step)
        .collect::<Vec<_>>()
        .windows(2)
        .map(|w| w[1] - w[0])
        .collect()
}

/// Sums of a per-sample flow over the same steps as [`changes`]: the change
/// from sample i·step to (i + 1)·step is matched with the flow recorded at
/// samples i·step + 1 … (i + 1)·step (each sample holds the flow since the
/// previous one).
pub fn interval_sums(flow: &[f64], step: usize) -> Vec<f64> {
    if step == 0 || flow.is_empty() {
        return Vec::new();
    }
    let n = (flow.len() - 1) / step;
    (0..n)
        .map(|i| flow[i * step + 1..=(i + 1) * step].iter().sum())
        .collect()
}

/// Autocorrelation at `lag` pooled over several series: each series is
/// demeaned, the lagged cross-products are summed over all series and
/// divided by the summed squares. 0 when the series have no variance.
pub fn pooled_autocorrelation(series: &[Vec<f64>], lag: usize) -> f64 {
    let (mut cross, mut squares) = (0.0, 0.0);
    for x in series {
        if x.is_empty() {
            continue;
        }
        let mean = x.iter().sum::<f64>() / x.len() as f64;
        let d: Vec<f64> = x.iter().map(|v| v - mean).collect();
        squares += d.iter().map(|v| v * v).sum::<f64>();
        cross += d
            .iter()
            .zip(d.iter().skip(lag))
            .map(|(a, b)| a * b)
            .sum::<f64>();
    }
    if squares > 0.0 {
        cross / squares
    } else {
        0.0
    }
}

/// Excess kurtosis m4 / m2² − 3 of the values (population moments); 0 when
/// they have no variance.
pub fn excess_kurtosis(x: &[f64]) -> f64 {
    if x.is_empty() {
        return 0.0;
    }
    let n = x.len() as f64;
    let mean = x.iter().sum::<f64>() / n;
    let m2 = x.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n;
    let m4 = x.iter().map(|v| (v - mean).powi(4)).sum::<f64>() / n;
    if m2 > 0.0 {
        m4 / (m2 * m2) - 3.0
    } else {
        0.0
    }
}

/// Least squares of y on a constant and x: (slope, intercept, R²). None
/// when x or y has no variance or the lengths differ.
pub fn ols(x: &[f64], y: &[f64]) -> Option<(f64, f64, f64)> {
    if x.len() != y.len() || x.len() < 2 {
        return None;
    }
    let n = x.len() as f64;
    let (mx, my) = (x.iter().sum::<f64>() / n, y.iter().sum::<f64>() / n);
    let sxx: f64 = x.iter().map(|v| (v - mx).powi(2)).sum();
    let syy: f64 = y.iter().map(|v| (v - my).powi(2)).sum();
    let sxy: f64 = x.iter().zip(y).map(|(a, b)| (a - mx) * (b - my)).sum();
    if sxx <= 0.0 || syy <= 0.0 {
        return None;
    }
    let slope = sxy / sxx;
    Some((slope, my - slope * mx, sxy * sxy / (sxx * syy)))
}

/// R² of the least squares of y on a constant, x and x². None when the
/// normal equations are singular, y has no variance or the lengths differ.
pub fn r_squared_with_square(x: &[f64], y: &[f64]) -> Option<f64> {
    if x.len() != y.len() || x.len() < 3 {
        return None;
    }
    let n = x.len() as f64;
    let (mx, my) = (x.iter().sum::<f64>() / n, y.iter().sum::<f64>() / n);
    let x2: Vec<f64> = x.iter().map(|v| v * v).collect();
    let mx2 = x2.iter().sum::<f64>() / n;
    // Centred cross-products of the regressors (a = x, b = x²) and y.
    let (mut saa, mut sab, mut sbb, mut say, mut sby, mut syy) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    for i in 0..x.len() {
        let (a, b, c) = (x[i] - mx, x2[i] - mx2, y[i] - my);
        saa += a * a;
        sab += a * b;
        sbb += b * b;
        say += a * c;
        sby += b * c;
        syy += c * c;
    }
    let det = saa * sbb - sab * sab;
    if det.abs() <= f64::EPSILON * saa * sbb || syy <= 0.0 {
        return None;
    }
    let ba = (say * sbb - sby * sab) / det;
    let bb = (sby * saa - say * sab) / det;
    Some((ba * say + bb * sby) / syy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_and_interval_sums_line_up() {
        let mid = [10.0, 11.0, 13.0, 12.0, 12.0, 15.0, 14.0];
        assert_eq!(changes(&mid, 1), vec![1.0, 2.0, -1.0, 0.0, 3.0, -1.0]);
        assert_eq!(changes(&mid, 3), vec![2.0, 2.0]);
        let flow = [9.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0];
        // Flow at samples 1..=3 belongs to the change from sample 0 to 3.
        assert_eq!(interval_sums(&flow, 3), vec![6.0, 15.0]);
        assert_eq!(interval_sums(&flow, 1).len(), changes(&mid, 1).len());
        assert!(changes(&mid, 0).is_empty());
    }

    /// Hand-computed: x = [1, −1, 1, −1] has mean 0, Σx² = 4, lag-1 products
    /// sum to −3, lag-2 products to 2.
    #[test]
    fn autocorrelation_by_hand() {
        let x = vec![vec![1.0, -1.0, 1.0, -1.0]];
        assert!((pooled_autocorrelation(&x, 1) + 0.75).abs() < 1e-12);
        assert!((pooled_autocorrelation(&x, 2) - 0.5).abs() < 1e-12);
        // Pooling demeans each series on its own: a shifted copy adds the
        // same products and squares.
        let two = vec![vec![1.0, -1.0, 1.0, -1.0], vec![6.0, 4.0, 6.0, 4.0]];
        assert!((pooled_autocorrelation(&two, 1) + 0.75).abs() < 1e-12);
        assert_eq!(pooled_autocorrelation(&[vec![2.0, 2.0]], 1), 0.0);
    }

    /// A two-point distribution ±1 has kurtosis 1 (excess −2); the values
    /// [0, 0, 0, 0, 0, 0, 0, 0, 1, −1] have m2 = 0.2, m4 = 0.2, kurtosis 5.
    #[test]
    fn kurtosis_by_hand() {
        assert!((excess_kurtosis(&[1.0, -1.0, 1.0, -1.0]) + 2.0).abs() < 1e-12);
        let mut v = vec![0.0; 8];
        v.extend([1.0, -1.0]);
        assert!((excess_kurtosis(&v) - 2.0).abs() < 1e-12);
    }

    #[test]
    fn least_squares_by_hand() {
        // y = 2x + 1 exactly.
        let x = [0.0, 1.0, 2.0, 3.0];
        let y = [1.0, 3.0, 5.0, 7.0];
        let (b, a, r2) = ols(&x, &y).expect("variance");
        assert!((b - 2.0).abs() < 1e-12 && (a - 1.0).abs() < 1e-12 && (r2 - 1.0).abs() < 1e-12);
        // x = [0, 1, 2], y = [0, 2, 1]: slope 0.5, R² = 0.25.
        let (b, _, r2) = ols(&[0.0, 1.0, 2.0], &[0.0, 2.0, 1.0]).expect("variance");
        assert!((b - 0.5).abs() < 1e-12 && (r2 - 0.25).abs() < 1e-12);
        assert!(ols(&[1.0, 1.0], &[0.0, 1.0]).is_none());
        // y = x² is fitted exactly by the quadratic, poorly by the line.
        let x = [-2.0, -1.0, 0.0, 1.0, 2.0];
        let y = [4.0, 1.0, 0.0, 1.0, 4.0];
        assert!((r_squared_with_square(&x, &y).expect("fit") - 1.0).abs() < 1e-12);
        assert!(ols(&x, &y).expect("variance").2.abs() < 1e-12);
        // The quadratic never fits worse than the line.
        let y = [1.0, 3.0, 2.0, 5.0, 4.0];
        assert!(r_squared_with_square(&x, &y).expect("fit") >= ols(&x, &y).expect("v").2 - 1e-12);
    }
}
