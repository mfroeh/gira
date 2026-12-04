#[cfg(not(unix))]
const _: () = compile_error!("this is a UNIX only crate");

use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt::Debug;
use std::fs;
use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::io::ErrorKind::AlreadyExists;
use std::io::ErrorKind::Interrupted;
use std::mem;
use std::os::fd::AsRawFd;
use std::os::fd::RawFd;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;

mod log;
use log::Log;

mod sstable;
use sstable::SSTable;

mod merge;

mod record;

macro_rules! err {
    ("io",$path:expr,$error:expr) => {{
        let path: &Path = $path;
        Error::IO {
            path: path.to_path_buf(),
            context: String::from(""),
            error: $error,
        }
    }};
    ("io",$path:expr,$error:expr,$($arg:tt)*) => {
        {
        let path: &Path = $path;
            Error::IO {
            path: path.to_path_buf(),
            context: format!($($arg)*),
            error: $error,
        } }
    };
    ("invalid_argument",$path:expr,$($arg:tt)*) => {
        {
            let path: &Path = $path;
            Error::InvalidArgument {
                path: path.to_path_buf(),
                context: format!($($arg)*),
            }
        }
    };
    ("corrupted",$path:expr,$($arg:tt)*) => {
        {
            let path: &Path = $path;
            Error::Corrupted {
                path: path.to_path_buf(),
                context: format!($($arg)*),
            }
        }
    };
    ("poisoned",$path:expr,$($arg:tt)*) => {
        {
        let path: &Path = $path;
        Error::Poisoned {
            path: path.to_path_buf(),
            context: format!($($arg)*),
        }
        }
    };
    ("poisoned",$path:expr) => {
        {
        let path: &Path = $path;
        Error::Poisoned {
            path: path.to_path_buf(),
            context: String::from(""),
        }
        }
    };
}

pub(crate) use err;

use crate::merge::merge;
use crate::sstable::CompactionLevel;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{path}: IO: {context}")]
    IO {
        path: PathBuf,
        #[source]
        error: io::Error,
        context: String,
    },
    #[error("{path}: invalid argument: {context}")]
    InvalidArgument { path: PathBuf, context: String },
    #[error("{path}: corrupted: {context}")]
    Corrupted { path: PathBuf, context: String },
    #[error("{path}: poisoned: {context}")]
    Poisoned { path: PathBuf, context: String },
}

impl Error {
    fn io(path: impl AsRef<Path>) -> impl FnOnce(io::Error) -> Self {
        let path = path.as_ref().to_path_buf();
        move |e| err!("io", &path, e)
    }

    fn context(self, added: impl AsRef<str>) -> Self {
        let added = added.as_ref();
        match self {
            Self::IO {
                path,
                error,
                context,
            } => Self::IO {
                path,
                error,
                context: format!("{added}: {context}"),
            },
            Self::InvalidArgument { path, context } => Self::InvalidArgument {
                path,
                context: format!("{added}: {context}"),
            },
            Self::Corrupted { path, context } => Self::Corrupted {
                path,
                context: format!("{added}: {context}"),
            },
            Self::Poisoned { path, context } => Self::Poisoned {
                path,
                context: format!("{added}: {context}"),
            },
        }
    }
}

trait ErrorExt: Sized {
    fn context(self, added: impl AsRef<str>) -> Self;
}

