use std::{
    env, fs,
    hint::black_box,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use criterion::{Criterion, criterion_group, criterion_main};
use gira::StoreBuilder;
use rand::{random, random_iter, random_range};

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
    const COUNT: usize = 1000;
    c.bench_function(&format!("random-write-{}", COUNT), |b| {
        let dir = unique_tmp_path();
        let mut store = StoreBuilder::new()
            .max_in_memory_entries(COUNT / 4)
            .open(dir)
            .unwrap();
        b.iter(|| {
            for _ in 0..COUNT {
                let key: i64 = random();
                let value: i64 = random();
                black_box(store.put(key, value).unwrap());
            }
        })
    });
}

fn random_read(c: &mut Criterion) {
    const COUNT: usize = 1000;
    c.bench_function(&format!("random-read-{}", COUNT), |b| {
        let dir = unique_tmp_path();
        let mut store = StoreBuilder::new()
            .max_in_memory_entries(COUNT / 4)
            .open(dir)
            .unwrap();
        let tuples: Vec<(i64, i64)> = random_iter().zip(random_iter()).take(COUNT).collect();
        for &(key, value) in &tuples {
            store.put(key, value).unwrap();
        }

        b.iter(|| {
            for _ in 0..COUNT {
                let random_idx = random_range(0..COUNT);
                let key = tuples[random_idx].0;
                black_box(store.get(&key).unwrap());
            }
        })
    });
}

criterion_group! {
    name = benches;
    config = Criterion::default().sample_size(10);
    targets = random_write, random_read
}
criterion_main!(benches);
