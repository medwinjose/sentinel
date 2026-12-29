"""Python access to the Rust order book and simulation runner.

The engine is a shared library built from ``engine/crates/ffi`` (crate
``sentinel-ffi``); this module loads it with :mod:`ctypes`, so it needs no
compiled Python extension and no extra dependency. Build it first::

    cd engine && cargo build --release -p sentinel-ffi

The library is looked up in this order: the ``SENTINEL_ENGINE_LIB``
environment variable (a path to the file), then ``engine/target/release``
and ``engine/target/debug`` of the repository this package sits in.

Every call forwards to the Rust code, so a seeded run here equals the same
run of ``sentinel-sim``.
"""

from __future__ import annotations

import ctypes
import enum
import os
import sys
from dataclasses import dataclass, field
from pathlib import Path

import numpy as np
import pandas as pd

ABI_VERSION = 3

_STATUS = {
    0: "ok",
    1: "null pointer",
    2: "invalid argument",
    3: "side of the book is empty",
    10: "order price must be strictly positive",
    11: "order quantity must be between 1 and 2^32 - 1",
    12: "order id already exists in the book",
    13: "order id not found in the book",
    99: "panic inside the engine",
}
_OK, _EMPTY, _NOT_FOUND = 0, 3, 13

PRESETS = {"standard": 0, "adaptive": 1, "adaptive_vs_mm": 2, "estimated": 3, "following": 4}
SPOOFER_MODES = {"preset": 0, "absent": 1, "no_layering": 2}
_SERIES = {
    "mids": 0,
    "ofi": 1,
    "bid_depth": 2,
    "ask_depth": 3,
    "spread_counts": 4,
    "gap_counts": 5,
    "aggressor_signs": 6,
}
# Agent parameters a run can replace (`SnAgentParams`): name -> bit of `set`.
AGENT_PARAMETERS = {
    "touch_join": 1,
    "mean_lifetime": 2,
    "noise_mu": 4,
    "p_cross": 8,
    "informed_mu": 16,
    "sigma_sq": 32,
    "follow_rate": 64,
    "follow_fraction": 128,
    "placement_exponent": 256,
    "crossing_run_exponent": 512,
}


class Side(enum.IntEnum):
    BID = 0
    ASK = 1


class EngineUnavailable(RuntimeError):
    """The shared library was not found or does not match this module."""


class EngineError(RuntimeError):
    """A call returned a non-zero status."""

    def __init__(self, status: int):
        self.status = status
        super().__init__(f"engine status {status}: {_STATUS.get(status, 'unknown')}")


class _COrder(ctypes.Structure):
    _fields_ = [
        ("id", ctypes.c_uint64),
        ("agent_id", ctypes.c_uint32),
        ("side", ctypes.c_uint8),
        ("price", ctypes.c_int64),
        ("quantity", ctypes.c_uint64),
        ("timestamp", ctypes.c_uint64),
    ]


class _CTrade(ctypes.Structure):
    _fields_ = [
        ("maker_order_id", ctypes.c_uint64),
        ("taker_order_id", ctypes.c_uint64),
        ("maker_agent_id", ctypes.c_uint32),
        ("taker_agent_id", ctypes.c_uint32),
        ("taker_side", ctypes.c_uint8),
        ("price", ctypes.c_int64),
        ("quantity", ctypes.c_uint64),
        ("timestamp", ctypes.c_uint64),
    ]


class _CAgentParams(ctypes.Structure):
    _fields_ = [("set", ctypes.c_uint32)] + [(k, ctypes.c_double) for k in AGENT_PARAMETERS]


class _CSimConfig(ctypes.Structure):
    _fields_ = [
        ("preset", ctypes.c_uint32),
        ("seed", ctypes.c_uint64),
        ("steps", ctypes.c_uint64),
        ("trust_modifier_strength", ctypes.c_double),
        ("spoofer_mode", ctypes.c_uint32),
        ("override_imbalance_weight", ctypes.c_uint8),
        ("imbalance_weight", ctypes.c_double),
    ]


