"""Multivariate Hawkes process with sum-of-exponential kernels on fixed timescales and a
baseline that is piecewise constant on clock hours.

Intensity of type i:

    lambda_i(t) = mu_i(t) + sum_j sum_k a_ijk * beta_k * sum_{t_m^j < t} exp(-beta_k (t - t_m^j))

a_ijk >= 0 is the mass of the kernel from type j to type i on timescale 1/beta_k, so
N_ij = sum_k a_ijk is the mean number of type-i events triggered by one type-j event and the
branching ratio is the spectral radius of N. With the decay rates fixed, the log-likelihood is
a sum of logarithms of functions linear in (mu, a) minus a linear term, hence concave in them
when mu is linear in its parameters. Everything the likelihood needs is computed once from
the event times (``build_sample``); a fit, and every bootstrap refit, then works on those
arrays only.

Data are given as windows: stretches of time observed without interruption. History is
reset at the start of each window, and the first ``burn_in`` seconds of a window only feed
the history. The rest of a window is cut into pieces at clock blocks; a piece lies inside one
clock hour (blocks divide the hour), which is the baseline bin it uses, and pieces are the
units of the bootstrap.
"""

from __future__ import annotations

import math
from dataclasses import dataclass, field

import numpy as np
from scipy.optimize import minimize

TIMESCALES = (0.01, 0.1, 1.0, 10.0, 100.0)
HOUR = 3600.0
DAY = 86400.0
MU_FLOOR = 1e-9
RUNGS = ("B0", "B1", "B2")
MODELS = ("M0", "M1", "M2")


@dataclass
class Window:
    """Events of one uninterrupted stretch [start, end) in seconds, sorted by time."""

    start: float
    end: float
    times: np.ndarray
    types: np.ndarray


# ---------------------------------------------------------------------------
# Exponential states
# ---------------------------------------------------------------------------


def window_states(
    times: np.ndarray, types: np.ndarray, d: int, betas: np.ndarray, probes: np.ndarray
) -> tuple[np.ndarray, np.ndarray]:
    """S_jk(t) = sum over type-j events strictly before t of exp(-beta_k (t - t_m)), at every
    event (just before it) and at every probe time. Columns are ordered j * K + k. Probes and
    events at the same time: the probe is taken first (the event is not before it)."""
    K = len(betas)
    n, m = len(times), len(probes)
    ev = np.empty((n, d * K))
    pr = np.empty((m, d * K))
    st = [0.0] * (d * K)
    b = [float(x) for x in betas]
    t_prev = None
    i = j = 0
    tl = times.tolist()
    yl = types.tolist()
    pl = probes.tolist()
    while i < n or j < m:
        take_probe = j < m and (i >= n or pl[j] <= tl[i])
        t = pl[j] if take_probe else tl[i]
        if t_prev is not None and t != t_prev:
            dt = t - t_prev
            dec = [math.exp(-bk * dt) for bk in b]
            for c in range(d):
                base = c * K
                for k in range(K):
                    st[base + k] *= dec[k]
        t_prev = t
        if take_probe:
            pr[j] = st
            j += 1
        else:
            ev[i] = st
            base = yl[i] * K
            for k in range(K):
                st[base + k] += 1.0
            i += 1
    return ev, pr


# ---------------------------------------------------------------------------
# Sample: the sufficient statistics of a set of windows
# ---------------------------------------------------------------------------


