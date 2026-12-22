"""FI-2010 benchmark: a convolutional and recurrent network on the last 100
events, trained on the GPU, with a checkpoint after every epoch.

The input of a sample is its own 144 features and those of the 99 samples
before it in the same (stock, day) block; the first samples of a block repeat
the block's first sample as history. Two 1-D convolutions (32 channels,
kernel 4, ReLU) feed an LSTM of 64 units and a linear layer to the three
classes; cross-entropy, Adam (learning rate 10⁻³), batches of 256, seed 74.
The number of epochs (at most 20) is chosen by the validation loss of the
same split as the other models; the network is then trained again on the
whole training file for that many epochs and scored once on the test day.

Training is deterministic: each epoch's order comes from a generator seeded
by the seed and the epoch, deterministic algorithms are required, and a run
stopped after any checkpoint resumes to the same weights.

Needs the optional extra `deep` (PyTorch).

    python -m sentinel_analysis.empirical.fi2010_deep run \
        --npy data/processed/fi2010/npy --layout data/processed/fi2010/layout.npz \
        --work data/processed/fi2010/deep
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import time
from pathlib import Path

os.environ.setdefault("CUBLAS_WORKSPACE_CONFIG", ":4096:8")

import numpy as np  # noqa: E402
import torch  # noqa: E402
from torch import nn  # noqa: E402

from .fi2010 import FEATURES, FOLDS, HORIZONS, _round, labels, load, load_layout  # noqa: E402
from .fi2010_benchmark import confusion, scores, validation_split  # noqa: E402

SEED = 74
WINDOW = 100
CHANNELS = 32
KERNEL = 4
HIDDEN = 64
LEARNING_RATE = 1e-3
BATCH = 256
MAX_EPOCHS = 20
EVAL_BATCH = 2_048


def deterministic() -> None:
    torch.use_deterministic_algorithms(True)
    torch.backends.cudnn.deterministic = True
    torch.backends.cudnn.benchmark = False


class Conv(nn.Module):
    """A 1-D convolution over time (no padding, stride 1) written as a linear
    map of `kernel` consecutive steps: the same arithmetic as nn.Conv1d, with
    the same default initialisation (fan-in = channels × kernel). cuDNN's
    deterministic convolution algorithms took 50 times longer on this GPU."""

    def __init__(self, channels_in: int, channels_out: int, kernel: int):
        super().__init__()
        self.kernel = kernel
        self.lin = nn.Linear(channels_in * kernel, channels_out)

    def forward(self, x: torch.Tensor) -> torch.Tensor:  # batch × time × channels
        u = x.unfold(1, self.kernel, 1)  # batch × steps × channels × kernel
        return self.lin(u.reshape(u.shape[0], u.shape[1], -1))


class Net(nn.Module):
    def __init__(self, features: int = FEATURES):
        super().__init__()
        self.conv1 = Conv(features, CHANNELS, KERNEL)
        self.conv2 = Conv(CHANNELS, CHANNELS, KERNEL)
        self.lstm = nn.LSTM(CHANNELS, HIDDEN, batch_first=True)
        self.out = nn.Linear(HIDDEN, 3)

    def forward(self, x: torch.Tensor) -> torch.Tensor:  # batch × time × features
        z = torch.relu(self.conv2(torch.relu(self.conv1(x))))
        _, (h, _) = self.lstm(z)
        return self.out(h[-1])


def block_starts(blocks: np.ndarray) -> np.ndarray:
    """First column of each sample's block; blocks must be contiguous."""
    blocks = np.asarray(blocks)
    change = np.concatenate([[True], blocks[1:] != blocks[:-1]])
    ids = blocks[change]
    if len(np.unique(ids)) != len(ids):
        raise ValueError("a block appears in two places")
    first = np.flatnonzero(change)
    return first[np.cumsum(change) - 1]


def windows(X: torch.Tensor, starts: torch.Tensor, idx: torch.Tensor, window: int | None = None):
    """The window of each sample in idx: batch × window × features."""
    window = window or WINDOW
    offs = torch.arange(-(window - 1), 1, device=idx.device)
    cols = torch.maximum(idx[:, None] + offs[None, :], starts[idx][:, None])
    return X[cols]


def _epoch_order(n: int, seed: int, epoch: int) -> torch.Tensor:
    g = torch.Generator().manual_seed(seed * 1_000 + epoch)
    return torch.randperm(n, generator=g)


