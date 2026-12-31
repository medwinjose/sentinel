# Python interface to the engine

Research code in Python calls the Rust order book and simulation runner through a C interface,
the crate `engine/crates/ffi` (`sentinel-ffi`), which builds a shared library. The module
`sentinel_analysis.engine` loads it with the standard library's `ctypes`; no compiled Python
extension and no extra dependency is needed. Each call forwards to `sentinel_core::book::OrderBook`
or `sentinel_agents::sim::run`, so a seeded run from Python is the same run as from `sentinel-sim`.

## Build and load

```bash
cd engine
cargo build --release -p sentinel-ffi   # or cargo build --workspace (debug build)
```

`sentinel_analysis.engine` looks for the library in this order: the path in the
`SENTINEL_ENGINE_LIB` environment variable, then `engine/target/release` and `engine/target/debug`
of the repository the package is installed from (`sentinel_ffi.dll` on Windows,
`libsentinel_ffi.so` on Linux, `libsentinel_ffi.dylib` on macOS). The library and the module
carry an interface version, checked when the library is loaded.

## Use

```python
from sentinel_analysis import engine
from sentinel_analysis.engine import Book, Side

r = engine.run_simulation(seed=42, steps=2000, trust_modifier_strength=10.0)
r.summary["mm_adverse_selection"]   # ticks x lots, simulation
r.agents                            # one row per agent: counts, trust score, markouts
r.mids, r.ofi                       # numpy arrays, one value per 0.1 s sample
r.aggressor_signs                   # +1 / -1 for each incoming order that traded
r.cancel_lifetimes_us[1]            # the noise trader's cancelled-order lifetimes

with Book() as b:
    b.add(1, agent_id=7, side=Side.ASK, price=101, quantity=5)
    trades = b.add(2, agent_id=6, side=Side.BID, price=101, quantity=3)
    b.best_ask(), b.depth_within(Side.ASK, 0), b.levels(Side.ASK)
```

`run_simulation` takes a preset (`"standard"`, `"adaptive"`, `"adaptive_vs_mm"`, `"estimated"` or
`"following"`, the `SimConfig` constructors of the same names), the seed, the number of events, the trust modifier
strength, the spoofer mode (`"preset"`, `"absent"`, or `"no_layering"`, the control without
layer orders), optionally the market maker's imbalance weight ψ, and optionally `params`, a
dictionary that overrides agent parameters of the chosen preset: `touch_join` (the share of
the noise trader's passive orders placed at its side's best price, 0 by default), `mean_lifetime`
(seconds), `noise_mu` and `informed_mu` (the arrival baselines, per second), `p_cross` (the
noise trader's crossing probability), `sigma_sq` (the fundamental's variance, ticks² per
second, also the market maker's σ²), `placement_exponent` (how fast its passive orders thin out behind
the best price), and, for a noise trader whose orders follow the price, `follow_rate`, `follow_fraction`
and `crossing_run_exponent` ([stylised-facts.md](stylised-facts.md#the-agent-model-fitted-by-simulated-moments)). A value out of range, or a parameter of an agent the preset
does not have, is rejected. Other parameters are set in Rust.

## The C interface

- Opaque handles: `sn_book_new` / `sn_book_free` and `sn_sim_run` (or `sn_sim_run_with`, which
  also takes the agent parameters as a struct with a bit per parameter set) / `sn_sim_free`. A handle is
  used from one thread at a time and freed once by its owner; the Python classes do this.
- Every function returns a status code: 0 ok, 1 null pointer, 2 invalid argument, 3 empty side,
  10–13 the book's errors (invalid price, invalid quantity, duplicate id, order not found), 99 a
  panic caught at the boundary. Python raises `EngineError` with the code.
- Variable-length results are copied into a buffer the caller owns; a first call with capacity
  0 returns the length.
- Structs are `#[repr(C)]` and mirrored field by field in `engine.py`.

## Tests

- `engine/crates/ffi/tests/interface.rs`: 42 runs through the interface (seven configurations,
  three seeds, trust modifier 0 and 10) equal direct calls of `sim::run` in every field the
  interface returns, floats bit for bit; book calls with hand-computed fills; every rejected
  input returns its status code; agent parameters set through the interface equal a direct run
  of the changed configuration, each changes the run alone, and bad values are rejected.
- `analysis/tests/test_engine.py`: two of the fixed runs of `engine/crates/agents/tests/golden.rs`
  give the same fingerprints from Python; runs are deterministic; the book agrees after every
  action with a linear-scan reference written in Python on 2,000 seeded random orders and
  cancels, including rejected ones. Without the library these tests are skipped; CI sets
  `SENTINEL_REQUIRE_ENGINE=1`, so there a missing library fails the run.

The interface uses `ctypes`. A PyO3 extension module would give typed Python objects without the
hand-written struct mirrors, at the cost of a further dependency and a build step; it is not planned.
