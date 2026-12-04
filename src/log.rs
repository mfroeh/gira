use std::{
    borrow::Cow,
    collections::{self, BTreeMap},
    env,
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, ErrorKind, Write},
    os::fd::{AsRawFd, RawFd},
    path::{Path, PathBuf},
};

use serde::{Serialize, de::DeserializeOwned};

use crate::{
    Consistency::{self, BufferedWrites, DirectWrites, SyncedWrites},
    Error::{self},
    Value, WalRecoveryMode, err,
    record::{self, Record},
    sync_directory, sync_file,
};

pub(crate) fn replay_all<K, V>(
    dir: &Path,
    max_sstable_idx: u64,
    into: &mut BTreeMap<K, Value<V>>,
    recovery_mode: WalRecoveryMode,
) -> Result<u64, Error>
where
    K: DeserializeOwned + Eq + Ord,
    V: DeserializeOwned,
{
    let mut unflushed_logs = Vec::new();
    for f in fs::read_dir(dir).map_err(Error::io(dir))? {
        let f = f.map_err(Error::io(dir))?;
        match f
            .path()
            .file_name()
            .and_then(|fname| fname.to_str())
            .map(|s| s.parse::<u64>())
        {
            None | Some(Err(_)) => {
                return Err(err!("corrupted", &f.path(), "unexpected file name"));
            }
            Some(Ok(idx)) => {
                if idx <= max_sstable_idx {
                    let _ = fs::remove_file(f.path());
                } else {
                    unflushed_logs.push((idx, f.path()));
                }
            }
        }
    }
    unflushed_logs.sort_by_key(|&(idx, _)| idx);

    let mut max_unflushed_idx = None;
    for (idx, path) in unflushed_logs {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(recovery_mode != WalRecoveryMode::AbsoluteConsistency)
            .open(&path)
            .map_err(Error::io(&path))?;
        // If this log was re-opened from a previously killed process, it may have records in the page cache, that were not flushed to disk. By syncing here, we guarantee that we only serve data that is persisted on disk.
        sync_file(file.as_raw_fd(), false).map_err(Error::io(&path))?;
        replay(file, &path, into, recovery_mode)?;
        max_unflushed_idx = Some(idx);
    }
    Ok(max_unflushed_idx.unwrap_or(max_sstable_idx + 1))
}

fn replay<K, V>(
    mut file: File,
    path: &Path,
    into: &mut collections::BTreeMap<K, Value<V>>,
    recovery_mode: WalRecoveryMode,
) -> Result<(), Error>
where
    K: DeserializeOwned + Eq + Ord,
    V: DeserializeOwned,
{
    let len = file.metadata().map_err(Error::io(path))?.len();
    let mut off = 0;
    while off < len {
        let res = Record::<K, V>::read(&file, off, path);
        match res {
            Ok((record, new_off)) => {
                off = new_off;
                into.insert(record.key, record.value);
            }
            Err(err) => {
                let truncate = |file: &mut File| -> Result<(), Error> {
                    file.set_len(off)
                        .map_err(|e| err!("io", path, e, "truncate"))?;
                    sync_file(file.as_raw_fd(), false).map_err(|e| err!("io", path, e, "fsync"))
                };

                use WalRecoveryMode::*;
                match (recovery_mode, &err) {
                    (AbsoluteConsistency, _) => return Err(err),
                    (_, Error::InvalidArgument { .. }) => return Err(err),
                    (CorruptedTail | PointInTime, Error::IO { error, .. }) => {
                        return if ErrorKind::UnexpectedEof == error.kind() {
                            truncate(&mut file)
                        } else {
                            Err(err)
                        };
                    }
                    (PointInTime, Error::Corrupted { .. }) => {
                        truncate(&mut file)?;
                        return Ok(());
                    }
                    // TODO: Try to handle some of these gracefully (e.g. zero-filled tail)
                    (CorruptedTail, Error::Corrupted { .. }) => {
                        return Err(err);
                    }
                    (_, Error::Poisoned { .. }) => unreachable!(),
                };
            }
        };
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct Log {
    poisoned: bool,
    path: PathBuf,
    writer: BufferedWriter,
}

impl Log {
    pub(crate) fn open(path: PathBuf, consistency: Consistency) -> Result<Log, Error> {
        let path = get_absolute(&path).map_err(Error::io(&path))?;

        let file = match File::create_new(&path) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                OpenOptions::new().append(true).open(&path)
            }
            Ok(_) => {
                // Ensure the file creation is flushed to disk.
                sync_directory(path.parent().expect("no parent")).map_err(Error::io(&path))?;
                OpenOptions::new().append(true).open(&path)
            }
            Err(e) => Err(e),
        }
        .map_err(Error::io(&path))?;

        let writer = BufferedWriter::new(file, 8192, consistency);

        Ok(Log {
            poisoned: false,
            path: path.to_path_buf(),
            writer,
        })
    }

    pub(crate) fn append<K: Serialize, V: Serialize>(
        &mut self,
        key: &K,
        value: Value<&V>,
    ) -> Result<(), Error> {
        if self.poisoned {
            return Err(err!("poisoned", &self.path));
        }
        record::write(key, value, &mut self.writer, &self.path).map_err(|e| match &e {
            Error::InvalidArgument { .. } => e,
            Error::IO { .. } => {
                self.poisoned = true;
                e
            }
            Error::Corrupted { .. } | Error::Poisoned { .. } => unreachable!(),
        })?;
        Ok(())
    }

    pub(crate) fn delete(self) -> Result<(), Error> {
        fs::remove_file(&self.path).map_err(Error::io(&self.path))?;
        Ok(())
    }
}

