"""Tests of the Python interface to the Rust engine.

They need the shared library (``cargo build -p sentinel-ffi`` in engine/).
Without it they are skipped, unless SENTINEL_REQUIRE_ENGINE=1 is set (as in
CI), when a missing library fails the run.
"""

import os
import random

import numpy as np
import pytest

from sentinel_analysis import engine
from sentinel_analysis.engine import Book, EngineError, Side

if not engine.available():
    if os.environ.get("SENTINEL_REQUIRE_ENGINE") == "1":
        raise RuntimeError(
            "SENTINEL_REQUIRE_ENGINE=1 but the engine library is missing: "
            + str(engine.library_candidates())
        )
    pytest.skip("engine library not built", allow_module_level=True)


def _fingerprint(result, agents):
    s = result.summary
    by_id = result.agents.set_index("agent_id")
    return {
        "events": s["events"],
        "trades": s["trades"],
        "placed": [int(by_id.loc[a, "orders_placed"]) for a in agents],
        "cancels": [int(by_id.loc[a, "cancels"]) for a in agents],
        "mm_bid_fills": s["mm_bid_fills"],
        "mm_ask_fills": s["mm_ask_fills"],
        "mm_pnl": s["mm_pnl"],
        "mm_effective_spread": s["mm_effective_spread"],
        "mm_adverse_selection": s["mm_adverse_selection"],
        "mm_max_abs_inventory": s["mm_max_abs_inventory"],
        "mm_max_quote_distance": s["mm_max_quote_distance"],
        "final_best_bid": s["final_best_bid"],
        "final_best_ask": s["final_best_ask"],
    }


# The expected values are those pinned in engine/crates/agents/tests/golden.rs
# (agent ids: noise 1, informed 2, spoofer 3, adaptive 4, market maker 5).
def test_standard_run_matches_the_rust_golden_fingerprint():
    r = engine.run_simulation(seed=42, steps=2000, trust_modifier_strength=10.0)
    assert _fingerprint(r, [1, 2, 3, 5]) == {
        "events": 2000,
        "trades": 242,
        "placed": [186, 77, 180, 2600],
        "cancels": [104, 41, 101, 2479],
        "mm_bid_fills": 60,
        "mm_ask_fills": 59,
        "mm_pnl": -66.0,
        "mm_effective_spread": 97.5,
        "mm_adverse_selection": 164.5,
        "mm_max_abs_inventory": 6,
        "mm_max_quote_distance": 14.5,
        "final_best_bid": 99990,
        "final_best_ask": 99992,
    }


def test_adaptive_run_matches_the_rust_golden_fingerprint():
    r = engine.run_simulation(seed=42, steps=2000, preset="adaptive")
    assert _fingerprint(r, [4, 5]) == {
        "events": 2000,
        "trades": 137,
        "placed": [111, 1902],
        "cancels": [95, 1863],
        "mm_bid_fills": 27,
        "mm_ask_fills": 10,
        "mm_pnl": -169.5,
        "mm_effective_spread": 30.0,
        "mm_adverse_selection": 86.5,
        "mm_max_abs_inventory": 17,
        "mm_max_quote_distance": 12.0,
        "final_best_bid": 99988,
        "final_best_ask": 99989,
    }


def test_runs_are_deterministic_and_seed_dependent():
    a = engine.run_simulation(seed=5, steps=800)
    b = engine.run_simulation(seed=5, steps=800)
    c = engine.run_simulation(seed=6, steps=800)
    assert a.summary == b.summary
    assert np.array_equal(a.mids, b.mids) and np.array_equal(a.ofi, b.ofi)
    assert a.agents.equals(b.agents)
    assert a.summary != c.summary


