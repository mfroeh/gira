use std::{env, error::Error, fs, path::PathBuf};

use gira::StoreBuilder;
use rand::random;

fn main() -> Result<(), Box<dyn Error>> {
    let mut dir = PathBuf::from(env::var("HOME")?);
    dir.push(".local/state/gira/example-write");
    fs::create_dir_all(&dir)?;
    let mut store = StoreBuilder::new().open(dir).unwrap();
    for _ in 0..1000 {
        let key: i64 = random();
        let value: i64 = random();
        println!("{:?}", store.put(key, value)?);
    }
    Ok(())
}
