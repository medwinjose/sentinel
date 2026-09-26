use std::time::Instant;

fn main() {
    let num_samples = 1_000_000;
    let mut deltas = Vec::with_capacity(num_samples);

    let mut prev = Instant::now();
    for _ in 0..num_samples {
        let now = Instant::now();
        let delta = now.duration_since(prev).as_nanos();
        if delta > 0 {
            deltas.push(delta);
        }
        prev = now;
    }

    deltas.sort_unstable();
    let min_nonzero = deltas.first().unwrap_or(&0);
    println!("Minimum non-zero Instant::now() delta: {} ns", min_nonzero);

    let p50 = deltas[deltas.len() / 2];
    println!("Median non-zero delta (approx granularity): {} ns", p50);
}
