"""Independent check of the snapshot comparison for one L2 file.

Shares no code with `book.py`: the book at each mid-day snapshot is rebuilt with a pandas
group-by (last size per side and price since the previous snapshot block, on top of that
block) and compared with the snapshot over the price range it covers. The mismatch counts
must equal the ones in the pipeline's quality report.

    python -m sentinel_analysis.data.crosscheck data/raw/tardis/deribit/<L2 file>
"""

from __future__ import annotations

import sys
from pathlib import Path

import numpy as np
import pandas as pd


def snapshot_mismatches(path: Path) -> list[dict]:
    df = pd.read_csv(path, usecols=["local_timestamp", "is_snapshot", "side", "price", "amount"])
    snap = df["is_snapshot"].to_numpy()
    loc = df["local_timestamp"].to_numpy()
    # Block starts: first snapshot row after a non-snapshot row, or a new snapshot timestamp.
    prev_snap = np.concatenate([[False], snap[:-1]])
    prev_loc = np.concatenate([[-1], loc[:-1]])
    starts = np.flatnonzero(snap & (~prev_snap | (loc != prev_loc)))
    out = []
    for k in range(1, len(starts)):
        # Block k-1: from its start to the first non-snapshot row after it (or block k).
        a, b = starts[k - 1], starts[k]
        seg = df.iloc[a:b]
        base = seg[seg["is_snapshot"]]
        deltas = seg[~seg["is_snapshot"]]
        end = b
        while end < len(df) and snap[end] and loc[end] == loc[b]:
            end += 1
        new = df.iloc[b:end]
        state = pd.concat([base, deltas])
        state = state.groupby(["side", "price"], sort=False)["amount"].last().reset_index()
        state = state[state["amount"] > 0]
        mismatched = compared = 0
        for side in ("bid", "ask"):
            s = new[new["side"] == side].set_index("price")["amount"]
            s = s[s > 0]
            r = state[state["side"] == side].set_index("price")["amount"]
            if s.empty:
                continue
            r = r[(r.index >= s.index.min()) & (r.index <= s.index.max())]
            keys = s.index.union(r.index)
            diff = s.reindex(keys, fill_value=0) != r.reindex(keys, fill_value=0)
            compared += len(keys)
            mismatched += int(diff.sum())
        out.append(
            {
                "local_timestamp": int(loc[b]),
                "compared_levels": compared,
                "mismatched_levels": mismatched,
            }
        )
    return out


if __name__ == "__main__":
    for row in snapshot_mismatches(Path(sys.argv[1])):
        print(row)
