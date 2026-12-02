"""Maximum likelihood calibration of a univariate exponential Hawkes process.

The intensity is lambda(t) = mu + alpha * sum_{t_i < t} exp(-beta * (t - t_i)),
with branching ratio n = alpha / beta. The fit maximises the log-likelihood in
the coordinates theta = (log mu, logit n, log beta), in which positivity and
stationarity (n < 1) hold by construction and every coordinate is of order
one, using the analytic gradient. It starts from a grid of points, keeps the
three with the lowest negative log-likelihood, runs L-BFGS-B from each and
keeps the best result. Standard errors come from the inverse of the Hessian of
the negative log-likelihood in (mu, alpha, beta).

Exchange timestamps are truncated (to 1 ms for Binance), so several events can
share a timestamp. A Hawkes process has no simultaneous events, and ties
broken by a tiny offset look like clusters a very fast kernel can explain.
`load_event_stream_parquet` therefore spreads each timestamp uniformly over
its resolution interval, or keeps one event per distinct timestamp.
"""

import argparse
import json
import math
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any

import numpy as np
import pandas as pd
from scipy.optimize import minimize

from sentinel_analysis.hawkes.kernels import ExponentialKernel
from sentinel_analysis.hawkes.model import HawkesProcess

# A fit is flagged when the branching ratio or the decay rate is at an edge of
# what the data can identify.
MAX_BRANCHING_RATIO = 0.999
MIN_BETA = 1e-4
MAX_BETA = 1e6

# Bounds on theta, wide enough never to bind in a fit that is not flagged; they
# keep exp and the logistic function finite.
THETA_BOUNDS = [(-25.0, 15.0), (-20.0, 20.0), (math.log(1e-7), math.log(1e9))]

# L-BFGS-B can stop its line search at the optimum once the objective's
# rounding error is larger than the decrease it looks for, and then reports
# failure. The fit counts as converged when every component of the gradient in
# theta is below this many nats.
GRADIENT_TOLERANCE = 1e-3

START_BRANCHING = (0.2, 0.5, 0.8)
START_BETA = (0.01, 0.1, 1.0, 10.0, 100.0, 1_000.0, 10_000.0)


@dataclass
class HawkesCalibrationResult:
    """Fitted parameters, uncertainty and optimiser diagnostics."""

    fitted_mu: float
    fitted_alpha: float
    fitted_beta: float
    branching_ratio: float
    log_likelihood: float
    aic: float
    bic: float
    n_events: int
    t_duration: float
    mu_se: float
    alpha_se: float
    beta_se: float
    mu_ci_95: tuple[float, float]
    alpha_ci_95: tuple[float, float]
    beta_ci_95: tuple[float, float]
    convergence_success: bool
    is_boundary_pinned: bool
    pinned_parameters: list[str]
    optimizer_status: int
    optimizer_message: str
    n_evaluations: int
    branching_ratio_se: float = 0.0
    branching_ratio_ci_95: tuple[float, float] = (0.0, 0.0)
    is_degenerate: bool = False
    degeneracy_reason: str | None = None
    duplicate_timestamp_ratio: float = 0.0
    ci_method: str = "asymptotic_hessian"
    starts: list[dict[str, float]] = field(default_factory=list)

    def to_dict(self) -> dict[str, Any]:
        d = asdict(self)
        for k in ("mu_ci_95", "alpha_ci_95", "beta_ci_95", "branching_ratio_ci_95"):
            d[k] = list(getattr(self, k))
        return d


def _loglik_and_grad(
    mu: float, alpha: float, beta: float, times: list[float], T_end: float
) -> tuple[float, np.ndarray]:
    """Log-likelihood and its gradient in (mu, alpha, beta), one pass over the events.

    With R_i = sum_{j<i} exp(-beta (t_i - t_j)) and S_i = -dR_i/dbeta:
    R_i = e_i (1 + R_{i-1}), S_i = e_i (S_{i-1} + d_i (1 + R_{i-1})), where
    d_i = t_i - t_{i-1} and e_i = exp(-beta d_i).
    """
    ll = 0.0
    g_mu = g_alpha = g_beta = 0.0
    r = s = 0.0
    prev: float | None = None
    for t in times:
        if prev is not None:
            d = t - prev
            e = math.exp(-beta * d)
            s = e * (s + d * (1.0 + r))
            r = e * (1.0 + r)
        lam = mu + alpha * r
        if lam <= 0.0:
            return -math.inf, np.zeros(3)
        ll += math.log(lam)
        inv = 1.0 / lam
        g_mu += inv
        g_alpha += r * inv
        g_beta -= alpha * s * inv
        prev = t
    arr = np.asarray(times, dtype=np.float64)
    rest = T_end - arr
    tail = np.exp(-beta * rest)
    one_minus = float(np.sum(1.0 - tail))
    ll -= mu * T_end + (alpha / beta) * one_minus
    g_mu -= T_end
    g_alpha -= one_minus / beta
    g_beta += (alpha / beta**2) * one_minus - (alpha / beta) * float(np.sum(rest * tail))
    return ll, np.array([g_mu, g_alpha, g_beta])