#[derive(Debug)]
struct BufferedWriter {
    inner: BufWriter<File>,
    fd: RawFd,
    writes: u64,
    consistency: Consistency,
}

impl BufferedWriter {
    pub(crate) fn new(file: File, capacity: usize, consistency: Consistency) -> Self {
        let fd = file.as_raw_fd();
        Self {
            inner: BufWriter::with_capacity(capacity, file),
            writes: 0,
            consistency,
            fd,
        }
    }
}

impl Write for BufferedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writes += 1;
        match self.consistency {
            SyncedWrites => {
                self.inner.write_all(buf)?;
                self.flush()?;
                Ok(buf.len())
            }
            DirectWrites { sync_interval } => {
                self.inner.write_all(buf)?;
                self.inner.flush()?;
                if self.writes >= sync_interval {
                    sync_file(self.fd, false)?;
                    self.writes = 0;
                }
                Ok(buf.len())
            }
            BufferedWrites { sync_interval } => {
                self.inner.write_all(buf)?;
                if self.writes >= sync_interval {
                    self.flush()?;
                }
                Ok(buf.len())
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()?;
        sync_file(self.fd, false)?;
        self.writes = 0;
        Ok(())
    }
}

impl Drop for BufferedWriter {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

fn get_absolute(path: &Path) -> io::Result<Cow<'_, Path>> {
    if !path.is_absolute() {
        let mut absolute_path = env::current_dir()?;
        absolute_path.push(path);
        Ok(Cow::Owned(absolute_path))
    } else {
        Ok(Cow::Borrowed(path))
    }
}

#[cfg(test)]
mod tests {
    use std::{assert_matches, collections::BTreeMap, os::unix::fs::FileExt};

    use crate::{
        Consistency::SyncedWrites,
        tests::{open_rw_tmp_file, unique_tmp_path},
    };

    use super::*;

    #[test]
    fn append_replay_happy() {
        let path = unique_tmp_path();
        let mut log = Log::open(path.clone(), SyncedWrites).unwrap();
        log.append(&String::from("abc"), Value::Some(&42)).unwrap();
        log.append(&String::from("123"), Value::Some(&123)).unwrap();

        let file = File::open(&path).unwrap();
        let mut map = BTreeMap::new();
        replay(file, &path, &mut map, WalRecoveryMode::AbsoluteConsistency).unwrap();
        assert_eq!(
            map,
            map_macro::btree_map! {
                String::from("abc") => Value::Some(42),
                String::from("123") => Value::Some(123)
            },
        );
    }

    #[test]
    #[cfg(not(target_vendor = "apple"))]
    fn log_append_poison_on_write_failure() {
        let path = PathBuf::from("/dev/full");
        let mut log = Log::open(path, SyncedWrites).unwrap();
        assert_matches!(
            log.append(&String::from("abc"), Value::Some(&42)),
            Err(Error::IO { .. })
        );
        assert!(log.poisoned);

        assert_matches!(
            log.append(&String::from("abc"), Value::Some(&42)),
            Err(Error::Poisoned { .. })
        );
    }

    #[test]
    fn replay_type_mismatch() {
        let path = unique_tmp_path();
        let mut log = Log::open(path.clone(), SyncedWrites).unwrap();
        log.append(&String::from("abc"), Value::Some(&42)).unwrap();
        log.append(&String::from("123"), Value::Some(&123)).unwrap();

        for recovery in [
            WalRecoveryMode::AbsoluteConsistency,
            WalRecoveryMode::CorruptedTail,
            WalRecoveryMode::PointInTime,
        ] {
            let file = File::open(&path).unwrap();
            assert_matches!(
                replay(
                    file,
                    &path,
                    &mut BTreeMap::<i64, Value<i32>>::new(),
                    recovery
                ),
                Err(Error::InvalidArgument { .. }),
            );
        }
    }

