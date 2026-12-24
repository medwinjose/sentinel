# Fuzz targets

Coverage-guided targets (cargo-fuzz, libFuzzer) for everything in `sentinel-gateway` and `sentinel-bft` that reads
bytes from a peer, a client or a file. They need Linux and a nightly toolchain, so this crate is
not a member of the engine's workspace; CI only checks that it compiles.

```
cargo install cargo-fuzz --locked
cargo +nightly fuzz run --fuzz-dir . messages -- -max_total_time=600
```

What each target checks, what they found and the campaign's figures:
[docs/fuzzing.md](../../docs/fuzzing.md).