def hawkes_log_likelihood(
    mu: float, alpha: float, beta: float, event_times: np.ndarray, T_end: float
) -> float:
    """Log-likelihood of sorted event times on [0, T_end]."""
    return _loglik_and_grad(mu, alpha, beta, list(map(float, event_times)), T_end)[0]


def fast_hawkes_neg_log_likelihood(
    params: np.ndarray,
    event_times: np.ndarray,
    T_end: float,
) -> float:
    """Negative log-likelihood at params = [mu, alpha, beta]; 1e12 outside mu > 0,
    alpha >= 0, beta > 0. No stationarity penalty is added."""
    mu, alpha, beta = (float(p) for p in params)
    if mu <= 0 or alpha < 0 or beta <= 0:
        return 1e12
    ll = hawkes_log_likelihood(mu, alpha, beta, np.asarray(event_times), T_end)
    return -ll if math.isfinite(ll) else 1e12


def _from_theta(theta: np.ndarray) -> tuple[float, float, float, float]:
    mu = math.exp(theta[0])
    n = 1.0 / (1.0 + math.exp(-theta[1]))
    beta = math.exp(theta[2])
    return mu, n * beta, beta, n


def _objective(theta: np.ndarray, times: list[float], T_end: float) -> tuple[float, np.ndarray]:
    """Negative log-likelihood and its gradient in theta."""
    mu, alpha, beta, n = _from_theta(theta)
    ll, g = _loglik_and_grad(mu, alpha, beta, times, T_end)
    if not math.isfinite(ll):
        return 1e12, np.zeros(3)
    g_mu, g_alpha, g_beta = g
    grad = np.array(
        [
            g_mu * mu,
            g_alpha * beta * n * (1.0 - n),
            g_beta * beta + g_alpha * alpha,
        ]
    )
    return -ll, -grad


def _hessian(params: np.ndarray, times: list[float], T_end: float, h_rel: float = 1e-5) -> np.ndarray:
    """Hessian of the negative log-likelihood in (mu, alpha, beta), by central
    differences of the analytic gradient."""
    h = h_rel * np.maximum(np.abs(params), 1e-8)
    hess = np.zeros((3, 3))
    for i in range(3):
        up, down = params.copy(), params.copy()
        up[i] += h[i]
        down[i] -= h[i]
        g_up = _loglik_and_grad(*up, times, T_end)[1]
        g_down = _loglik_and_grad(*down, times, T_end)[1]
        hess[:, i] = -(g_up - g_down) / (2.0 * h[i])
    return 0.5 * (hess + hess.T)