    #[test]
    fn replay_first_corrupted() {
        let (file, path) = open_rw_tmp_file();
        let mut log = Log::open(path.clone(), SyncedWrites).unwrap();
        log.append(&String::from("abc"), Value::Some(&42)).unwrap();
        log.append(&String::from("123"), Value::Some(&123)).unwrap();
        file.write_all_at(&0x13371337u32.to_le_bytes(), 0).unwrap();

        {
            let file = File::open(&path).unwrap();
            assert_matches!(
                replay(
                    file,
                    &path,
                    &mut BTreeMap::<String, Value<i32>>::new(),
                    WalRecoveryMode::AbsoluteConsistency
                ),
                Err(Error::Corrupted { .. }),
            );
        }

        {
            let file = File::open(&path).unwrap();
            assert_matches!(
                replay(
                    file,
                    &path,
                    &mut BTreeMap::<String, Value<i32>>::new(),
                    WalRecoveryMode::CorruptedTail,
                ),
                Err(Error::Corrupted { .. }),
            );
        }

        let file = OpenOptions::new()
            .write(true)
            .read(true)
            .open(&path)
            .unwrap();
        let mut map = BTreeMap::<String, Value<i32>>::new();
        replay(file, &path, &mut map, WalRecoveryMode::PointInTime).unwrap();
        assert_eq!(map, map_macro::btree_map! {});
    }

    #[test]
    fn replay_second_corrupted() {
        let (file, path) = open_rw_tmp_file();
        let mut log = Log::open(path.clone(), SyncedWrites).unwrap();
        log.append(&String::from("abc"), Value::Some(&42)).unwrap();
        let second_start = file.metadata().unwrap().len();
        log.append(&String::from("123"), Value::Some(&123)).unwrap();
        file.write_all_at(&0x13371337u32.to_le_bytes(), second_start)
            .unwrap();
        drop(log);

        let file = File::open(&path).unwrap();
        assert_matches!(
            replay(
                file,
                &path,
                &mut BTreeMap::<String, Value<i32>>::new(),
                WalRecoveryMode::AbsoluteConsistency,
            ),
            Err(Error::Corrupted { .. }),
        );

        let file = File::open(&path).unwrap();
        assert_matches!(
            replay(
                file,
                &path,
                &mut BTreeMap::<String, Value<i32>>::new(),
                WalRecoveryMode::CorruptedTail,
            ),
            Err(Error::Corrupted { .. }),
        );

        let file = OpenOptions::new()
            .write(true)
            .read(true)
            .open(&path)
            .unwrap();
        let mut map = BTreeMap::<String, Value<i32>>::new();
        replay(file, &path, &mut map, WalRecoveryMode::PointInTime).unwrap();
        assert_eq!(
            map,
            map_macro::btree_map! {
            String::from("abc") => Value::Some(42),
            }
        );
    }

    #[test]
    fn replay_second_unexpected_eof_absolute_consistency() {
        let (file, path) = open_rw_tmp_file();
        let mut log = Log::open(path.clone(), SyncedWrites).unwrap();
        log.append(&String::from("abc"), Value::Some(&42)).unwrap();
        log.append(&String::from("123"), Value::Some(&123)).unwrap();
        let file_len = file.metadata().unwrap().len();

        // Simulate incomplete write.
        let file = OpenOptions::new()
            .write(true)
            .read(true)
            .open(&path)
            .unwrap();
        file.set_len(file_len - 3).unwrap();
        let res = replay::<String, i32>(
            file,
            &path,
            &mut BTreeMap::new(),
            WalRecoveryMode::AbsoluteConsistency,
        );
        assert_matches!(res, Err(Error::IO { .. }));
        // File was not truncated.
        assert_eq!(
            File::open(&path).unwrap().metadata().unwrap().len(),
            file_len - 3
        );
    }

    #[test]
    fn replay_second_unexpected_eof() {
        let (file, path) = open_rw_tmp_file();
        // Use AbsoluteConsistency such that all writes are flushed/synced before the tests below.
        let mut log = Log::open(path.clone(), SyncedWrites).unwrap();
        log.append(&String::from("abc"), Value::Some(&42)).unwrap();
        let second_start = file.metadata().unwrap().len();
        log.append(&String::from("123"), Value::Some(&123)).unwrap();
        let file_len = file.metadata().unwrap().len();
        let second_len = file_len - second_start;

        for mode in [WalRecoveryMode::CorruptedTail, WalRecoveryMode::PointInTime] {
            for i in 1..second_len {
                // Simulate incomplete write.
                let file = OpenOptions::new()
                    .write(true)
                    .read(true)
                    .open(&path)
                    .unwrap();
                assert_eq!(file.metadata().unwrap().len(), file_len);
                file.set_len(second_start + i).unwrap();

                let mut map = BTreeMap::new();
                replay::<String, i32>(file, &path, &mut map, mode).unwrap();
                assert_eq!(
                    map,
                    map_macro::btree_map! { String::from("abc") => Value::Some(42) },
                    "{path:?} {i}",
                );

                // File was truncated.
                assert_eq!(
                    File::open(&path).unwrap().metadata().unwrap().len(),
                    second_start
                );

                // Appending still works as expected.
                let mut log = Log::open(path.clone(), SyncedWrites).unwrap();
                log.append(&String::from("123"), Value::Some(&123)).unwrap();
                let mut map = BTreeMap::new();
                replay::<String, i32>(File::open(&path).unwrap(), &path, &mut map, mode).unwrap();
                assert_eq!(
                    map,
                    map_macro::btree_map! {
                        String::from("abc") => Value::Some(42),
                        String::from("123") => Value::Some(123)
                    },
                    "{path:?}",
                );
            }
        }
    }
}