@dataclass
class Sample:
    d: int
    betas: np.ndarray
    # likelihood events
    ev_type: np.ndarray
    ev_piece: np.ndarray
    R: np.ndarray  # (n, d*K): beta_k * S_jk just before the event
    # pieces
    piece_start: np.ndarray
    piece_len: np.ndarray
    piece_bin: np.ndarray
    piece_block: np.ndarray
    C: (
        np.ndarray
    )  # (P, d*K): integral over the piece of the unit-mass kernels of past events
    piece_count: np.ndarray  # (P, d) events of each type
    # baseline bins: (day, hour) with day an absolute day number
    bin_day: np.ndarray
    bin_hour: np.ndarray
    dropped_seconds: float = 0.0
    dropped_events: int = 0
    burn_in_events: int = 0
    _by_type: list = field(default_factory=list, repr=False)

    @property
    def K(self) -> int:
        return len(self.betas)

    @property
    def n_events(self) -> int:
        return len(self.ev_type)

    @property
    def n_pieces(self) -> int:
        return len(self.piece_len)

    @property
    def n_bins(self) -> int:
        return len(self.bin_day)

    def __getstate__(self):
        # the per-type cache doubles the size; rebuilt on demand
        state = self.__dict__.copy()
        state["_by_type"] = []
        return state

    def by_type(self) -> list[tuple[np.ndarray, np.ndarray, np.ndarray]]:
        """Per type: (event bins, event pieces, R rows), cached."""
        if not self._by_type:
            ev_bin = self.piece_bin[self.ev_piece]
            for i in range(self.d):
                idx = np.flatnonzero(self.ev_type == i)
                self._by_type.append(
                    (ev_bin[idx], self.ev_piece[idx], np.ascontiguousarray(self.R[idx]))
                )
        return self._by_type


def build_sample(
    windows: list[Window],
    d: int,
    betas=None,
    burn_in: float = 300.0,
    block: float = 1800.0,
    min_piece: float = 60.0,
) -> Sample:
    """Pieces = clock blocks of `block` seconds intersected with [window start + burn_in,
    window end); pieces shorter than `min_piece` are dropped (with their events)."""
    if betas is None:
        betas = 1.0 / np.asarray(TIMESCALES)
    betas = np.asarray(betas, dtype=np.float64)
    if HOUR % block != 0:
        raise ValueError("the block must divide the hour")
    K = len(betas)
    ev_type, ev_piece, R = [], [], []
    p_start, p_len, p_block, p_C, p_count, p_key = [], [], [], [], [], []
    dropped_s = 0.0
    dropped_ev = burn_ev = 0
    n_piece = 0
    for w in windows:
        times = np.asarray(w.times, dtype=np.float64)
        types = np.asarray(w.types, dtype=np.int64)
        if len(times) > 1 and np.any(np.diff(times) < 0):
            raise ValueError("window times must be sorted")
        if len(times) and (times[0] < w.start or times[-1] >= w.end):
            raise ValueError("window events must lie in [start, end)")
        if np.any((types < 0) | (types >= d)):
            raise ValueError("event type out of range")
        s0 = w.start + burn_in
        bounds = []
        if s0 < w.end:
            b0 = math.floor(s0 / block)
            b1 = math.ceil(w.end / block)
            for b in range(b0, b1):
                s, e = max(b * block, s0), min((b + 1) * block, w.end)
                if e > s:
                    bounds.append((s, e, b))
        burn_ev += int(np.sum(times < s0))
        probes = np.array([x for s, e, _ in bounds for x in (s, e)], dtype=np.float64)
        S_ev, S_pr = window_states(times, types, d, betas, probes)
        for q, (s, e, b) in enumerate(bounds):
            lo, hi = np.searchsorted(times, [s, e], side="left")
            if e - s < min_piece:
                dropped_s += e - s
                dropped_ev += int(hi - lo)
                continue
            cnt = np.bincount(types[lo:hi], minlength=d).astype(np.float64)
            C = np.repeat(cnt, K) + S_pr[2 * q] - S_pr[2 * q + 1]
            ev_type.append(types[lo:hi])
            ev_piece.append(np.full(hi - lo, n_piece, dtype=np.int64))
            R.append(S_ev[lo:hi] * np.tile(betas, d))
            p_start.append(s)
            p_len.append(e - s)
            p_block.append(b)
            p_C.append(C)
            p_count.append(cnt)
            p_key.append((math.floor(s / DAY), math.floor((s % DAY) / HOUR)))
            n_piece += 1
    keys = sorted(set(p_key))
    index = {k: i for i, k in enumerate(keys)}
    cat = lambda xs, dt, shape: (
        np.concatenate(xs).astype(dt) if xs else np.zeros(shape, dt)
    )
    return Sample(
        d=d,
        betas=betas,
        ev_type=cat(ev_type, np.int64, (0,)),
        ev_piece=cat(ev_piece, np.int64, (0,)),
        R=np.concatenate(R) if R else np.zeros((0, d * K)),
        piece_start=np.asarray(p_start, dtype=np.float64),
        piece_len=np.asarray(p_len, dtype=np.float64),
        piece_bin=np.asarray([index[k] for k in p_key], dtype=np.int64),
        piece_block=np.asarray(p_block, dtype=np.int64),
        C=np.asarray(p_C, dtype=np.float64).reshape(-1, d * K),
        piece_count=np.asarray(p_count, dtype=np.float64).reshape(-1, d),
        bin_day=np.asarray([k[0] for k in keys], dtype=np.int64),
        bin_hour=np.asarray([k[1] for k in keys], dtype=np.int64),
        dropped_seconds=dropped_s,
        dropped_events=dropped_ev,
        burn_in_events=burn_ev,
    )