def test_result_shapes_and_options():
    r = engine.run_simulation(seed=3, steps=1000, spoofer="absent")
    assert 3 not in set(r.agents["agent_id"])
    assert len(r.mids) == len(r.ofi) > 0
    assert len(r.bid_depth) == len(r.ask_depth) == 21
    # One count per two-sided sample, by spread 0 … 50 ticks.
    assert len(r.spread_counts) == 51
    assert 0 < r.spread_counts.sum() <= len(r.mids)
    assert r.cancel_lifetimes_us[1].dtype == np.uint64
    # One lifetime per cancel of the noise trader; none kept for the market maker.
    by_id = r.agents.set_index("agent_id")
    assert len(r.cancel_lifetimes_us[1]) == int(by_id.loc[1, "cancels"]) > 0
    assert len(r.cancel_lifetimes_us[5]) == 0
    # Side-samples, those with a second level, and the sum of that level's distance.
    assert len(r.gap_counts) == 3
    assert 0 < r.gap_counts[1] <= r.gap_counts[0] <= 2 * len(r.mids)
    assert r.gap_counts[2] >= r.gap_counts[1]
    cal = engine.run_simulation(seed=3, steps=1000, preset="estimated", spoofer="absent")
    assert len(cal.mids) > 0 and not np.array_equal(cal.mids, r.mids)
    two = engine.run_simulation(seed=3, steps=300, preset="adaptive_vs_mm")
    assert set(two.agents["agent_id"]) <= {0, 4, 5}
    psi0 = engine.run_simulation(seed=3, steps=1000, imbalance_weight=0.0)
    psi2 = engine.run_simulation(seed=3, steps=1000)
    assert psi0.summary != psi2.summary
    # One sign per aggressive order; never more aggressive orders than trades.
    assert set(np.unique(r.aggressor_signs)) <= {-1.0, 1.0}
    assert 0 < len(r.aggressor_signs) <= r.summary["trades"]


def test_agent_parameters():
    base = engine.run_simulation(seed=4, steps=5000, preset="estimated", spoofer="absent")
    same = engine.run_simulation(seed=4, steps=5000, preset="estimated", spoofer="absent", params={})
    assert same.summary == base.summary
    for name, value in (("touch_join", 0.5), ("mean_lifetime", 2.0), ("noise_mu", 10.0),
                        ("p_cross", 0.05), ("informed_mu", 4.0), ("sigma_sq", 20.0)):
        r = engine.run_simulation(seed=4, steps=5000, preset="estimated", spoofer="absent",
                                  params={name: value})
        assert r.summary != base.summary, name
    with pytest.raises(ValueError):
        engine.run_simulation(seed=4, steps=10, params={"gamma": 1.0})
    with pytest.raises(engine.EngineError):
        engine.run_simulation(seed=4, steps=10, params={"touch_join": 2.0})


@pytest.mark.parametrize(
    "kwargs",
    [
        {"steps": 0},
        {"preset": "nope"},
        {"spoofer": "nope"},
        {"trust_modifier_strength": float("nan")},
        {"trust_modifier_strength": -1.0},
        {"preset": "adaptive", "spoofer": "no_layering"},
        {"imbalance_weight": float("inf")},
    ],
)
def test_bad_configurations_raise(kwargs):
    args = {"seed": 1, "steps": 100, **kwargs}
    with pytest.raises((EngineError, ValueError)):
        engine.run_simulation(**args)


def test_book_hand_computed_fills():
    with Book() as b:
        assert b.add(1, 7, Side.ASK, 101, 5, timestamp=1) == []
        assert b.add(2, 8, Side.ASK, 102, 5, timestamp=2) == []
        assert b.add(3, 9, Side.ASK, 101, 5, timestamp=3) == []
        trades = b.add(4, 6, Side.BID, 102, 12, timestamp=4)
        assert [
            (t.maker_order_id, t.maker_agent_id, t.price, t.quantity) for t in trades
        ] == [
            (1, 7, 101, 5),
            (3, 9, 101, 5),
            (2, 8, 102, 2),
        ]
        assert all(t.taker_order_id == 4 and t.taker_side == Side.BID for t in trades)
        assert b.best_ask() == 102 and b.best_bid() is None
        assert b.order(2).quantity == 3 and b.order(1) is None
        assert b.depth_within(Side.ASK, 0) == 3
        assert b.depth_within(Side.ASK, 0, exclude_agent=8) == 0
        with pytest.raises(EngineError) as e:
            b.add(2, 8, Side.ASK, 105, 1)
        assert e.value.status == 12
        for bad, status in (
            ((5, 8, Side.ASK, 0, 1), 10),
            ((5, 8, Side.ASK, 1, 0), 11),
            ((5, 8, 2, 1, 1), 2),
        ):
            with pytest.raises(EngineError) as e:
                b.add(*bad)
            assert e.value.status == status
        b.cancel(2)
        with pytest.raises(EngineError) as e:
            b.cancel(2)
        assert e.value.status == 13
        assert b.levels(Side.ASK) == []
    with pytest.raises(ValueError):
        b.best_bid()