_SUMMARY_FIELDS = [
    ("events", ctypes.c_uint64),
    ("trades", ctypes.c_uint64),
    ("final_mid", ctypes.c_double),
    ("has_final_best_bid", ctypes.c_uint8),
    ("final_best_bid", ctypes.c_int64),
    ("has_final_best_ask", ctypes.c_uint8),
    ("final_best_ask", ctypes.c_int64),
    ("mean_abs_gap", ctypes.c_double),
    ("mid_variance_per_second", ctypes.c_double),
    ("final_value", ctypes.c_int64),
    ("has_mm", ctypes.c_uint8),
    ("mm_pnl", ctypes.c_double),
    ("mm_inventory", ctypes.c_int64),
    ("mm_bid_fills", ctypes.c_uint64),
    ("mm_ask_fills", ctypes.c_uint64),
    ("mm_maker_fills", ctypes.c_uint64),
    ("mm_taker_fills", ctypes.c_uint64),
    ("mm_quotes_placed", ctypes.c_uint64),
    ("mm_fills", ctypes.c_uint64),
    ("mm_matured_fills", ctypes.c_uint64),
    ("mm_effective_spread", ctypes.c_double),
    ("mm_realised_spread", ctypes.c_double),
    ("mm_adverse_selection", ctypes.c_double),
    ("mm_inventory_revaluation", ctypes.c_double),
    ("mm_inventory_mean", ctypes.c_double),
    ("mm_inventory_variance", ctypes.c_double),
    ("mm_max_abs_inventory", ctypes.c_uint64),
    ("mm_max_quote_distance", ctypes.c_double),
    ("mm_mean_effective_gamma", ctypes.c_double),
]


class _CSimSummary(ctypes.Structure):
    _fields_ = _SUMMARY_FIELDS


_AGENT_FIELDS = [
    ("agent_id", ctypes.c_uint32),
    ("events", ctypes.c_uint64),
    ("orders_placed", ctypes.c_uint64),
    ("orders_rejected", ctypes.c_uint64),
    ("cancels", ctypes.c_uint64),
    ("cancels_not_found", ctypes.c_uint64),
    ("maker_fills", ctypes.c_uint64),
    ("taker_fills", ctypes.c_uint64),
    ("filled_quantity", ctypes.c_uint64),
    ("has_trust", ctypes.c_uint8),
    ("trust", ctypes.c_double),
    ("has_markout", ctypes.c_uint8),
    ("markout_fills", ctypes.c_uint64),
    ("effective_spread", ctypes.c_double),
    ("realised_spread", ctypes.c_double),
    ("adverse_selection", ctypes.c_double),
]


class _CAgentStats(ctypes.Structure):
    _fields_ = _AGENT_FIELDS


_P = ctypes.POINTER
_size = ctypes.c_size_t


def _library_name() -> str:
    if sys.platform == "win32":
        return "sentinel_ffi.dll"
    if sys.platform == "darwin":
        return "libsentinel_ffi.dylib"
    return "libsentinel_ffi.so"


def library_candidates() -> list[Path]:
    """Paths searched for the shared library, in order."""
    env = os.environ.get("SENTINEL_ENGINE_LIB")
    if env:
        return [Path(env)]
    target = Path(__file__).resolve().parents[2] / "engine" / "target"
    return [target / profile / _library_name() for profile in ("release", "debug")]


_lib: ctypes.CDLL | None = None


def _declare(lib: ctypes.CDLL) -> None:
    c = ctypes
    sigs = {
        "sn_abi_version": ([], c.c_uint32),
        "sn_book_new": ([], c.c_void_p),
        "sn_book_free": ([c.c_void_p], None),
        "sn_book_add": ([c.c_void_p, _P(_COrder), _P(_size)], c.c_int32),
        "sn_book_trades": ([c.c_void_p, _P(_CTrade), _size, _P(_size)], c.c_int32),
        "sn_book_cancel": ([c.c_void_p, c.c_uint64], c.c_int32),
        "sn_book_best": ([c.c_void_p, c.c_uint8, _P(c.c_int64)], c.c_int32),
        "sn_book_depth_within": (
            [c.c_void_p, c.c_uint8, c.c_int64, c.c_int64, _P(c.c_uint64)],
            c.c_int32,
        ),
        "sn_book_order": ([c.c_void_p, c.c_uint64, _P(_COrder)], c.c_int32),
        "sn_book_levels": (
            [c.c_void_p, c.c_uint8, _P(_COrder), _size, _P(_size)],
            c.c_int32,
        ),
        "sn_sim_run": ([_P(_CSimConfig), _P(c.c_void_p)], c.c_int32),
        "sn_sim_run_with": ([_P(_CSimConfig), _P(_CAgentParams), _P(c.c_void_p)], c.c_int32),
        "sn_sim_free": ([c.c_void_p], None),
        "sn_sim_summary": ([c.c_void_p, _P(_CSimSummary)], c.c_int32),
        "sn_sim_agents": ([c.c_void_p, _P(_CAgentStats), _size, _P(_size)], c.c_int32),
        "sn_sim_series": (
            [c.c_void_p, c.c_uint32, _P(c.c_double), _size, _P(_size)],
            c.c_int32,
        ),
        "sn_sim_cancel_lifetimes": (
            [c.c_void_p, c.c_uint32, _P(c.c_uint64), _size, _P(_size)],
            c.c_int32,
        ),
    }
    for name, (args, res) in sigs.items():
        fn = getattr(lib, name)
        fn.argtypes = args
        fn.restype = res