# ---------------------------------------------------------------------------
# Baseline parameterisations
# ---------------------------------------------------------------------------


class Baseline:
    """Maps a parameter vector to mu (d, n_bins) and pulls a gradient back."""

    def __init__(self, sample: Sample, rung: str):
        if rung not in RUNGS:
            raise ValueError(f"unknown rung {rung}")
        self.rung = rung
        self.d = sample.d
        _, self.day = np.unique(sample.bin_day, return_inverse=True)
        _, self.hour = np.unique(sample.bin_hour, return_inverse=True)
        self.n_day = int(self.day.max()) + 1 if len(self.day) else 0
        self.n_hour = int(self.hour.max()) + 1 if len(self.hour) else 0
        self.n_bins = sample.n_bins
        if rung == "B0":
            self.size = self.d * self.n_day
        elif rung == "B1":
            self.size = self.d * (self.n_day + self.n_hour)
        else:
            self.size = self.d * self.n_bins

    def mu(self, x: np.ndarray) -> np.ndarray:
        d = self.d
        if self.rung == "B0":
            return x.reshape(d, self.n_day)[:, self.day]
        if self.rung == "B1":
            c = x[: d * self.n_day].reshape(d, self.n_day)
            s = x[d * self.n_day :].reshape(d, self.n_hour)
            return c[:, self.day] * s[:, self.hour]
        return x.reshape(d, self.n_bins)

    def pullback(self, x: np.ndarray, g_mu: np.ndarray) -> np.ndarray:
        d = self.d
        if self.rung == "B0":
            out = np.zeros((d, self.n_day))
            for i in range(d):
                out[i] = np.bincount(self.day, weights=g_mu[i], minlength=self.n_day)
            return out.ravel()
        if self.rung == "B1":
            c = x[: d * self.n_day].reshape(d, self.n_day)
            s = x[d * self.n_day :].reshape(d, self.n_hour)
            gc = np.zeros((d, self.n_day))
            gs = np.zeros((d, self.n_hour))
            for i in range(d):
                gc[i] = np.bincount(
                    self.day, weights=g_mu[i] * s[i, self.hour], minlength=self.n_day
                )
                gs[i] = np.bincount(
                    self.hour, weights=g_mu[i] * c[i, self.day], minlength=self.n_hour
                )
            return np.concatenate([gc.ravel(), gs.ravel()])
        return g_mu.ravel()

    def start(self, sample: Sample, scale: float = 0.5) -> np.ndarray:
        """Rates from counts per bin times `scale` (the rest is left to the kernel)."""
        d = self.d
        secs = np.bincount(
            sample.piece_bin, weights=sample.piece_len, minlength=self.n_bins
        )
        cnt = np.zeros((d, self.n_bins))
        for i in range(d):
            cnt[i] = np.bincount(
                sample.piece_bin,
                weights=sample.piece_count[:, i],
                minlength=self.n_bins,
            )
        if self.rung == "B2":
            rate = cnt / np.maximum(secs, 1e-9)
            return np.maximum(scale * rate, 1e-3).ravel()
        dsec = np.bincount(self.day, weights=secs, minlength=self.n_day)
        dcnt = np.stack(
            [
                np.bincount(self.day, weights=cnt[i], minlength=self.n_day)
                for i in range(d)
            ]
        )
        drate = np.maximum(scale * dcnt / np.maximum(dsec, 1e-9), 1e-3)
        if self.rung == "B0":
            return drate.ravel()
        return np.concatenate([drate.ravel(), np.ones(d * self.n_hour)])