def calibrate_hawkes(
    events: np.ndarray | list[float] | pd.Series,
    T_end: float | None = None,
    initial_guess: tuple[float, float, float] | None = None,
    seed: int = 42,
) -> HawkesCalibrationResult:
    """Fit mu, alpha and beta by maximum likelihood.

    events: event times in seconds (sorted here). T_end: end of the observation
    window (default: the last event). initial_guess: an extra start
    (mu, alpha, beta) with alpha < beta, added to the grid. seed is kept for
    the interface; the fit itself uses no random numbers.
    """
    del seed
    event_times = np.sort(np.asarray(events, dtype=np.float64))
    N = len(event_times)
    if N < 5:
        raise ValueError(f"Insufficient event count ({N}) for Hawkes MLE calibration.")
    duration = float(T_end) if T_end is not None else max(float(event_times[-1]), 1.0)
    times = event_times.tolist()

    diffs = np.diff(event_times)
    duplicate_ratio = float(np.mean(diffs < 1.1e-6)) if len(diffs) else 0.0
    is_degenerate = duplicate_ratio > 0.05
    degeneracy_reason = (
        f"{duplicate_ratio * 100:.2f}% of consecutive events are less than 1.1 us apart; "
        "a Hawkes process has no simultaneous events, so ties should be spread over "
        "the timestamp resolution first."
        if is_degenerate
        else None
    )

    rate = N / duration
    starts = [
        np.array([math.log((1.0 - n) * rate), math.log(n / (1.0 - n)), math.log(b)])
        for n in START_BRANCHING
        for b in START_BETA
    ]
    if initial_guess is not None:
        mu0, a0, b0 = (float(x) for x in initial_guess)
        n0 = min(max(a0 / b0, 1e-6), 1.0 - 1e-6)
        starts.append(np.array([math.log(mu0), math.log(n0 / (1.0 - n0)), math.log(b0)]))
    scored = sorted(starts, key=lambda th: _objective(th, times, duration)[0])
    best = None
    evaluations = 0
    for th0 in scored[:3]:
        res = minimize(
            _objective,
            th0,
            args=(times, duration),
            jac=True,
            method="L-BFGS-B",
            bounds=THETA_BOUNDS,
            options={"maxiter": 2000, "ftol": 1e-13, "gtol": 1e-7},
        )
        evaluations += int(res.nfev)
        if best is None or res.fun < best.fun:
            best = res
    assert best is not None
    if initial_guess is not None and not any(np.array_equal(s, starts[-1]) for s in scored[:3]):
        # The caller's start is always tried as well.
        res = minimize(
            _objective,
            starts[-1],
            args=(times, duration),
            jac=True,
            method="L-BFGS-B",
            bounds=THETA_BOUNDS,
            options={"maxiter": 2000, "ftol": 1e-13, "gtol": 1e-7},
        )
        evaluations += int(res.nfev)
        if res.fun < best.fun:
            best = res

    mu, alpha, beta, n = _from_theta(best.x)
    params = np.array([mu, alpha, beta])
    log_likelihood = -float(best.fun)
    final_gradient = _objective(best.x, times, duration)[1]
    converged = bool(best.success) or bool(np.max(np.abs(final_gradient)) < GRADIENT_TOLERANCE)

    pinned: list[str] = []
    if n > MAX_BRANCHING_RATIO:
        pinned.append("branching_ratio")
    if beta > MAX_BETA or beta < MIN_BETA:
        pinned.append("beta")

    try:
        cov = np.linalg.inv(_hessian(params, times, duration))
        var = np.diag(cov)
        se = np.sqrt(np.where(var > 0, var, np.nan))
        # Delta method for n = alpha / beta.
        grad_n = np.array([0.0, 1.0 / beta, -alpha / beta**2])
        var_n = float(grad_n @ cov @ grad_n)
        se_n = math.sqrt(var_n) if var_n > 0 else math.nan
    except np.linalg.LinAlgError:
        se = np.full(3, np.nan)
        se_n = math.nan

    def ci(x: float, s: float) -> tuple[float, float]:
        return (x - 1.96 * s, x + 1.96 * s)

    k = 3
    return HawkesCalibrationResult(
        fitted_mu=mu,
        fitted_alpha=alpha,
        fitted_beta=beta,
        branching_ratio=n,
        log_likelihood=log_likelihood,
        aic=2.0 * k - 2.0 * log_likelihood,
        bic=k * math.log(N) - 2.0 * log_likelihood,
        n_events=N,
        t_duration=duration,
        mu_se=float(se[0]),
        alpha_se=float(se[1]),
        beta_se=float(se[2]),
        mu_ci_95=ci(mu, float(se[0])),
        alpha_ci_95=ci(alpha, float(se[1])),
        beta_ci_95=ci(beta, float(se[2])),
        convergence_success=converged,
        is_boundary_pinned=bool(pinned),
        pinned_parameters=pinned,
        optimizer_status=int(best.status),
        optimizer_message=f"{best.message}; max |gradient in theta| {np.max(np.abs(final_gradient)):.2e}",
        n_evaluations=evaluations,
        branching_ratio_se=se_n,
        branching_ratio_ci_95=ci(n, se_n),
        is_degenerate=is_degenerate,
        degeneracy_reason=degeneracy_reason,
        duplicate_timestamp_ratio=duplicate_ratio,
        starts=[
            {"mu": _from_theta(s)[0], "alpha": _from_theta(s)[1], "beta": _from_theta(s)[2]}
            for s in scored[:3]
        ],
    )


