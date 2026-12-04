use std::{
    env, fs,
    hint::black_box,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use gira::StoreBuilder;
use rand::random;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_tmp_path() -> PathBuf {
    let path = env::current_dir()
        .unwrap()
        .join("tmp/bench")
        .join(COUNTER.fetch_add(1, Ordering::AcqRel).to_string());
    if path.exists() && path.is_dir() {
        fs::remove_dir_all(&path).unwrap();
    }
    path
}

fn random_write(c: &mut Criterion) {
    const COUNT: usize = 10000;
    c.bench_function(&format!("random-write-{}", COUNT), |b| {
        b.iter_batched(
            || {
                let dir = unique_tmp_path();
                StoreBuilder::new()
                    .max_in_memory_entries(COUNT / 4)
                    .open(dir)
                    .unwrap()
            },
            |mut store| {
                for _ in 0..COUNT {
                    let key: i64 = random();
                    let value: i64 = random();
                    black_box(store.put(key, value).unwrap());
                }
            },
            BatchSize::LargeInput,
        );
    });
}

fn random_write_no_sync(c: &mut Criterion) {
    const COUNT: usize = 10000;
    c.bench_function(&format!("random-write-no-sync-{}", COUNT), |b| {
        b.iter_batched(
            || {
                let dir = unique_tmp_path();
                StoreBuilder::new()
                    .max_in_memory_entries(COUNT / 4)
                    .consistency(gira::Consistency::BufferedWrites {
                        sync_interval: COUNT as u64 + 1,
                    })
                    .open(dir)
                    .unwrap()
            },
            |mut store| {
                for _ in 0..COUNT {
                    let key: i64 = random();
                    let value: i64 = random();
                    black_box(store.put(key, value).unwrap());
                }
            },
            BatchSize::LargeInput,
        );
    });
}

criterion_group!(benches, random_write, random_write_no_sync);
criterion_main!(benches);