# ---------------------------------------------------------------------------
# Likelihood and fit
# ---------------------------------------------------------------------------


def kernel_mask(d: int, K: int, model: str) -> np.ndarray:
    """Boolean (d, d*K): which kernel masses are free under a model."""
    if model == "M0":
        return np.zeros((d, d * K), dtype=bool)
    if model == "M1":
        m = np.zeros((d, d * K), dtype=bool)
        for i in range(d):
            m[i, i * K : (i + 1) * K] = True
        return m
    if model == "M2":
        return np.ones((d, d * K), dtype=bool)
    raise ValueError(f"unknown model {model}")


# Products and sums below use einsum, not the BLAS behind `@`: a multithreaded BLAS sums in an
# order that can depend on the threads available, and results must not depend on how many
# processes run the bootstrap.


def loglik_and_grad(
    sample: Sample,
    base: Baseline,
    mask: np.ndarray,
    x: np.ndarray,
    piece_w: np.ndarray | None = None,
) -> tuple[float, np.ndarray, np.ndarray]:
    """Weighted log-likelihood, its gradient in x and the per-piece log-likelihood."""
    d, K = sample.d, sample.K
    nb = base.size
    mu = base.mu(x[:nb])
    A = np.zeros((d, d * K))
    A[mask] = x[nb:]
    w = (
        np.ones(sample.n_pieces)
        if piece_w is None
        else np.ascontiguousarray(piece_w, dtype=np.float64)
    )
    per_piece = np.zeros(sample.n_pieces)
    g_mu = np.zeros_like(mu)
    g_A = np.zeros_like(A)
    for i, (ebin, epiece, Ri) in enumerate(sample.by_type()):
        if len(ebin) == 0:
            continue
        lam = mu[i, ebin] + np.einsum("nk,k->n", Ri, A[i])
        if np.any(lam <= 0):
            return -np.inf, np.zeros_like(x), per_piece
        ew = w[epiece]
        per_piece += np.bincount(epiece, weights=np.log(lam), minlength=sample.n_pieces)
        inv = ew / lam
        g_mu[i] += np.bincount(ebin, weights=inv, minlength=base.n_bins)
        g_A[i] += np.einsum("nk,n->k", Ri, inv)
    # compensator
    comp_mu = mu[:, sample.piece_bin] * sample.piece_len  # (d, P)
    comp_k = np.einsum("pk,ik->pi", sample.C, A)  # (P, d)
    per_piece -= comp_mu.sum(axis=0) + comp_k.sum(axis=1)
    wl = w * sample.piece_len
    for i in range(d):
        g_mu[i] -= np.bincount(sample.piece_bin, weights=wl, minlength=base.n_bins)
    g_A -= np.einsum("p,pk->k", w, sample.C)[None, :]
    ll = float(np.einsum("p,p->", w, per_piece))
    grad = np.concatenate([base.pullback(x[:nb], g_mu), g_A[mask]])
    return ll, grad, per_piece


@dataclass
class Fit:
    rung: str
    model: str
    x: np.ndarray
    mu: np.ndarray  # (d, n_bins)
    A: np.ndarray  # (d, d, K)
    loglik: float
    n_events: float
    n_params: int
    converged: bool
    proj_grad: float
    per_piece: np.ndarray

    @property
    def N(self) -> np.ndarray:
        return self.A.sum(axis=2)

    @property
    def rho(self) -> float:
        return branching_ratio(self.N)

    @property
    def bic(self) -> float:
        return -2.0 * self.loglik + self.n_params * math.log(self.n_events)


