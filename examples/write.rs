use std::{env, error::Error, fs, path::PathBuf};

use gira::StoreBuilder;
use rand::random;

fn main() -> Result<(), Box<dyn Error>> {
    let mut dir = PathBuf::from(env::var("HOME")?);
    dir.push(".local/state/gira/example-write");
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    fs::create_dir_all(&dir)?;
    let mut store = StoreBuilder::new().open(dir).unwrap();
    for _ in 0..1_000_000 {
        let key: i64 = random();
        let value: i64 = random();
        store.put(key, value)?;
    }
    println!("{store:?}");
    Ok(())
}