def load_library() -> ctypes.CDLL:
    """Loads the shared library once, checking its interface version."""
    global _lib
    if _lib is not None:
        return _lib
    tried = library_candidates()
    for path in tried:
        if path.is_file():
            lib = ctypes.CDLL(str(path))
            _declare(lib)
            version = lib.sn_abi_version()
            if version != ABI_VERSION:
                raise EngineUnavailable(
                    f"{path} has interface version {version}, this module needs {ABI_VERSION}"
                )
            _lib = lib
            return lib
    raise EngineUnavailable(
        "SENTINEL engine library not found; build it with "
        "`cargo build --release -p sentinel-ffi` in engine/ or set "
        "SENTINEL_ENGINE_LIB. Looked in: " + ", ".join(str(p) for p in tried)
    )


def available() -> bool:
    """True when the shared library can be loaded."""
    try:
        load_library()
    except EngineUnavailable:
        return False
    return True


def _check(status: int) -> None:
    if status != _OK:
        raise EngineError(status)


def _copy(fn, handle, ctype, *args):
    """Calls a two-step copy function: size first, then the copy."""
    total = _size(0)
    _check(fn(handle, *args, None, 0, ctypes.byref(total)))
    buf = (ctype * total.value)()
    if total.value:
        _check(fn(handle, *args, buf, total.value, ctypes.byref(total)))
    return buf


@dataclass(frozen=True)
class Order:
    id: int
    agent_id: int
    side: Side
    price: int
    quantity: int
    timestamp: int


@dataclass(frozen=True)
class Trade:
    maker_order_id: int
    taker_order_id: int
    maker_agent_id: int
    taker_agent_id: int
    taker_side: Side
    price: int
    quantity: int
    timestamp: int


def _order(o: _COrder) -> Order:
    return Order(o.id, o.agent_id, Side(o.side), o.price, o.quantity, o.timestamp)


class Book:
    """A price-time priority limit order book (the Rust `OrderBook`)."""

    def __init__(self) -> None:
        self._lib = load_library()
        self._h = self._lib.sn_book_new()
        if not self._h:
            raise EngineError(99)

    def close(self) -> None:
        if self._h:
            self._lib.sn_book_free(self._h)
            self._h = None

    def __enter__(self):
        return self

    def __exit__(self, *exc) -> None:
        self.close()

    def __del__(self) -> None:
        self.close()

    def _handle(self):
        if not self._h:
            raise ValueError("book is closed")
        return self._h

    def add(
        self,
        id: int,
        agent_id: int,
        side: Side | int,
        price: int,
        quantity: int,
        timestamp: int = 0,
    ) -> list[Trade]:
        """Adds a limit order; returns the trades it caused, in order."""
        h = self._handle()
        n = _size(0)
        o = _COrder(id, agent_id, int(side), price, quantity, timestamp)
        _check(self._lib.sn_book_add(h, ctypes.byref(o), ctypes.byref(n)))
        buf = _copy(self._lib.sn_book_trades, h, _CTrade)
        return [
            Trade(
                t.maker_order_id,
                t.taker_order_id,
                t.maker_agent_id,
                t.taker_agent_id,
                Side(t.taker_side),
                t.price,
                t.quantity,
                t.timestamp,
            )
            for t in buf
        ]

    def cancel(self, order_id: int) -> None:
        _check(self._lib.sn_book_cancel(self._handle(), order_id))

    def _best(self, side: Side) -> int | None:
        p = ctypes.c_int64(0)
        status = self._lib.sn_book_best(self._handle(), int(side), ctypes.byref(p))
        if status == _EMPTY:
            return None
        _check(status)
        return p.value

    def best_bid(self) -> int | None:
        return self._best(Side.BID)

    def best_ask(self) -> int | None:
        return self._best(Side.ASK)

    def depth_within(
        self, side: Side | int, ticks: int, exclude_agent: int | None = None
    ) -> int:
        """Quantity within `ticks` of the side's best price, optionally
        without one agent's orders."""
        q = ctypes.c_uint64(0)
        ex = -1 if exclude_agent is None else exclude_agent
        _check(
            self._lib.sn_book_depth_within(
                self._handle(), int(side), ticks, ex, ctypes.byref(q)
            )
        )
        return q.value

    def order(self, order_id: int) -> Order | None:
        o = _COrder()
        status = self._lib.sn_book_order(self._handle(), order_id, ctypes.byref(o))
        if status == _NOT_FOUND:
            return None
        _check(status)
        return _order(o)

    def levels(self, side: Side | int) -> list[Order]:
        """Resting orders of a side, best price first, each level in time
        priority."""
        buf = _copy(self._lib.sn_book_levels, self._handle(), _COrder, int(side))
        return [_order(o) for o in buf]


