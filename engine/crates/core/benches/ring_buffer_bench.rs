use criterion::{black_box, criterion_group, criterion_main, Criterion};
use crossbeam_queue::ArrayQueue;
use rtrb::RingBuffer;
use std::sync::Arc;
use std::thread;

fn bench_spsc(c: &mut Criterion) {
    let capacity = 65536;
    let n_messages = 1_000_000;

    let mut group = c.benchmark_group("SPSC Ring Buffer");

    group.bench_function("crossbeam_ArrayQueue", |b| {
        b.iter(|| {
            let q = Arc::new(ArrayQueue::new(capacity));
            let q_c = Arc::clone(&q);

            let producer = thread::spawn(move || {
                for i in 0..n_messages {
                    while q.push(i).is_err() {}
                }
            });

            let mut received = 0;
            while received < n_messages {
                if let Some(msg) = q_c.pop() {
                    black_box(msg);
                    received += 1;
                }
            }
            producer.join().unwrap();
        });
    });

    group.bench_function("rtrb_RingBuffer", |b| {
        b.iter(|| {
            let (mut producer, mut consumer) = RingBuffer::new(capacity);

            let prod_thread = thread::spawn(move || {
                for i in 0..n_messages {
                    while producer.push(i).is_err() {}
                }
            });

            let mut received = 0;
            while received < n_messages {
                if let Ok(msg) = consumer.pop() {
                    black_box(msg);
                    received += 1;
                }
            }
            prod_thread.join().unwrap();
        });
    });

    group.finish();
}

criterion_group!(benches, bench_spsc);
criterion_main!(benches);
