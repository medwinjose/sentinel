"""Tests of the FI-2010 sequence network: windows, the convolution, and that
a run stopped after a checkpoint resumes to exactly the same result.

They need the optional extra ``deep`` (PyTorch) and run on the CPU. Without
PyTorch they are skipped, unless SENTINEL_REQUIRE_TORCH=1 is set, when a
missing library fails the run.
"""

import importlib.util
import json
import os

import numpy as np
import pytest

if importlib.util.find_spec("torch") is None:
    if os.environ.get("SENTINEL_REQUIRE_TORCH") == "1":
        raise RuntimeError("SENTINEL_REQUIRE_TORCH=1 but PyTorch is not installed")
    pytest.skip("PyTorch not installed", allow_module_level=True)

import torch  # noqa: E402
from test_fi2010 import _blocks, _write  # noqa: E402

from sentinel_analysis.empirical import fi2010 as fi  # noqa: E402
from sentinel_analysis.empirical import fi2010_deep as d  # noqa: E402

d.deterministic()


def test_block_starts():
    b = np.array([3, 3, 3, 7, 7, 1, 1, 1, 1])
    assert d.block_starts(b).tolist() == [0, 0, 0, 3, 3, 5, 5, 5, 5]
    with pytest.raises(ValueError):
        d.block_starts(np.array([1, 1, 2, 1]))


def test_windows_stay_in_their_block():
    X = torch.arange(10, dtype=torch.float32)[:, None].repeat(1, 2)
    starts = torch.tensor(d.block_starts(np.array([0] * 4 + [1] * 6)))
    w = d.windows(X, starts, torch.tensor([0, 2, 4, 9]), window=3)
    assert w[:, :, 0].tolist() == [[0, 0, 0], [0, 1, 2], [4, 4, 4], [7, 8, 9]]


def test_convolution_is_conv1d():
    torch.manual_seed(0)
    conv = torch.nn.Conv1d(6, 4, 3)
    mine = d.Conv(6, 4, 3)
    with torch.no_grad():
        mine.lin.weight.copy_(conv.weight.reshape(4, -1))
        mine.lin.bias.copy_(conv.bias)
    x = torch.randn(5, 12, 6)
    a = conv(x.transpose(1, 2)).transpose(1, 2)
    assert torch.allclose(mine(x), a, atol=1e-5)
    assert mine.lin.weight.shape == (4, 18)


def test_chosen_epochs_is_the_first_lowest():
    h = [{"validation_loss": v} for v in (0.9, 0.7, 0.8, 0.7)]
    assert d.chosen_epochs(h) == 2


def _small(seed=0, n=300):
    g = np.random.default_rng(seed)
    X = torch.tensor(g.normal(size=(n, 8)), dtype=torch.float32)
    y = torch.tensor((X[:, 0] > 0).numpy().astype(np.int64) + (X[:, 1] > 1).numpy())
    starts = torch.tensor(d.block_starts(np.repeat([0, 1, 2], n // 3)))
    return X, y, starts


def test_stopped_training_resumes_to_the_same_weights(tmp_path):
    X, y, starts = _small()
    fit, val = torch.arange(240), torch.arange(240, 300)
    kw = dict(window=8, batch=16)
    m1, h1 = d.train(X, y, starts, fit, 4, tmp_path / "a.pt", val, **kw)
    _, part = d.train(X, y, starts, fit, 4, tmp_path / "b.pt", val, stop_after=2, **kw)
    assert len(part) == 2
    saved = torch.load(tmp_path / "b.pt", weights_only=False)
    assert saved["epoch"] == 2 and len(saved["history"]) == 2
    m2, h2 = d.train(X, y, starts, fit, 4, tmp_path / "b.pt", val, **kw)
    assert h1 == h2
    for p, q in zip(m1.state_dict().values(), m2.state_dict().values()):
        assert torch.equal(p, q)
    # the order of training differs between epochs
    assert not torch.equal(d._epoch_order(240, 74, 1), d._epoch_order(240, 74, 2))


@pytest.fixture(scope="module")
def signal_files(tmp_path_factory):
    tmp = tmp_path_factory.mktemp("fi2010_deep_signal")
    # constant rows outside the prices and the signal (z-scoring would scale
    # any noise there back to unit variance, and 350 samples are memorised)
    _write(tmp, _blocks(np.random.default_rng(9), signal_k=5, size=(60, 80), noise=0.0))
    fi.save_layout(fi.layout(tmp, fit_columns=20), tmp / "layout.npz")
    return tmp


def test_job_learns_its_horizon_and_resumes_identically(signal_files, tmp_path, monkeypatch):
    monkeypatch.setattr(d, "BATCH", 16)
    monkeypatch.setattr(d, "WINDOW", 8)
    tmp = signal_files
    a, b = tmp_path / "a", tmp_path / "b"
    E = 12
    assert d.run_job(tmp, tmp / "layout.npz", a, 2, 5, "cpu", max_epochs=E)
    ra = json.loads((a / d.job_name(2, 5)).read_text())
    assert ra["test"]["f1"] > 0.9
    assert ra["chosen_epochs"] > 3  # so the refit below can be stopped too
    # stopped in the selection phase, then in the refit phase, then finished
    assert d.run_job(tmp, tmp / "layout.npz", b, 2, 5, "cpu", stop_after=2, max_epochs=E) is None
    assert d.run_job(tmp, tmp / "layout.npz", b, 2, 5, "cpu", stop_after=E + 3, max_epochs=E) is None
    assert d.run_job(tmp, tmp / "layout.npz", b, 2, 5, "cpu", max_epochs=E)
    rb = json.loads((b / d.job_name(2, 5)).read_text())
    for key in ("selection_history", "refit_history", "test_prediction_sha256", "confusion"):
        assert ra[key] == rb[key], key
    assert len(rb["selection_history"]) == E
    assert len(rb["refit_history"]) == rb["chosen_epochs"]
    assert rb["refit_samples"] == rb["fit_samples"] + rb["validation_samples"]