def branching_ratio(N: np.ndarray) -> float:
    """Spectral radius of the branching matrix."""
    return float(np.max(np.abs(np.linalg.eigvals(np.asarray(N, dtype=np.float64)))))


def fit(
    sample: Sample,
    rung: str = "B2",
    model: str = "M2",
    piece_w: np.ndarray | None = None,
    x0: np.ndarray | None = None,
    a0: float = 0.02,
    tol: float = 1e-4,
    maxiter: int = 5000,
) -> Fit:
    """Maximum likelihood by L-BFGS-B on the per-event log-likelihood."""
    d, K = sample.d, sample.K
    base = Baseline(sample, rung)
    mask = kernel_mask(d, K, model)
    nk = int(mask.sum())
    if x0 is None:
        x0 = np.concatenate([base.start(sample, 0.5 if nk else 1.0), np.full(nk, a0)])
    w = (
        np.ones(sample.n_pieces)
        if piece_w is None
        else np.ascontiguousarray(piece_w, dtype=np.float64)
    )
    n_eff = float(
        np.einsum(
            "p,p->",
            np.bincount(sample.ev_piece, minlength=sample.n_pieces).astype(np.float64),
            w,
        )
    )
    scale = 1.0 / max(n_eff, 1.0)

    def f(x):
        ll, g, _ = loglik_and_grad(sample, base, mask, x, w)
        if not np.isfinite(ll):
            return 1e30, np.zeros_like(x)
        return -ll * scale, -g * scale

    bounds = [(MU_FLOOR, None)] * base.size + [(0.0, None)] * nk
    res = minimize(
        f,
        np.asarray(x0, dtype=np.float64),
        jac=True,
        method="L-BFGS-B",
        bounds=bounds,
        options={
            "maxiter": maxiter,
            "maxfun": 4 * maxiter,
            "ftol": 1e-15,
            "gtol": tol * 1e-2,
        },
    )
    x = res.x
    ll, g, per_piece = loglik_and_grad(sample, base, mask, x, w)
    lo = np.array([b[0] for b in bounds])
    pg = -g * scale
    at_lo = x <= lo + 1e-12
    pg = np.where(at_lo, np.minimum(pg, 0.0), pg)
    proj = float(np.max(np.abs(pg))) if len(pg) else 0.0
    converged = proj < tol * (1.0 + abs(ll) * scale)
    A = np.zeros((d, d * K))
    A[mask] = x[base.size :]
    return Fit(
        rung=rung,
        model=model,
        x=x,
        mu=base.mu(x[: base.size]),
        A=A.reshape(d, d, K),
        loglik=ll,
        n_events=n_eff,
        n_params=base.size + nk,
        converged=bool(converged),
        proj_grad=proj,
        per_piece=per_piece,
    )


def loglik_given_kernel(sample: Sample, rung: str, model: str, A: np.ndarray) -> Fit:
    """Profile likelihood: the kernel masses held at A (d, d, K) and the baseline re-fitted
    (the out-of-sample evaluation on days whose baseline cannot be known in advance)."""
    d, K = sample.d, sample.K
    mask = kernel_mask(d, K, model)
    A2 = np.asarray(A).reshape(d, d * K)
    base = Baseline(sample, rung)
    fixed = A2[mask]

    def f(xb):
        x = np.concatenate([xb, fixed])
        ll, g, _ = loglik_and_grad(sample, base, mask, x)
        if not np.isfinite(ll):
            return 1e30, np.zeros_like(xb)
        return -ll / sample.n_events, -g[: base.size] / sample.n_events

    xb0 = base.start(sample, 0.5 if mask.any() else 1.0)
    res = minimize(
        f,
        xb0,
        jac=True,
        method="L-BFGS-B",
        bounds=[(MU_FLOOR, None)] * base.size,
        options={"maxiter": 5000, "maxfun": 20000, "ftol": 1e-15, "gtol": 1e-8},
    )
    x = np.concatenate([res.x, fixed])
    ll, g, per_piece = loglik_and_grad(sample, base, mask, x)
    pg = -g[: base.size] / sample.n_events
    pg = np.where(res.x <= MU_FLOOR + 1e-12, np.minimum(pg, 0.0), pg)
    proj = float(np.max(np.abs(pg))) if len(pg) else 0.0
    return Fit(
        rung=rung,
        model=model,
        x=x,
        mu=base.mu(res.x),
        A=A2.reshape(d, d, K) * mask.reshape(d, d, K),
        loglik=ll,
        n_events=float(sample.n_events),
        n_params=base.size,
        converged=bool(proj < 1e-4 * (1.0 + abs(ll) / max(sample.n_events, 1))),
        proj_grad=proj,
        per_piece=per_piece,
    )


