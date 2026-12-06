"""Level-2 order book reconstruction from snapshot and incremental rows.

Input rows are in receive order (`local_timestamp`). Prices are integer half-ticks
(`price * 2`), sizes integers. A row with `is_snapshot` set belongs to a snapshot block
that replaces the book; any other row sets the size of one price level (size 0 deletes
it). Rows with one `local_timestamp` form a message group; the touch is recorded and the
book is checked for a crossed state at the end of each group.

Before a mid-day snapshot replaces the book, the reconstructed book is compared with it
over the price range the snapshot covers (`SnapshotReport`). The feed carries no sequence
numbers, so gaps are detected from silence, resynchronising snapshots, regressions of the
exchange timestamp and the snapshot comparison itself.
"""

from __future__ import annotations

import heapq
from dataclasses import dataclass, field

NO_PRICE = -1
GAP_THRESHOLDS_US = (100_000, 250_000, 350_000, 500_000, 1_000_000)


@dataclass
class SnapshotReport:
    """Comparison of the reconstructed book with one snapshot block."""

    local_timestamp: int
    initial: bool
    rows: int
    silence_before_us: int
    compared_levels: int = 0
    mismatched_levels: int = 0
    best_bid_equal: bool = True
    best_ask_equal: bool = True

    @property
    def agrees(self) -> bool:
        return self.mismatched_levels == 0 and self.best_bid_equal and self.best_ask_equal


@dataclass
class Counters:
    rows: int = 0
    snapshot_rows: int = 0
    groups: int = 0
    crossed_groups: int = 0
    crossed_groups_unflagged: int = 0
    off_grid_prices: int = 0
    negative_amounts: int = 0
    deletes_of_absent_level: int = 0
    exchange_time_regressions: int = 0
    max_regression_us: int = 0
    silence_gaps: int = 0
    max_silence_us: int = 0
    resync_snapshots: int = 0
    # Receive-time gaps between consecutive message groups at lower thresholds, and how
    # many of them are followed by a snapshot block (diagnostic, see the quality report).
    gaps_by_threshold_us: dict = field(default_factory=lambda: {t: [0, 0] for t in GAP_THRESHOLDS_US})