def spread_ties(
    event_times: np.ndarray, resolution: float = 1e-3, seed: int = 42
) -> np.ndarray:
    """Move each time by an independent uniform draw in [0, resolution), seeded,
    so that events truncated to the same timestamp are spread over the interval
    they could have occurred in."""
    rng = np.random.default_rng(seed)
    times = np.asarray(event_times, dtype=np.float64)
    return np.sort(times + rng.uniform(0.0, resolution, size=len(times)))


def load_event_stream_parquet(
    data_path: Path | str,
    filter_trades_only: bool = True,
    seed: int = 42,
    resolution: float = 1e-3,
    ties: str = "spread",
) -> np.ndarray:
    """Load a preprocessed Parquet event stream and return trade times in seconds.

    ties: "spread" (each time moved uniformly within its `resolution` interval,
    seeded) or "distinct" (one event per distinct timestamp).
    """
    df = pd.read_parquet(data_path)
    if "timestamp" not in df.columns:
        raise ValueError(f"Parquet file {data_path} does not contain 'timestamp' column.")
    if filter_trades_only and "event_type" in df.columns and (df["event_type"] == "trade").any():
        df = df[df["event_type"] == "trade"]
    timestamps = np.sort(df["timestamp"].to_numpy(dtype=np.float64))
    if ties == "spread":
        return spread_ties(timestamps, resolution, seed)
    if ties == "distinct":
        return np.unique(timestamps)
    raise ValueError(f"unknown ties option {ties!r}")


def main() -> None:
    parser = argparse.ArgumentParser(description="Calibrate a Hawkes process by maximum likelihood.")
    parser.add_argument("--data", type=str, required=True, help="Preprocessed Parquet event stream")
    parser.add_argument("--seed", type=int, default=42, help="Seed of the within-resolution spread")
    parser.add_argument("--ties", choices=["spread", "distinct"], default="spread")
    parser.add_argument("--resolution", type=float, default=1e-3, help="Timestamp resolution, seconds")
    parser.add_argument("--out", type=str, default=None, help="Write the results as JSON to this file")
    args = parser.parse_args()

    from sentinel_analysis.hawkes.validation import (
        compute_transformed_residuals,
        evaluate_goodness_of_fit,
    )

    event_times = load_event_stream_parquet(
        Path(args.data), seed=args.seed, resolution=args.resolution, ties=args.ties
    )
    result = calibrate_hawkes(events=event_times)
    model = HawkesProcess(
        mu=result.fitted_mu, kernels=ExponentialKernel(result.fitted_alpha, result.fitted_beta)
    )
    gof = evaluate_goodness_of_fit(compute_transformed_residuals(model, event_times))

    print(f"data {args.data}, ties {args.ties}, seed {args.seed}, N {result.n_events}, T {result.t_duration:.3f} s")
    print(
        f"mu {result.fitted_mu:.6g} [{result.mu_ci_95[0]:.6g}, {result.mu_ci_95[1]:.6g}] /s, "
        f"alpha {result.fitted_alpha:.6g} [{result.alpha_ci_95[0]:.6g}, {result.alpha_ci_95[1]:.6g}] /s, "
        f"beta {result.fitted_beta:.6g} [{result.beta_ci_95[0]:.6g}, {result.beta_ci_95[1]:.6g}] /s, "
        f"n {result.branching_ratio:.4f} [{result.branching_ratio_ci_95[0]:.4f}, {result.branching_ratio_ci_95[1]:.4f}]"
    )
    print(
        f"log-likelihood {result.log_likelihood:.3f}, converged {result.convergence_success}, "
        f"flagged {result.pinned_parameters}, evaluations {result.n_evaluations}"
    )
    print(
        f"KS D {gof.ks_stat:.4f} p {gof.ks_pvalue:.3g}; Ljung-Box Q {gof.ljung_box_stat:.2f} "
        f"p {gof.ljung_box_pvalue:.3g}; fit accepted at 1%: {gof.is_valid_fit}"
    )
    if args.out:
        out = result.to_dict()
        out["goodness_of_fit"] = gof.to_dict()
        out["ties"] = args.ties
        out["seed"] = args.seed
        Path(args.out).write_text(json.dumps(out, indent=2), encoding="utf-8")


if __name__ == "__main__":
    main()
