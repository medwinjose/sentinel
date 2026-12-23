"""Unit tests for sentinel_analysis.data modules."""

import json

import pytest

from sentinel_analysis.data import fetch_binance_l2
from sentinel_analysis.data.fetch_binance_l2 import fetch_l2_data, generate_mock_l2_data
from sentinel_analysis.data.manifest import DataManifest
from sentinel_analysis.data.preprocess import preprocess_l2_data


def test_mock_l2_data_generation():
    depth, trades = generate_mock_l2_data("BTCUSDT")
    assert "bids" in depth
    assert "asks" in depth
    assert len(depth["bids"]) == 10
    assert len(depth["asks"]) == 10
    assert len(trades) == 10


def test_fetch_stores_what_the_exchange_answers(tmp_path, monkeypatch):
    depth, trades = generate_mock_l2_data("ETHUSDT")
    asked = []

    class Answer:
        def __init__(self, body):
            self.body = body

        def raise_for_status(self):
            pass

        def json(self):
            return self.body

    def get(url, params, timeout):
        asked.append((url, params, timeout))
        return Answer(depth if url.endswith("/depth") else trades)

    monkeypatch.setattr(fetch_binance_l2.requests, "get", get)
    depth_file, trades_file, _, _ = fetch_l2_data("ETHUSDT", raw_dir=tmp_path, dry_run=True)

    assert json.loads(depth_file.read_text(encoding="utf-8")) == depth
    assert json.loads(trades_file.read_text(encoding="utf-8")) == trades
    assert depth_file.name.endswith("_dryrun_depth.json")
    assert trades_file.name.endswith("_dryrun_trades.json")
    base = "https://api.binance.com/api/v3"
    params = {"symbol": "ETHUSDT", "limit": 10}
    assert asked == [(f"{base}/depth", params, 10), (f"{base}/trades", params, 10)]


def test_a_dry_run_without_a_network_uses_synthetic_data(tmp_path, monkeypatch):
    def get(*_args, **_kwargs):
        raise fetch_binance_l2.requests.ConnectionError("no network")

    monkeypatch.setattr(fetch_binance_l2.requests, "get", get)
    depth_file, trades_file, _, _ = fetch_l2_data("BTCUSDT", raw_dir=tmp_path, dry_run=True)

    assert len(json.loads(depth_file.read_text(encoding="utf-8"))["bids"]) == 10
    assert len(json.loads(trades_file.read_text(encoding="utf-8"))) == 10
    with pytest.raises(fetch_binance_l2.requests.ConnectionError):
        fetch_l2_data("BTCUSDT", raw_dir=tmp_path, dry_run=False)


def test_preprocess_l2_data(tmp_path):
    depth_data, trades_data = generate_mock_l2_data("BTCUSDT")
    df, parquet_path, manifest_path = preprocess_l2_data(
        depth_data=depth_data,
        trades_data=trades_data,
        symbol="BTCUSDT",
        processed_dir=tmp_path,
        dry_run=True,
        seed=42,
    )

    assert parquet_path.exists()
    assert manifest_path.exists()
    assert manifest_path.name == parquet_path.stem + ".manifest.json"

    # Schema verification
    expected_cols = {"timestamp", "price", "size", "side", "event_type"}
    assert set(df.columns) == expected_cols

    # Types verification
    assert df["timestamp"].dtype == "float64"
    assert df["price"].dtype == "float64"
    assert df["size"].dtype == "float64"

    # Order verification (monotonically non-decreasing timestamp)
    assert df["timestamp"].is_monotonic_increasing

    # Manifest verification
    manifest = DataManifest.load(manifest_path)
    assert manifest.pair == "BTCUSDT"
    assert manifest.dry_run is True
    assert manifest.seed == 42
    assert manifest.row_counts["processed_events"] == len(df)


def test_each_dataset_keeps_its_own_manifest(tmp_path):
    """Two datasets preprocessed into one directory each keep a manifest naming
    their own file and raw sources (one shared manifest used to be overwritten)."""
    depth, trades = generate_mock_l2_data("BTCUSDT")
    raw_depth = tmp_path / "depth.json"
    raw_trades = tmp_path / "trades.json"
    raw_depth.write_text(json.dumps(depth), encoding="utf-8")
    raw_trades.write_text(json.dumps(trades), encoding="utf-8")
    out = tmp_path / "processed"
    _, p1, m1 = preprocess_l2_data(depth, trades, processed_dir=out, version="v1",
                                   raw_files=[raw_depth, raw_trades])
    _, p2, m2 = preprocess_l2_data(depth, trades[:5], processed_dir=out, version="v2")
    assert m1 != m2
    first, second = DataManifest.load(m1), DataManifest.load(m2)
    assert first.processed_filename == p1.name
    assert second.processed_filename == p2.name
    assert first.row_counts["raw_trades"] == 10
    assert second.row_counts["raw_trades"] == 5
    assert set(first.raw_files) == {"depth.json", "trades.json"}
    assert all(len(h) == 64 for h in first.raw_files.values())
    assert second.raw_files == {}


def test_aggregate_trades_are_attributed_to_their_endpoint(tmp_path):
    depth, _ = generate_mock_l2_data("BTCUSDT")
    agg = [{"a": i, "p": "100.0", "q": "1.0", "f": i, "l": i, "T": 1_000 + i, "m": False}
           for i in range(5)]
    _, _, manifest_path = preprocess_l2_data(depth, agg, processed_dir=tmp_path)
    manifest = DataManifest.load(manifest_path)
    assert manifest.source_endpoints["trades"].endswith("/api/v3/aggTrades")
