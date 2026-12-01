//! Object stores. The uploader needs `put`, `get_range` and `list`, and no
//! delete or overwrite of different content: a key's bytes never change.

use std::collections::BTreeMap;
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

pub trait ObjectStore: Send + Sync {
    /// Store `data` under `key`. Idempotent: the same key always gets the
    /// same bytes.
    fn put(&self, key: &str, data: &[u8]) -> io::Result<()>;
    /// `len` bytes at `off` (fewer at the end of the object); `None` if
    /// there is no such object.
    fn get_range(&self, key: &str, off: u64, len: usize) -> io::Result<Option<Vec<u8>>>;
    /// The whole object.
    fn get(&self, key: &str) -> io::Result<Option<Vec<u8>>> {
        self.get_range(key, 0, usize::MAX)
    }
    /// Up to `limit` keys that start with `prefix` and sort after
    /// `start_after`, in order.
    fn list(&self, prefix: &str, start_after: &str, limit: usize) -> io::Result<Vec<String>>;

    /// Every key under `prefix`, in order.
    fn list_all(&self, prefix: &str) -> io::Result<Vec<String>> {
        let mut out: Vec<String> = Vec::new();
        loop {
            let after = out.last().cloned().unwrap_or_default();
            let page = self.list(prefix, &after, 1000)?;
            if page.is_empty() {
                return Ok(out);
            }
            out.extend(page);
        }
    }

    /// The last key under `prefix`.
    fn last(&self, prefix: &str) -> io::Result<Option<String>> {
        Ok(self.list_all(prefix)?.pop())
    }
}

impl<S: ObjectStore + ?Sized> ObjectStore for std::sync::Arc<S> {
    fn put(&self, key: &str, data: &[u8]) -> io::Result<()> {
        (**self).put(key, data)
    }
    fn get_range(&self, key: &str, off: u64, len: usize) -> io::Result<Option<Vec<u8>>> {
        (**self).get_range(key, off, len)
    }
    fn list(&self, prefix: &str, start_after: &str, limit: usize) -> io::Result<Vec<String>> {
        (**self).list(prefix, start_after, limit)
    }
}

impl<S: ObjectStore + ?Sized> ObjectStore for &S {
    fn put(&self, key: &str, data: &[u8]) -> io::Result<()> {
        (**self).put(key, data)
    }
    fn get_range(&self, key: &str, off: u64, len: usize) -> io::Result<Option<Vec<u8>>> {
        (**self).get_range(key, off, len)
    }
    fn list(&self, prefix: &str, start_after: &str, limit: usize) -> io::Result<Vec<String>> {
        (**self).list(prefix, start_after, limit)
    }
}

impl<S: ObjectStore + ?Sized> ObjectStore for Box<S> {
    fn put(&self, key: &str, data: &[u8]) -> io::Result<()> {
        (**self).put(key, data)
    }
    fn get_range(&self, key: &str, off: u64, len: usize) -> io::Result<Option<Vec<u8>>> {
        (**self).get_range(key, off, len)
    }
    fn list(&self, prefix: &str, start_after: &str, limit: usize) -> io::Result<Vec<String>> {
        (**self).list(prefix, start_after, limit)
    }
}

/// An object store in memory, for tests: it can fail on request and counts
/// what is asked of it.
#[derive(Default)]
pub struct MemStore {
    objects: Mutex<BTreeMap<String, Vec<u8>>>,
    /// Puts still allowed before every put fails (`u64::MAX`: no limit).
    puts_left: AtomicU64,
    unreachable: std::sync::atomic::AtomicBool,
    pub puts: AtomicU64,
    pub gets: AtomicU64,
    pub get_bytes: AtomicU64,
}

impl MemStore {
    pub fn new() -> Self {
        MemStore { puts_left: AtomicU64::new(u64::MAX), ..Default::default() }
    }

    /// Let `n` more puts succeed, then fail them all (the uploader was
    /// killed, or the link went down).
    pub fn fail_puts_after(&self, n: u64) {
        self.puts_left.store(n, Ordering::SeqCst);
    }

    /// Every request fails while this is set.
    pub fn set_unreachable(&self, yes: bool) {
        self.unreachable.store(yes, Ordering::SeqCst);
    }