class _ReferenceBook:
    """A linear-scan price-time priority book written independently of the
    engine: each side is a list of [id, agent, price, qty, seq]."""

    MAX_QTY = 2**32 - 1

    def __init__(self):
        self.side = {Side.BID: [], Side.ASK: []}
        self.seq = 0

    def ids(self):
        return {o[0] for s in self.side.values() for o in s}

    def add(self, oid, agent, side, price, qty, ts):
        if price <= 0:
            return 10, []
        if qty == 0 or qty > self.MAX_QTY:
            return 11, []
        if oid in self.ids():
            return 12, []
        other = Side.ASK if side == Side.BID else Side.BID
        trades = []
        while qty > 0:
            book = self.side[other]
            crossing = [
                o
                for o in book
                if (o[2] <= price if side == Side.BID else o[2] >= price)
            ]
            if not crossing:
                break
            best = min(
                crossing, key=lambda o: (o[2] if side == Side.BID else -o[2], o[4])
            )
            q = min(qty, best[3])
            trades.append((best[0], oid, best[1], agent, int(side), best[2], q, ts))
            qty -= q
            best[3] -= q
            if best[3] == 0:
                book.remove(best)
        if qty > 0:
            self.seq += 1
            self.side[side].append([oid, agent, price, qty, self.seq])
        return 0, trades

    def cancel(self, oid):
        for s in self.side.values():
            for o in s:
                if o[0] == oid:
                    s.remove(o)
                    return 0
        return 13

    def levels(self, side):
        key = (
            (lambda o: (-o[2], o[4])) if side == Side.BID else (lambda o: (o[2], o[4]))
        )
        return [(o[0], o[1], o[2], o[3]) for o in sorted(self.side[side], key=key)]


def test_book_agrees_with_a_reference_on_random_sequences():
    rng = random.Random(20261207)
    ref = _ReferenceBook()
    actions = 0
    with Book() as b:
        next_id = 1
        for step in range(2000):
            r = rng.random()
            if r < 0.25 and ref.ids():
                oid = (
                    rng.choice(sorted(ref.ids()))
                    if rng.random() < 0.9
                    else next_id + 10_000
                )
                want = ref.cancel(oid)
                try:
                    b.cancel(oid)
                    got = 0
                except EngineError as e:
                    got = e.status
                assert got == want, step
            else:
                side = Side.BID if rng.random() < 0.5 else Side.ASK
                price = (
                    rng.choice([0, -1]) if rng.random() < 0.01 else rng.randint(95, 105)
                )
                qty = (
                    rng.choice([0, 2**32])
                    if rng.random() < 0.01
                    else rng.randint(1, 10)
                )
                if rng.random() < 0.02 and ref.ids():
                    oid = rng.choice(sorted(ref.ids()))
                else:
                    oid = next_id
                    next_id += 1
                agent = rng.randint(1, 4)
                want_status, want_trades = ref.add(oid, agent, side, price, qty, step)
                try:
                    got = b.add(oid, agent, side, price, qty, timestamp=step)
                    got_status = 0
                except EngineError as e:
                    got, got_status = [], e.status
                assert got_status == want_status, step
                assert [
                    (
                        t.maker_order_id,
                        t.taker_order_id,
                        t.maker_agent_id,
                        t.taker_agent_id,
                        int(t.taker_side),
                        t.price,
                        t.quantity,
                        t.timestamp,
                    )
                    for t in got
                ] == want_trades, step
            for side in (Side.BID, Side.ASK):
                levels = [
                    (o.id, o.agent_id, o.price, o.quantity) for o in b.levels(side)
                ]
                assert levels == ref.levels(side), step
            want_bid = max((o[2] for o in ref.side[Side.BID]), default=None)
            want_ask = min((o[2] for o in ref.side[Side.ASK]), default=None)
            assert (b.best_bid(), b.best_ask()) == (want_bid, want_ask), step
            actions += 1
    assert actions == 2000
