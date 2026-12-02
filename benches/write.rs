use std::{
    env, fs,
    hint::black_box,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use criterion::{Criterion, criterion_group, criterion_main};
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
        b.iter(|| {
            let dir = unique_tmp_path();
            let mut store = StoreBuilder::new()
                .max_in_memory_entries(COUNT / 4)
                .open(dir)
                .unwrap();
            for _ in 0..COUNT {
                let key: i64 = random();
                let value: i64 = random();
                black_box(store.put(key, value).unwrap());
            }
        })
    });
}

criterion_group!(benches, random_write);
criterion_main!(benches);
