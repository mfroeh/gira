use std::{
    collections::HashMap,
    env, fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use criterion::{Criterion, criterion_group, criterion_main};
use gira::{Return, StoreBuilder};
use rand::{random_iter, random_range};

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

fn random_read(c: &mut Criterion) {
    const COUNT: usize = 100;
    c.bench_function(&format!("random-read-{}", COUNT), |b| {
        let dir = unique_tmp_path();
        let mut store = StoreBuilder::new()
            .max_in_memory_entries(COUNT / 4)
            .open(dir)
            .unwrap();
        let mut want = HashMap::with_capacity(COUNT);
        let tuples: Vec<(i64, i64)> = random_iter().zip(random_iter()).take(COUNT).collect();
        for &(key, value) in &tuples {
            want.insert(key, value);
            store.put(key, value).unwrap();
        }

        b.iter(|| {
            let random_idx = random_range(0..COUNT);
            let key = tuples[random_idx].0;
            match store.get(&key).unwrap() {
                Return::None => unreachable!(),
                Return::Borrow(b) => assert_eq!(b, want.get(&key).unwrap()),
                Return::Owned(o) => assert_eq!(o, *want.get(&key).unwrap()),
            }
        })
    });
}

criterion_group!(benches, random_read);
criterion_main!(benches);