def block_weights(sample: Sample, n: int, seed: int) -> np.ndarray:
    """(n, P) piece weights of a block bootstrap: blocks drawn with replacement, every piece
    of a drawn block counted as often as its block was drawn."""
    blocks, inv = np.unique(sample.piece_block, return_inverse=True)
    rng = np.random.default_rng(seed)
    draws = rng.integers(0, len(blocks), size=(n, len(blocks)))
    counts = np.zeros((n, len(blocks)))
    rows = np.repeat(np.arange(n), len(blocks))
    np.add.at(counts, (rows, draws.ravel()), 1.0)
    # C order: each resample's row is contiguous (a strided row is summed in another order)
    return np.ascontiguousarray(counts[:, inv])


# ---------------------------------------------------------------------------
# Time-rescaling residuals
# ---------------------------------------------------------------------------


def rescaled_residuals(
    windows: list[Window],
    sample: Sample,
    fit_: Fit,
    burn_in: float = 300.0,
) -> list[np.ndarray]:
    """Per type, the compensator increments between consecutive likelihood events of that
    type inside one window (Exp(1) under the model). The baseline is integrated hour by hour;
    a gap that touches an hour without a fitted bin is skipped."""
    d, K, betas = sample.d, sample.K, sample.betas
    A = fit_.A.reshape(d, d * K)
    keys = {
        (int(dd), int(h)): b
        for b, (dd, h) in enumerate(zip(sample.bin_day, sample.bin_hour))
    }
    out: list[list[float]] = [[] for _ in range(d)]
    for w in windows:
        times = np.asarray(w.times, dtype=np.float64)
        types = np.asarray(w.types, dtype=np.int64)
        if len(times) < 2:
            continue
        S_ev, _ = window_states(times, types, d, betas, np.zeros(0))
        onehot = np.zeros((len(times), d * K))
        for k in range(K):
            onehot[np.arange(len(times)), types * K + k] = 1.0
        S_plus = S_ev + onehot
        cum = np.cumsum(onehot, axis=0)  # events of each type up to and including each
        s0 = w.start + burn_in
        for i in range(d):
            idx = np.flatnonzero((types == i) & (times >= s0))
            if len(idx) < 2:
                continue
            a, b = idx[:-1], idx[1:]
            between = cum[b - 1] - cum[a]  # events strictly between a and b, per column
            kern = np.einsum("nk,k->n", S_plus[a] + between - S_ev[b], A[i])
            for ta, tb, kv in zip(times[a], times[b], kern):
                base = _base_integral(fit_.mu[i], keys, ta, tb)
                if base is not None:
                    out[i].append(base + kv)
    return [np.asarray(x) for x in out]


def _base_integral(mu_i: np.ndarray, keys: dict, ta: float, tb: float) -> float | None:
    total = 0.0
    t = ta
    while t < tb:
        h_end = (math.floor(t / HOUR) + 1) * HOUR
        e = min(h_end, tb)
        key = (math.floor(t / DAY), math.floor((t % DAY) / HOUR))
        b = keys.get(key)
        if b is None:
            return None
        total += mu_i[b] * (e - t)
        t = e
    return total