impl<T> ErrorExt for Result<T, Error> {
    fn context(self, added: impl AsRef<str>) -> Self {
        match self {
            Ok(v) => Ok(v),
            Err(e) => Err(e.context(added)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum Value<V> {
    Tombstone,
    Some(V),
}

impl<V> Value<V> {
    fn as_ref(&self) -> Value<&V> {
        match self {
            Value::Tombstone => Value::Tombstone,
            Value::Some(v) => Value::Some(v),
        }
    }
}

impl<V> From<V> for Value<V> {
    fn from(value: V) -> Self {
        Self::Some(value)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Return<'a, V> {
    #[default]
    None,
    Borrow(&'a V),
    Owned(V),
}

impl<V> From<Value<V>> for Return<'_, V> {
    fn from(value: Value<V>) -> Self {
        match value {
            Value::Tombstone => Self::None,
            Value::Some(v) => Self::Owned(v),
        }
    }
}

impl<'a, V> From<Value<&'a V>> for Return<'a, V> {
    fn from(value: Value<&'a V>) -> Self {
        match value {
            Value::Tombstone => Self::None,
            Value::Some(v) => Self::Borrow(v),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consistency {
    /// Issues a write syscall every time a log entry is appended followed by fdatasync.
    /// Consistent in the case of process and OS crash for every acknowledged store operation.
    /// At most one entry (the last unacknowledged store operation) may not be durable in the case of OS crash.
    SyncedWrites,
    /// Issues a write syscall every time a log entry is appended and fdatasync's after every `sync_interval` writes.
    /// Consistent in the case of process crash for every acknowledged store operation.
    /// Up to `sync_interval - 1` entries may not be durable in the case of OS crash.
    DirectWrites { sync_interval: u64 },
    /// Buffers up to `sync_interval` log entries in user space and only guarantees after every `sync_interval` log entries.
    /// Potentially not consistent in the case of process crash in addition to OS crash.
    /// Up to `sync_interval - 1` entries may not be durable in the case of process/OS crash.
    BufferedWrites { sync_interval: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalRecoveryMode {
    /// Any kind of error during loading is an error.
    AbsoluteConsistency,
    /// The logs tail is truncated, upon encountering EOF before all records were read.
    CorruptedTail,
    /// In addition to corrupted tail truncation, the log is truncated after the first encountered corrupted record, regardless of where it is found.
    PointInTime,
}

#[derive(Debug)]
struct Config {
    max_in_memory_entries: usize,
    compaction_threshold: u64,
    consistency: Consistency,
    wal_recovery_mode: WalRecoveryMode,
}

#[derive(Debug)]
pub struct StoreBuilder {
    cfg: Config,
}

impl Default for StoreBuilder {
    fn default() -> Self {
        Self {
            cfg: Config {
                max_in_memory_entries: 1024,
                compaction_threshold: 1024,
                consistency: Consistency::BufferedWrites { sync_interval: 64 },
                wal_recovery_mode: WalRecoveryMode::PointInTime,
            },
        }
    }
}

impl StoreBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open<K, V>(self, dir_path: impl AsRef<Path>) -> Result<Store<K, V>, Error>
    where
        K: Serialize + DeserializeOwned + Ord,
        V: Serialize + DeserializeOwned,
    {
        Store::open(dir_path, self.cfg)
    }

    pub fn max_in_memory_entries(mut self, new: usize) -> Self {
        self.cfg.max_in_memory_entries = new;
        self
    }

    pub fn compaction_threshold(mut self, new: u64) -> Self {
        assert!(2 <= new);
        self.cfg.compaction_threshold = new;
        self
    }

    pub fn consistency(mut self, new: Consistency) -> Self {
        self.cfg.consistency = new;
        self
    }

    pub fn wal_recovery_mode(mut self, new: WalRecoveryMode) -> Self {
        self.cfg.wal_recovery_mode = new;
        self
    }
}

pub struct Store<K, V> {
    _lock: File,
    dir: PathBuf,
    cfg: Config,
    map: BTreeMap<K, Value<V>>,
    log: Log,
    levels: Vec<CompactionLevel<K, V>>,
    max_sstable_idx: u64,
    poisoned: bool,
}

impl<K, V> Store<K, V>
where
    K: Serialize + DeserializeOwned + Ord,
    V: Serialize + DeserializeOwned,
{
    fn open(dir_path: impl AsRef<Path>, cfg: Config) -> Result<Self, Error> {
        let dir = dir_path.as_ref().to_path_buf();
        fs::create_dir_all(&dir)
            .map_err(Error::io(&dir))
            .context("create dir")?;

        let lock_path = dir.join("lock");
        let lock = match File::create_new(&lock_path) {
            Err(e) if e.kind() == AlreadyExists => File::open(&lock_path),
            res => res,
        }
        .map_err(Error::io(&lock_path))?;

        lock.try_lock().map_err(|e| match e {
            TryLockError::Error(e) => err!("io", &lock_path, e),
            TryLockError::WouldBlock => {
                err!(
                    "invalid_argument",
                    &lock_path,
                    "{} already open",
                    dir.display()
                )
            }
        })?;

        let sstables_dir = dir.join("sstables");
        fs::create_dir_all(&sstables_dir).map_err(Error::io(&sstables_dir))?;
        let sstables = sstable::open_all(&sstables_dir).context("open SSTables")?;
        let max_idx = sstables
            .iter()
            .filter_map(|t| t.max_idx())
            .max()
            .unwrap_or(0);

        let sstables_tmp_dir = dir.join("sstables_tmp");
        fs::create_dir_all(&sstables_tmp_dir).map_err(Error::io(sstables_tmp_dir))?;

        let logs_dir = dir.join("logs");
        fs::create_dir_all(&logs_dir).map_err(Error::io(&logs_dir))?;

        let mut map: BTreeMap<K, Value<V>> = BTreeMap::new();
        let log_idx = log::replay_all(&logs_dir, max_idx, &mut map, cfg.wal_recovery_mode)
            .context("replay WALs")?;
        let log_path = logs_dir.join(log_idx.to_string());
        let log = Log::open(log_path, cfg.consistency).context("open log")?;

        Ok(Self {
            max_sstable_idx: max_idx,
            poisoned: false,
            levels: sstables,
            dir,
            _lock: lock,
            cfg,
            map,
            log,
        })
    }

    pub fn put(&mut self, k: K, v: V) -> Result<Return<'_, V>, Error> {
        if self.poisoned {
            return Err(err!("poisoned", &self.dir));
        }
        self.log.append(&k, Value::Some(&v))?;
        let v: Return<'_, V> = self
            .map
            .insert(k, Value::from(v))
            .map(Return::from)
            .unwrap_or_default();
        self.flush_if_required()?;
        Ok(v)
    }

    pub fn delete(&mut self, k: K) -> Result<(), Error> {
        if self.poisoned {
            return Err(err!("poisoned", &self.dir));
        }
        self.log.append::<K, V>(&k, Value::Tombstone)?;
        self.map.insert(k, Value::Tombstone);
        self.flush_if_required()
    }

    pub fn get<'a, Q>(&'a self, k: &Q) -> Result<Return<'a, V>, Error>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        if let Some(v) = self.map.get(k) {
            return Ok(Return::from(v.as_ref()));
        }
        self.lookup_disk(k)
    }

    fn lookup_disk<Q>(&self, k: &Q) -> Result<Return<'_, V>, Error>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        for level in &self.levels {
            for table in level.iter().rev() {
                if let Some(value) = table.binary_search(k)? {
                    return Ok(Return::from(value));
                }
            }
        }
        Ok(Return::None)
    }

    fn flush_if_required(&mut self) -> Result<(), Error> {
        if self.map.len() > self.cfg.max_in_memory_entries {
            self.flush()?;
            for (i, level) in self.levels.iter().enumerate() {
                let max_tables_on_level =
                    (self.cfg.compaction_threshold / 2u64.pow(i as u32)).max(2);
                if level.len() as u64 > max_tables_on_level {
                    self.compact(level.level)?;
                    break;
                }
            }
        }
        Ok(())
    }

    fn create_level(&mut self, dir: &Path, level: u64) -> io::Result<()> {
        fs::create_dir_all(dir).and_then(|_| sync_directory(self.dir.join("sstables")))?;
        self.levels.push(CompactionLevel {
            tables: BTreeSet::new(),
            dir: dir.to_path_buf(),
            level,
        });
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Error> {
        let idx = self.max_sstable_idx + 1;
        self.max_sstable_idx += 1;

        let tmp_path = self.dir.join("sstables_tmp").join(idx.to_string());
        let dir = self.dir.join("sstables/1");
        if self.levels.is_empty() {
            self.create_level(&dir, 1).map_err(Error::io(&dir))?;
        }
        let level = self.levels.first_mut().unwrap();
        let path = level.dir.join(idx.to_string());

        let create_table = || -> Result<SSTable<K, V>, Error> {
            let file = File::create_new(&tmp_path).map_err(Error::io(&tmp_path))?;
            sstable::write(
                file,
                &tmp_path,
                self.map.iter().map(|(k, v)| Ok((k, v.as_ref()))),
            )?;
            let mut table = SSTable::open(tmp_path.clone(), 1, idx)?;
            fs::rename(&tmp_path, &path).map_err(Error::io(&path))?;
            sync_directory(&dir).map_err(|e| err!("io", &path, e, "fsync {}", dir.display()))?;
            table.path = path.clone();
            Ok(table)
        };
        match create_table() {
            Ok(table) => {
                self.map.clear();
                level.push(table);

                let new_log_path = self.dir.join("logs").join((idx + 1).to_string());
                let log = Log::open(new_log_path, self.cfg.consistency).map_err(|e| {
                    self.poisoned = true;
                    err!("poisoned", &self.dir, "{e}")
                })?;
                let old_log = mem::replace(&mut self.log, log);
                let _ = old_log.delete();
                Ok(())
            }
            Err(err) => {
                let _ = fs::remove_file(&path);
                let _ = fs::remove_file(&tmp_path);
                match err {
                    Error::IO { .. } | Error::Corrupted { .. } => Ok(()),
                    _ => Err(err),
                }
            }
        }
    }

    fn compact(&mut self, level: u64) -> Result<(), Error> {
        assert!(level >= 1);
        let levels = self.levels.len();
        let new_level = level + 1;
        let new_dir = self.dir.join(format!("sstables/{}", new_level));
        if (levels as u64) < new_level {
            self.create_level(&new_dir, new_level)
                .map_err(Error::io(&new_dir))?;
        }

        let old_level = self.levels.get_mut(level as usize - 1).expect("level idx");
        let (older, newer) = match (old_level.tables.pop_first(), old_level.tables.pop_first()) {
            (None, None) => return Ok(()),
            (None, Some(table)) | (Some(table), None) => {
                old_level.tables.insert(table);
                return Ok(());
            }
            (Some(lhs), Some(rhs)) => (lhs, rhs),
        };

        let tmp_path = self.dir.join("sstables_tmp").join(newer.idx.to_string());
        let new_path = new_dir.join(newer.idx.to_string());

        let write_merged_table = || -> Result<SSTable<K, V>, Error> {
            let file = File::create(&tmp_path).map_err(Error::io(&tmp_path))?;
            let tuples = merge(&newer, &older);
            sstable::write(file, &tmp_path, tuples)?;
            let mut table: SSTable<K, V> = SSTable::open(tmp_path.clone(), new_level, newer.idx)?;
            fs::rename(&tmp_path, &new_path).map_err(Error::io(&new_path))?;
            sync_directory(&new_dir).map_err(Error::io(&new_dir))?;
            table.path = new_path;
            Ok(table)
        };
        match write_merged_table() {
            Ok(table) => {
                let _ = fs::remove_file(&older.path);
                let _ = fs::remove_file(&newer.path);
                let new_level = self.levels.get_mut(new_level as usize - 1).expect("level");
                new_level.push(table);
                Ok(())
            }
            Err(err) => {
                let old_level = self.levels.get_mut(level as usize - 1).expect("level idx");
                old_level.push(older);
                old_level.push(newer);
                let _ = fs::remove_file(&tmp_path);
                match err {
                    // Either of the input tables (which are currently loaded) or the newly written table is corrupted. Either case is unrecoverable.
                    Error::Corrupted { .. } => {
                        self.poisoned = true;
                        Err(err!("poisoned", &self.dir, "{err}"))
                    }
                    Error::IO { .. } => Ok(()),
                    Error::InvalidArgument { .. } | Error::Poisoned { .. } => Err(err),
                }
            }
        }
    }
}

pub(crate) fn sync_directory(dir: impl AsRef<Path>) -> io::Result<()> {
    let file = fs::File::open(dir)?;
    sync_file(file.as_raw_fd(), true)
}

pub(crate) fn sync_file(file: RawFd, metadata: bool) -> io::Result<()> {
    #[cfg(not(target_vendor = "apple"))]
    let fsync = |file: RawFd| {
        if metadata {
            unsafe { libc::fsync(file) }
        } else {
            unsafe { libc::fdatasync(file) }
        }
    };
    #[cfg(target_vendor = "apple")]
    let fsync = |file: RawFd| unsafe { libc::fcntl(file, libc::F_FULLFSYNC) };

    loop {
        if fsync(file) == 0 {
            break;
        }

        let err = io::Error::last_os_error();
        if err.kind() != Interrupted {
            return Err(err);
        }
    }
    Ok(())
}

impl<K, V> Debug for Store<K, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("dir", &self.dir)
            .field("cfg", &self.cfg)
            .field("map", &self.map.len())
            .field("log", &self.log)
            .field("levels", &self.levels)
            .field("max_sstable_idx", &self.max_sstable_idx)
            .field("poisoned", &self.poisoned)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        assert_matches, env,
        fs::{self, OpenOptions},
        os::unix::fs::FileExt,
        path,
        sync::Mutex,
    };

    use crate::record::Record;

    use super::*;

    static COUNTER: Mutex<u64> = Mutex::new(0);

    pub(crate) fn unique_tmp_path() -> PathBuf {
        let tmp_dir = env::current_dir().unwrap().join("tmp/test");
        let mut id = COUNTER.lock().unwrap();
        if *id == 0 {
            if tmp_dir.exists() {
                fs::remove_dir_all(&tmp_dir).unwrap();
            }
            fs::create_dir_all(&tmp_dir).unwrap();
        }
        *id += 1;
        let path = tmp_dir.join(id.to_string());
        if path.exists() && path.is_dir() {
            fs::remove_dir_all(&path).unwrap();
        }
        path
    }

    pub(crate) fn open_rw_tmp_file() -> (File, PathBuf) {
        let path = unique_tmp_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        (file, path)
    }

    pub(crate) fn make_sstable<K: Serialize + DeserializeOwned, V: Serialize + DeserializeOwned>(
        map: &BTreeMap<K, Value<V>>,
    ) -> (SSTable<K, V>, path::PathBuf) {
        let (file, path) = open_rw_tmp_file();
        sstable::write(file, &path, map.iter().map(|(k, v)| Ok((k, v.as_ref())))).unwrap();
        (
            SSTable::open(path.clone(), 1, 2).unwrap(),
            path.to_path_buf(),
        )
    }

    #[test]
    fn open_enforce_exclusive_dir() {
        let path = dbg!(unique_tmp_path());
        let _store1: Store<i32, i32> = StoreBuilder::new().open(&path).unwrap();
        assert_matches!(
            StoreBuilder::new().open::<i32, i32>(&path),
            Err(Error::InvalidArgument { .. })
        )
    }

    #[test]
    fn happy_in_memory_with_replay() {
        let path = dbg!(unique_tmp_path());
        let mut store: Store<String, i32> = StoreBuilder::new().open(&path).unwrap();
        store.put(String::from("abc"), 42).unwrap();
        assert_eq!(store.get("abc").unwrap(), Return::Borrow(&42));
        store.put(String::from("123"), 123).unwrap();
        assert_eq!(store.get("123").unwrap(), Return::Borrow(&123));
        store.delete(String::from("abc")).unwrap();
        assert_eq!(store.get("abc").unwrap(), Return::None);

        assert_eq!(
            store.map,
            map_macro::btree_map! { String::from("123") => Value::Some(123), String::from("abc") => Value::Tombstone }
        );

        // Replay from log.
        drop(store);
        store = StoreBuilder::new().open(&path).unwrap();
        assert_eq!(store.get("123").unwrap(), Return::Borrow(&123));
        assert_eq!(
            store.map,
            map_macro::btree_map! { String::from("123") => Value::Some(123), String::from("abc") => Value::Tombstone  }
        );

        // Append some more.
        store.put(String::from("1337"), 1337).unwrap();
        assert_eq!(store.get("1337").unwrap(), Return::Borrow(&1337));
        assert_eq!(
            store.map,
            map_macro::btree_map! { String::from("123") => Value::Some(123), String::from("1337") => Value::Some(1337), String::from("abc") => Value::Tombstone  }
        );
    }

    #[test]
    fn happy_flush_single_table() {
        let path = dbg!(unique_tmp_path());
        let mut store: Store<String, i32> = StoreBuilder::new()
            .max_in_memory_entries(4)
            .open(&path)
            .unwrap();
        store.put(String::from("1"), 1).unwrap();
        store.put(String::from("2"), 2).unwrap();
        store.delete(String::from("2")).unwrap();
        store.put(String::from("3"), 3).unwrap();
        store.delete(String::from("4")).unwrap();
        // No flush, existing entry.
        store.put(String::from("4"), 44).unwrap();

        // Force flush to disk.
        store.put(String::from("5"), 5).unwrap();
        assert_eq!(store.map, map_macro::btree_map! {});

        // Lookup from disk.
        assert_matches!(store.get("1"), Ok(Return::Owned(1)));
        assert_matches!(store.get("2"), Ok(Return::None));
        assert_matches!(store.get("5"), Ok(Return::Owned(5)));
        assert_matches!(store.get("4"), Ok(Return::Owned(44)));
        assert_matches!(store.get("6"), Ok(Return::None));

        // In-memory takes precedence over disk.
        store.put(String::from("4"), 4).unwrap();
        store.put(String::from("1"), 11).unwrap();
        store.delete(String::from("5")).unwrap();
        assert_matches!(store.get("4"), Ok(Return::Borrow(&4)));
        assert_matches!(store.get("1"), Ok(Return::Borrow(&11)));
        assert_matches!(store.get("5"), Ok(Return::None));

        // Never deleted/inserted entries return None.
        assert_matches!(store.get("1337"), Ok(Return::None));
    }

    #[test]
    fn happy_flush_many_tables() {
        let path = dbg!(unique_tmp_path());
        let mut store: Store<_, _> = StoreBuilder::new()
            .max_in_memory_entries(4)
            .open(&path)
            .unwrap();
        // Force 100 flushes.
        let flushes = 100;
        for f in 1..=flushes {
            for i in 1..=store.cfg.max_in_memory_entries + 1 {
                store.put(i, f * i).unwrap();
            }
        }

        // Lookup for any existing succeeds and matches the newest write.
        for i in 1..=store.cfg.max_in_memory_entries + 1 {
            assert_eq!(store.get(&i).unwrap(), Return::Owned(i * flushes));
        }
    }

    #[test]
    fn happy_reopen_after_flush() {
        let path = dbg!(unique_tmp_path());
        let mut store: Store<String, i32> = StoreBuilder::new()
            .max_in_memory_entries(2)
            .open(&path)
            .unwrap();
        store.put(String::from("1"), 1).unwrap();
        store.put(String::from("2"), 2).unwrap();
        // Force flush to disk.
        store.put(String::from("3"), 3).unwrap();
        assert_eq!(store.map, map_macro::btree_map! {});
        // Reopen.
        drop(store);
        store = StoreBuilder::new()
            .max_in_memory_entries(2)
            .open(&path)
            .unwrap();
        assert_eq!(store.map, map_macro::btree_map! {});

        store.put(String::from("4"), 4).unwrap();
        store.put(String::from("5"), 5).unwrap();
        // Flush next table.
        store.put(String::from("6"), 6).unwrap();
        assert_eq!(store.map, map_macro::btree_map! {});
        // Reopen.
        drop(store);
        store = StoreBuilder::new()
            .max_in_memory_entries(2)
            .open(&path)
            .unwrap();
        assert_eq!(store.map, map_macro::btree_map! {});

        // Still finds all.
        for i in 1..=6 {
            assert_eq!(store.get(&i.to_string()).unwrap(), Return::Owned(i));
        }
    }

    #[test]
    fn compact_happy() {
        let path = dbg!(unique_tmp_path());
        let mut store: Store<_, _> = StoreBuilder::new()
            .max_in_memory_entries(2)
            .compaction_threshold(2)
            .open(&path)
            .unwrap();

        // Force 2 flushes, which should not yet result in a compaction.
        for f in 1..=2 {
            for i in 1..=store.cfg.max_in_memory_entries + 1 {
                store.put(i * f as usize, (f as usize).pow(2)).unwrap();
            }
        }

        let mut first_level_tables = store.levels[0].iter();
        let first_table = first_level_tables
            .next()
            .unwrap()
            .into_iter()
            .map(Result::unwrap);
        assert!(first_table.eq([
            Record {
                key: 1,
                value: Value::Some(1)
            },
            Record {
                key: 2,
                value: Value::Some(1)
            },
            Record {
                key: 3,
                value: Value::Some(1)
            }
        ]));
        let second_table = first_level_tables
            .next()
            .unwrap()
            .into_iter()
            .map(Result::unwrap);
        assert!(second_table.eq([
            Record {
                key: 2,
                value: Value::Some(4)
            },
            Record {
                key: 4,
                value: Value::Some(4)
            },
            Record {
                key: 6,
                value: Value::Some(4)
            }
        ]));
        assert_eq!(store.levels.len(), 1);
        assert_eq!(store.levels[0].len(), 2);

        // Force another flush, which should result in a compaction of the oldest two tables.
        for i in 1..=store.cfg.max_in_memory_entries + 1 {
            store.put(i * 3, i * 3).unwrap();
        }
        assert_eq!(store.levels.len(), 2);
        assert_eq!(store.levels[0].len(), 1);
        assert_eq!(store.levels[1].len(), 1);

        let want_records_after_compaction = [
            Record {
                key: 1,
                value: Value::Some(1),
            },
            // Note that the older record for two was replaced by the newer entry.
            Record {
                key: 2,
                value: Value::Some(4),
            },
            Record {
                key: 3,
                value: Value::Some(1),
            },
            Record {
                key: 4,
                value: Value::Some(4),
            },
            Record {
                key: 6,
                value: Value::Some(4),
            },
        ];
        let compacted_table = store.levels[1].iter().next().unwrap();
        assert_eq!(
            compacted_table
                .into_iter()
                .map(Result::unwrap)
                .collect::<Vec<Record<usize, usize>>>(),
            want_records_after_compaction
        );

        drop(store);
        store = StoreBuilder::new()
            .max_in_memory_entries(2)
            .compaction_threshold(3)
            .open(&path)
            .unwrap();
        // Compaction is durable.
        assert_eq!(store.levels.len(), 2);
        assert_eq!(store.levels[0].len(), 1);
        assert_eq!(store.levels[1].len(), 1);
        let compacted_table = store.levels[1].iter().next().unwrap();
        assert!(
            compacted_table
                .into_iter()
                .map(Result::unwrap)
                .eq(want_records_after_compaction)
        );
        // And visible from the store.
        assert_matches!(store.get(&1).unwrap(), Return::Owned(1));
        assert_matches!(store.get(&2).unwrap(), Return::Owned(4));

        // This is from the original table[2].
        assert_matches!(store.get(&3).unwrap(), Return::Owned(3));

        // Compact many.
        for f in 1..=100 {
            for i in 1..=store.cfg.max_in_memory_entries + 1 {
                store.put(i * f as usize, (f as usize).pow(2)).unwrap();
            }
            for l in &store.levels {
                assert!(l.len() as u64 <= store.cfg.compaction_threshold);
            }
        }
    }

    #[test]
    fn compact_poison_on_corruption() {
        let path = dbg!(unique_tmp_path());
        let mut store: Store<_, _> = StoreBuilder::new()
            .max_in_memory_entries(0)
            .compaction_threshold(2)
            .open(&path)
            .unwrap();

        // Force 2 flushes, which should not yet result in a compaction.
        store.put(1, 2).unwrap();
        store.put(2, 4).unwrap();
        assert_eq!(store.levels.len(), 1);

        let file = OpenOptions::new()
            .write(true)
            .open(&store.levels[0].tables.first().unwrap().path)
            .unwrap();
        file.write_at(&0x13371337u32.to_le_bytes(), 0).unwrap();

        // Force another flush, which should result in a compaction of the oldest two tables, which will show a corruption when reading the oldest table and poison the store.
        assert_matches!(store.put(3, 6), Err(Error::Poisoned { .. }));
        assert!(store.poisoned);
    }
}