    pub fn snapshot(&self) -> BTreeMap<String, Vec<u8>> {
        self.objects.lock().unwrap().clone()
    }

    pub fn len(&self) -> usize {
        self.objects.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn check(&self) -> io::Result<()> {
        if self.unreachable.load(Ordering::SeqCst) {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "object store unreachable"));
        }
        Ok(())
    }
}

impl ObjectStore for MemStore {
    fn put(&self, key: &str, data: &[u8]) -> io::Result<()> {
        self.check()?;
        let left = self.puts_left.load(Ordering::SeqCst);
        if left == 0 {
            return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "put failed"));
        }
        if left != u64::MAX {
            self.puts_left.store(left - 1, Ordering::SeqCst);
        }
        self.puts.fetch_add(1, Ordering::Relaxed);
        let mut o = self.objects.lock().unwrap();
        if let Some(old) = o.get(key) {
            // The contract every caller relies on.
            assert!(old == data, "object {key} overwritten with different bytes");
        }
        o.insert(key.to_string(), data.to_vec());
        Ok(())
    }

    fn get_range(&self, key: &str, off: u64, len: usize) -> io::Result<Option<Vec<u8>>> {
        self.check()?;
        self.gets.fetch_add(1, Ordering::Relaxed);
        let o = self.objects.lock().unwrap();
        Ok(o.get(key).map(|d| {
            let a = (off as usize).min(d.len());
            let b = a.saturating_add(len).min(d.len());
            self.get_bytes.fetch_add((b - a) as u64, Ordering::Relaxed);
            d[a..b].to_vec()
        }))
    }

    fn list(&self, prefix: &str, start_after: &str, limit: usize) -> io::Result<Vec<String>> {
        self.check()?;
        let o = self.objects.lock().unwrap();
        let from = if start_after > prefix { Bound::Excluded(start_after) } else { Bound::Included(prefix) };
        let keys = o.range::<str, _>((from, Bound::Unbounded));
        Ok(keys.map(|(k, _)| k).take_while(|k| k.starts_with(prefix)).take(limit).cloned().collect())
    }
}

/// Objects as files under a directory: a local mirror, or a bucket mounted
/// as a file system.
pub struct DirStore {
    root: PathBuf,
}

impl DirStore {
    pub fn new(root: impl AsRef<Path>) -> io::Result<Self> {
        std::fs::create_dir_all(root.as_ref())?;
        Ok(DirStore { root: root.as_ref().to_path_buf() })
    }

    fn path(&self, key: &str) -> io::Result<PathBuf> {
        if key.split('/').any(|c| c.is_empty() || c == "." || c == "..") {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad object key"));
        }
        Ok(self.root.join(key))
    }
}

impl ObjectStore for DirStore {
    fn put(&self, key: &str, data: &[u8]) -> io::Result<()> {
        let path = self.path(key)?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Whole or absent: a reader never sees part of an object.
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        std::fs::write(&tmp, data)?;
        std::fs::rename(&tmp, &path)
    }

    fn get_range(&self, key: &str, off: u64, len: usize) -> io::Result<Option<Vec<u8>>> {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = match std::fs::File::open(self.path(key)?) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        f.seek(SeekFrom::Start(off))?;
        let mut out = Vec::new();
        f.take(len as u64).read_to_end(&mut out)?;
        Ok(Some(out))
    }

    fn list(&self, prefix: &str, start_after: &str, limit: usize) -> io::Result<Vec<String>> {
        // Keys are few directory levels deep: walk the directory the prefix names.
        let dir = match prefix.rfind('/') {
            Some(i) => &prefix[..i],
            None => "",
        };
        let mut keys = Vec::new();
        let mut stack = vec![dir.to_string()];
        while let Some(d) = stack.pop() {
            let entries = match std::fs::read_dir(self.root.join(&d)) {
                Ok(e) => e,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            for e in entries {
                let e = e?;
                let name = e.file_name().to_string_lossy().into_owned();
                let key = if d.is_empty() { name } else { format!("{d}/{name}") };
                if e.file_type()?.is_dir() {
                    stack.push(key);
                } else if key.starts_with(prefix) && key.as_str() > start_after && !key.contains(".tmp") {
                    keys.push(key);
                }
            }
        }
        keys.sort();
        keys.truncate(limit);
        Ok(keys)
    }
}