# ---------------------------------------------------------------------------
# Simulation
# ---------------------------------------------------------------------------


def simulate(
    mu_of_hour,
    A: np.ndarray,
    betas,
    start: float,
    end: float,
    rng: np.random.Generator,
) -> tuple[np.ndarray, np.ndarray]:
    """Ogata thinning on [start, end) with the exponential states carried recursively.

    `mu_of_hour(h)` returns the baseline vector (d,) for the absolute clock hour h
    (h = floor(t / 3600)); `A` is (d, d, K). The bound uses the largest baseline in the
    window, so hour changes are handled exactly."""
    A = np.asarray(A, dtype=np.float64)
    d, _, K = A.shape
    b = [float(x) for x in np.asarray(betas)]
    hours = range(math.floor(start / HOUR), math.ceil(end / HOUR))
    mus = {h: np.asarray(mu_of_hour(h), dtype=np.float64) for h in hours}
    mu_max = max(float(m.sum()) for m in mus.values())
    Arow = [
        [[float(A[i, j, k]) * b[k] for k in range(K)] for j in range(d)]
        for i in range(d)
    ]
    col = [[sum(Arow[i][j][k] for i in range(d)) for k in range(K)] for j in range(d)]
    st = [[0.0] * K for _ in range(d)]
    t = last = start
    out_t: list[float] = []
    out_y: list[int] = []
    while True:
        exc = sum(col[j][k] * st[j][k] for j in range(d) for k in range(K))
        lam_bar = mu_max + exc
        t += rng.exponential(1.0 / lam_bar)
        if t >= end:
            break
        dec = [math.exp(-bk * (t - last)) for bk in b]
        for j in range(d):
            sj = st[j]
            for k in range(K):
                sj[k] *= dec[k]
        last = t
        mu_t = mus[math.floor(t / HOUR)]
        lam = [
            float(mu_t[i])
            + sum(Arow[i][j][k] * st[j][k] for j in range(d) for k in range(K))
            for i in range(d)
        ]
        u = rng.uniform(0.0, lam_bar)
        acc = 0.0
        for i in range(d):
            acc += lam[i]
            if u <= acc:
                out_t.append(t)
                out_y.append(i)
                si = st[i]
                for k in range(K):
                    si[k] += 1.0
                break
    return np.asarray(out_t), np.asarray(out_y, dtype=np.int64)


def to_millisecond_events(
    times: np.ndarray,
    types: np.ndarray,
    rng: np.random.Generator,
    resolution: float = 1e-3,
) -> tuple[np.ndarray, np.ndarray]:
    """What the exchange feed would show: times floored to the millisecond, events of the
    same type in the same millisecond merged into one, then each moved by an independent
    uniform draw in [0, resolution) and re-sorted (the spreading applied to real data).
    """
    ms = np.floor(np.asarray(times) / resolution).astype(np.int64)
    types = np.asarray(types, dtype=np.int64)
    if len(ms):
        key = np.stack([ms, types])
        keep = np.ones(len(ms), dtype=bool)
        order = np.lexsort((types, ms))
        k2 = key[:, order]
        dup = np.r_[False, (k2[0, 1:] == k2[0, :-1]) & (k2[1, 1:] == k2[1, :-1])]
        keep[order[dup]] = False
        ms, types = ms[keep], types[keep]
    return spread(ms, types, rng, resolution)


def spread(
    ms: np.ndarray,
    types: np.ndarray,
    rng: np.random.Generator,
    resolution: float = 1e-3,
) -> tuple[np.ndarray, np.ndarray]:
    """Times in units of `resolution` (integers) to seconds, each moved by an independent
    uniform draw in [0, resolution), sorted."""
    t = np.asarray(ms, dtype=np.float64) * resolution + rng.uniform(
        0.0, resolution, size=len(ms)
    )
    order = np.argsort(t, kind="stable")
    return t[order], np.asarray(types, dtype=np.int64)[order]