@torch.no_grad()
def evaluate(model, X, starts, idx, y=None, window: int | None = None):
    """Mean cross-entropy (if labels are given) and predicted classes 0–2."""
    window = window or WINDOW
    model.eval()
    loss, preds = 0.0, []
    for s in range(0, len(idx), EVAL_BATCH):
        b = idx[s : s + EVAL_BATCH]
        logits = model(windows(X, starts, b, window))
        if y is not None:
            loss += float(nn.functional.cross_entropy(logits, y[b], reduction="sum"))
        preds.append(logits.argmax(dim=1))
    model.train()
    p = torch.cat(preds).cpu().numpy() if preds else np.zeros(0, dtype=np.int64)
    return (loss / len(idx) if y is not None and len(idx) else None), p


@torch.no_grad()
def probabilities(model, X, starts, idx, window: int | None = None) -> np.ndarray:
    """Class probabilities of each sample in idx, one column per class."""
    model.eval()
    out = [
        torch.softmax(model(windows(X, starts, idx[s : s + EVAL_BATCH], window)), dim=1)
        for s in range(0, len(idx), EVAL_BATCH)
    ]
    model.train()
    return torch.cat(out).cpu().numpy()


def train(
    X: torch.Tensor,
    y: torch.Tensor,
    starts: torch.Tensor,
    fit: torch.Tensor,
    epochs: int,
    checkpoint: Path,
    validation: torch.Tensor | None = None,
    seed: int = SEED,
    stop_after: int | None = None,
    window: int | None = None,
    batch: int | None = None,
):
    """Train for `epochs`, saving model, optimiser and history after each
    epoch; resume from `checkpoint` if it exists. Returns (model, history)."""
    window = window or WINDOW
    batch = batch or BATCH
    checkpoint = Path(checkpoint)
    torch.manual_seed(seed)
    model = Net(X.shape[1]).to(X.device)
    opt = torch.optim.Adam(model.parameters(), lr=LEARNING_RATE)
    history, done = [], 0
    if checkpoint.exists():
        state = torch.load(checkpoint, map_location=X.device, weights_only=False)
        model.load_state_dict(state["model"])
        opt.load_state_dict(state["optimizer"])
        history, done = state["history"], state["epoch"]
    loss_fn = nn.CrossEntropyLoss()
    for epoch in range(done + 1, epochs + 1):
        order = fit[_epoch_order(len(fit), seed, epoch).to(fit.device)]
        total = 0.0
        for s in range(0, len(order), batch):
            b = order[s : s + batch]
            opt.zero_grad(set_to_none=True)
            loss = loss_fn(model(windows(X, starts, b, window)), y[b])
            loss.backward()
            opt.step()
            total += float(loss.detach()) * len(b)
        rec = {"epoch": epoch, "train_loss": total / len(order)}
        if validation is not None:
            rec["validation_loss"], _ = evaluate(model, X, starts, validation, y, window)
        history.append(rec)
        tmp = checkpoint.with_suffix(".tmp")
        torch.save(
            {
                "model": model.state_dict(),
                "optimizer": opt.state_dict(),
                "history": history,
                "epoch": epoch,
            },
            tmp,
        )
        tmp.replace(checkpoint)
        if stop_after is not None and epoch >= stop_after:
            break
    return model, history


def chosen_epochs(history: list[dict]) -> int:
    """Epoch with the lowest validation loss (the first one on ties)."""
    v = [h["validation_loss"] for h in history]
    return int(np.argmin(v)) + 1


def job_name(fold: int, k: int) -> str:
    return f"fold{fold}_k{k}_deep.json"