@dataclass
class SimulationResult:
    """The results of one run. Money in ticks × lots, inventory in lots,
    time in seconds (as in the Rust `SimResult`)."""

    summary: dict
    agents: pd.DataFrame
    mids: np.ndarray
    ofi: np.ndarray
    bid_depth: np.ndarray
    ask_depth: np.ndarray
    spread_counts: np.ndarray  # two-sided samples by spread, 0 … 50 ticks (last: ≥ 50)
    gap_counts: np.ndarray  # side-samples, those with a second level, sum of its distance
    aggressor_signs: np.ndarray  # +1 / -1 per aggressive order, in event order
    cancel_lifetimes_us: dict[int, np.ndarray] = field(default_factory=dict)


def run_simulation(
    seed: int,
    steps: int,
    preset: str = "standard",
    trust_modifier_strength: float = 0.0,
    spoofer: str = "preset",
    imbalance_weight: float | None = None,
    params: dict[str, float] | None = None,
) -> SimulationResult:
    """Runs `sim::run` on a preset configuration.

    preset: "standard", "adaptive", "adaptive_vs_mm", "estimated" or
    "following" (the Rust `SimConfig` constructors). spoofer: "preset", "absent" or "no_layering".
    imbalance_weight: replaces the market maker's ψ when given.
    params: agent parameters that replace the preset's, keys from
    ``AGENT_PARAMETERS`` (σ² goes to the fundamental and the market maker).
    """
    lib = load_library()
    if preset not in PRESETS:
        raise ValueError(f"preset must be one of {sorted(PRESETS)}")
    if spoofer not in SPOOFER_MODES:
        raise ValueError(f"spoofer must be one of {sorted(SPOOFER_MODES)}")
    cfg = _CSimConfig(
        PRESETS[preset],
        seed,
        steps,
        trust_modifier_strength,
        SPOOFER_MODES[spoofer],
        0 if imbalance_weight is None else 1,
        0.0 if imbalance_weight is None else imbalance_weight,
    )
    p = _CAgentParams()
    for name, value in (params or {}).items():
        if name not in AGENT_PARAMETERS:
            raise ValueError(f"unknown agent parameter {name!r}")
        p.set |= AGENT_PARAMETERS[name]
        setattr(p, name, float(value))
    h = ctypes.c_void_p()
    _check(lib.sn_sim_run_with(ctypes.byref(cfg), ctypes.byref(p), ctypes.byref(h)))
    try:
        s = _CSimSummary()
        _check(lib.sn_sim_summary(h, ctypes.byref(s)))
        summary = {name: getattr(s, name) for name, _ in _SUMMARY_FIELDS}
        for flag, key in (
            ("has_final_best_bid", "final_best_bid"),
            ("has_final_best_ask", "final_best_ask"),
        ):
            if not summary.pop(flag):
                summary[key] = None
        if not summary.pop("has_mm"):
            summary = {k: v for k, v in summary.items() if not k.startswith("mm_")}
        rows = []
        for a in _copy(lib.sn_sim_agents, h, _CAgentStats):
            row = {name: getattr(a, name) for name, _ in _AGENT_FIELDS}
            if not row.pop("has_trust"):
                row["trust"] = None
            if not row.pop("has_markout"):
                for k in (
                    "markout_fills",
                    "effective_spread",
                    "realised_spread",
                    "adverse_selection",
                ):
                    row[k] = None
            rows.append(row)
        agents = pd.DataFrame(rows)
        series = {
            name: np.frombuffer(
                _copy(lib.sn_sim_series, h, ctypes.c_double, code), dtype=np.float64
            ).copy()
            for name, code in _SERIES.items()
        }
        lifetimes = (
            {
                int(aid): np.frombuffer(
                    _copy(lib.sn_sim_cancel_lifetimes, h, ctypes.c_uint64, int(aid)),
                    dtype=np.uint64,
                ).copy()
                for aid in agents["agent_id"]
            }
            if len(agents)
            else {}
        )
    finally:
        lib.sn_sim_free(h)
    return SimulationResult(summary, agents, cancel_lifetimes_us=lifetimes, **series)