@dataclass
class BookReconstructor:
    """Streaming reconstruction; feed rows in file order with `process`, then `finish`."""

    gap_us: int = 1_000_000
    counters: Counters = field(default_factory=Counters)
    snapshots: list[SnapshotReport] = field(default_factory=list)
    silences: list[tuple[int, int]] = field(default_factory=list)  # (local_ts after, length)
    regressions: list[int] = field(default_factory=list)  # sizes in microseconds
    # One row per message group in which the touch changed:
    # (local_ts, exchange_ts, bid_px2, bid_sz, ask_px2, ask_sz, segment); NO_PRICE and 0 if a
    # side is empty. A segment starts at each snapshot block; the first row of a segment is
    # always recorded, and its change from the previous row is a resynchronisation, not a
    # market event.
    top: list[tuple[int, int, int, int, int, int, int]] = field(default_factory=list)

    def __post_init__(self) -> None:
        self.bids: dict[int, int] = {}
        self.asks: dict[int, int] = {}
        self._bid_heap: list[int] = []  # negated prices, lazily cleaned
        self._ask_heap: list[int] = []
        self._cur_local: int | None = None
        self._prev_local: int | None = None
        self._last_delta_local: int | None = None
        self._max_ts = 0
        self._cur_ts = 0
        self._last_top: tuple[int, int, int, int] | None = None
        self._in_snap = False
        self._snap_local = 0
        self._snap_bids: dict[int, int] = {}
        self._snap_asks: dict[int, int] = {}
        self._snap_rows = 0
        self._snap_silence = 0
        self._initialised = False
        self._suspect = False  # after a silence, until the next snapshot
        self._segment = -1

    # -- public ---------------------------------------------------------------------

    def process(
        self,
        local_ts: list[int],
        ts: list[int],
        is_snapshot: list[bool],
        is_bid: list[bool],
        price2: list[int],
        amount: list[int],
    ) -> None:
        c = self.counters
        for i in range(len(local_ts)):
            loc = local_ts[i]
            snap = is_snapshot[i]
            c.rows += 1
            if self._in_snap and (not snap or loc != self._snap_local):
                self._finish_snapshot()
            if loc != self._cur_local:
                if self._cur_local is not None:
                    self._end_group()
                if self._prev_local is not None:
                    for thr, cnt in c.gaps_by_threshold_us.items():
                        if loc - self._prev_local >= thr:
                            cnt[0] += 1
                            cnt[1] += 1 if snap else 0
                if self._prev_local is not None and loc - self._prev_local >= self.gap_us:
                    gap = loc - self._prev_local
                    c.silence_gaps += 1
                    c.max_silence_us = max(c.max_silence_us, gap)
                    self.silences.append((loc, gap))
                    self._suspect = True
                self._cur_local = loc
                c.groups += 1
            if snap:
                c.snapshot_rows += 1
                self._cur_ts = ts[i]
                if not self._in_snap:
                    self._in_snap = True
                    self._snap_local = loc
                    self._snap_bids = {}
                    self._snap_asks = {}
                    self._snap_rows = 0
                    ref = self._prev_local
                    self._snap_silence = 0 if ref is None else loc - ref
                self._snap_rows += 1
                if amount[i] > 0:
                    (self._snap_bids if is_bid[i] else self._snap_asks)[price2[i]] = amount[i]
                self._prev_local = loc
                continue
            self._prev_local = loc
            self._last_delta_local = loc
            t = ts[i]
            if t < self._max_ts:
                reg = self._max_ts - t
                c.exchange_time_regressions += 1
                c.max_regression_us = max(c.max_regression_us, reg)
                self.regressions.append(reg)
            else:
                self._max_ts = t
            self._cur_ts = t
            self._apply(is_bid[i], price2[i], amount[i])

    def drain_top(self) -> list[tuple[int, int, int, int, int, int, int]]:
        rows, self.top = self.top, []
        return rows

    def finish(self) -> None:
        if self._in_snap:
            self._finish_snapshot()
        if self._cur_local is not None:
            self._end_group()
            self._cur_local = None

    def best(self) -> tuple[int, int, int, int]:
        """(bid_px2, bid_sz, ask_px2, ask_sz); NO_PRICE and 0 for an empty side."""
        bids, asks = self.bids, self.asks
        # Entries of deleted levels stay in the heaps until they reach the top; rebuild
        # when they dominate so that churn away from the touch cannot grow the heaps.
        if len(self._bid_heap) > 8 * len(bids) + 10_000:
            self._bid_heap = [-p for p in bids]
            heapq.heapify(self._bid_heap)
        if len(self._ask_heap) > 8 * len(asks) + 10_000:
            self._ask_heap = list(asks)
            heapq.heapify(self._ask_heap)
        bh, ah = self._bid_heap, self._ask_heap
        while bh and -bh[0] not in bids:
            heapq.heappop(bh)
        while ah and ah[0] not in asks:
            heapq.heappop(ah)
        bp = -bh[0] if bh else NO_PRICE
        ap = ah[0] if ah else NO_PRICE
        return (bp, bids.get(bp, 0), ap, asks.get(ap, 0))

    # -- internals ------------------------------------------------------------------

    def _apply(self, bid: bool, price2: int, amount: int) -> None:
        c = self.counters
        if amount < 0:
            c.negative_amounts += 1
            return
        book = self.bids if bid else self.asks
        if amount == 0:
            if price2 in book:
                del book[price2]
            else:
                c.deletes_of_absent_level += 1
            return
        if price2 not in book:
            heapq.heappush(self._bid_heap if bid else self._ask_heap, -price2 if bid else price2)
        book[price2] = amount

    def _end_group(self) -> None:
        top = self.best()
        if top != self._last_top:
            self._last_top = top
            self.top.append((self._cur_local, self._cur_ts, *top, self._segment))
        bp, _, ap, _ = top
        if bp != NO_PRICE and ap != NO_PRICE and bp >= ap:
            self.counters.crossed_groups += 1
            if not self._suspect:
                self.counters.crossed_groups_unflagged += 1

    def _finish_snapshot(self) -> None:
        c = self.counters
        rep = SnapshotReport(
            local_timestamp=self._snap_local,
            initial=not self._initialised,
            rows=self._snap_rows,
            silence_before_us=self._snap_silence,
        )
        if self._initialised:
            c.resync_snapshots += 1
            for snap_side, book in ((self._snap_bids, self.bids), (self._snap_asks, self.asks)):
                if not snap_side:
                    continue
                lo, hi = min(snap_side), max(snap_side)
                keys = set(snap_side)
                keys.update(p for p in book if lo <= p <= hi)
                rep.compared_levels += len(keys)
                rep.mismatched_levels += sum(
                    1 for p in keys if snap_side.get(p, 0) != book.get(p, 0)
                )
            sb = max(self._snap_bids) if self._snap_bids else NO_PRICE
            sa = min(self._snap_asks) if self._snap_asks else NO_PRICE
            bp, _, ap, _ = self.best()
            rep.best_bid_equal = bp == sb
            rep.best_ask_equal = ap == sa
        self.snapshots.append(rep)
        self.bids = self._snap_bids
        self.asks = self._snap_asks
        self._bid_heap = [-p for p in self.bids]
        self._ask_heap = list(self.asks)
        heapq.heapify(self._bid_heap)
        heapq.heapify(self._ask_heap)
        self._snap_bids = {}
        self._snap_asks = {}
        self._in_snap = False
        self._initialised = True
        self._suspect = False
        self._segment += 1
        self._last_top = None  # the first group of a segment is always recorded