def run_job(
    npy: Path,
    layout_path: Path,
    work: Path,
    fold: int,
    k: int,
    device: str = "cuda",
    stop_after: int | None = None,
    max_epochs: int | None = None,
) -> str | None:
    """Choose the epochs, refit and score one fold and horizon. With
    `stop_after`, stop after that many epochs of the current phase (a
    checkpoint is on disk) and return None."""
    deterministic()
    max_epochs = max_epochs or MAX_EPOCHS
    work = Path(work)
    out = work / job_name(fold, k)
    if out.exists():
        return out.name
    ck = work / "checkpoints"
    ck.mkdir(parents=True, exist_ok=True)
    start = time.perf_counter()
    h = HORIZONS.index(k)
    tr, te = load(npy, "Train", fold, mmap=True), load(npy, "Test", fold, mmap=True)
    dev = torch.device(device)
    X = torch.tensor(np.ascontiguousarray(tr[:FEATURES].T, dtype=np.float32), device=dev)
    Xt = torch.tensor(np.ascontiguousarray(te[:FEATURES].T, dtype=np.float32), device=dev)
    y_np, yt_np = labels(tr)[h], labels(te)[h]
    y = torch.tensor(y_np.astype(np.int64) - 1, device=dev)
    del tr, te
    day, stock, test_stock = load_layout(layout_path)[fold]
    starts = torch.tensor(block_starts(day.astype(np.int64) * 10 + stock), device=dev)
    tstarts = torch.tensor(block_starts(test_stock.astype(np.int64)), device=dev)
    fit_np, val_np = validation_split(fold, day, stock)
    fit = torch.tensor(fit_np, device=dev)
    val = torch.tensor(val_np, device=dev)
    seed = SEED
    _, hist = train(
        X, y, starts, fit, max_epochs, ck / f"fold{fold}_k{k}_select.pt", val, seed, stop_after
    )
    if len(hist) < max_epochs:
        return None
    epochs = chosen_epochs(hist)
    allcols = torch.arange(X.shape[0], device=dev)
    refit_stop = None if stop_after is None else max(stop_after - max_epochs, 0) or None
    model, hist2 = train(
        X, y, starts, allcols, epochs, ck / f"fold{fold}_k{k}_refit.pt", None, seed, refit_stop
    )
    if len(hist2) < epochs:
        return None
    _, pred = evaluate(model, Xt, tstarts, torch.arange(Xt.shape[0], device=dev))
    pred = pred.astype(np.int8) + 1
    c = confusion(yt_np, pred)
    rec = {
        "fold": fold,
        "k": k,
        "family": "deep",
        "selection_history": hist,
        "chosen_epochs": epochs,
        "refit_history": hist2,
        "chosen": {"epochs": epochs},
        "test": scores(c),
        "confusion": c.tolist(),
        "test_prediction_sha256": hashlib.sha256(pred.tobytes()).hexdigest(),
        "fit_samples": int(len(fit_np)),
        "validation_samples": int(len(val_np)),
        "refit_samples": int(len(allcols)),
        "device": torch.cuda.get_device_name(0) if dev.type == "cuda" else "cpu",
        "torch": torch.__version__,
        "seconds": time.perf_counter() - start,
    }
    tmp = out.with_suffix(".tmp")
    tmp.write_text(json.dumps(_round(rec), indent=2, sort_keys=True) + "\n", encoding="utf-8")
    tmp.replace(out)
    return out.name


def scheduled_job(npy: str, layout: str, fold: int, k: int, device: str = "cuda") -> dict:
    """``run_job`` as a job for the scheduler: its checkpoints are in the
    folder the scheduler hands on, and the time it took is left out."""
    name = run_job(Path(npy), Path(layout), Path("checkpoint"), fold, k, device)
    rec = json.loads((Path("checkpoint") / name).read_text(encoding="utf-8"))
    del rec["seconds"]
    return rec


def run_all(npy: Path, layout_path: Path, work: Path, device: str = "cuda") -> None:
    for fold in sorted(FOLDS, reverse=True):
        for k in HORIZONS:
            t = time.strftime("%H:%M:%S")
            name = run_job(npy, layout_path, work, fold, k, device)
            print(f"{t} -> {time.strftime('%H:%M:%S')} {name}", flush=True)


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run", help="every fold and horizon, resuming finished work")
    j = sub.add_parser("job", help="one fold and horizon")
    for p in (r, j):
        p.add_argument("--npy", type=Path, required=True)
        p.add_argument("--layout", type=Path, required=True)
        p.add_argument("--work", type=Path, required=True)
        p.add_argument("--device", default="cuda")
    j.add_argument("--fold", type=int, required=True)
    j.add_argument("--k", type=int, required=True)
    j.add_argument("--stop-after", type=int)
    args = ap.parse_args(argv)
    if args.cmd == "run":
        run_all(args.npy, args.layout, args.work, args.device)
        return
    print(run_job(args.npy, args.layout, args.work, args.fold, args.k, args.device, args.stop_after))


if __name__ == "__main__":
    main()
