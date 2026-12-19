//! A JSON document in a [`StateDir`], kept in memory and written on every
//! change.

use std::{fmt, io};

use parking_lot::{RwLock, RwLockReadGuard};
use serde::{Serialize, de::DeserializeOwned};

use crate::StateDir;

/// One JSON file of a [`StateDir`] and its parsed contents.
///
/// Reads are served from memory. [`JsonDoc::change`] changes a copy, writes
/// it, and only then makes it current, so a failed write changes nothing.
/// Changes are serialised: each one starts from the last.
pub struct JsonDoc<T> {
    dir: StateDir,
    name: &'static str,
    value: RwLock<T>,
}

impl<T> fmt::Debug for JsonDoc<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JsonDoc")
            .field("dir", &self.dir)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl<T: Serialize + DeserializeOwned + Clone + Default> JsonDoc<T> {
    /// Loads `name` from `dir`; with no file yet, `T::default()`. A file
    /// that doesn't parse is an [`io::ErrorKind::InvalidData`] error naming
    /// it, not an empty document, so damage is noticed.
    ///
    /// # Errors
    ///
    /// Reading the file fails, or it doesn't parse.
    pub fn open(dir: StateDir, name: &'static str) -> io::Result<JsonDoc<T>> {
        let value = match dir.read(name)? {
            Some(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}/{name}: {e}", dir.path().display()),
                )
            })?,
            None => T::default(),
        };
        Ok(JsonDoc {
            dir,
            name,
            value: RwLock::new(value),
        })
    }

    /// The current contents. Don't hold the guard across a change.
    pub fn read(&self) -> RwLockReadGuard<'_, T> {
        self.value.read()
    }

    /// Applies `f` to a copy of the contents, writes the copy, then makes it
    /// current. If `f` fails, or the write does, nothing changes. Blocking:
    /// it waits for the disk.
    ///
    /// # Errors
    ///
    /// `f`'s error, or the write's as `E`.
    pub fn change<R, E: From<io::Error>>(
        &self,
        f: impl FnOnce(&mut T) -> Result<R, E>,
    ) -> Result<R, E> {
        let mut value = self.value.write();
        let mut next = value.clone();
        let out = f(&mut next)?;
        let bytes = serde_json::to_vec_pretty(&next).map_err(io::Error::other)?;
        self.dir.write(self.name, &bytes).inspect_err(|e| {
            tracing::error!(file = self.name, error = %e, "cannot write the state file");
        })?;
        *value = next;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    type Doc = JsonDoc<BTreeMap<String, u32>>;

    fn dir() -> (tempfile::TempDir, StateDir) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::open(tmp.path()).unwrap();
        (tmp, dir)
    }

    #[test]
    fn changes_are_written_and_survive_a_reopen() {
        let (tmp, dir) = dir();
        let doc = Doc::open(dir.clone(), "doc.json").unwrap();
        assert!(doc.read().is_empty(), "no file yet");
        let n = doc
            .change(|m| {
                m.insert("a".into(), 1);
                Ok::<_, io::Error>(m.len())
            })
            .unwrap();
        assert_eq!(n, 1);
        drop(doc);
        drop(dir);
        let doc = Doc::open(StateDir::open(tmp.path()).unwrap(), "doc.json").unwrap();
        assert_eq!(doc.read().get("a"), Some(&1));
    }

    #[test]
    fn a_failed_change_changes_nothing() {
        let (_tmp, dir) = dir();
        let doc = Doc::open(dir, "doc.json").unwrap();
        let err = doc
            .change(|m| {
                m.insert("a".into(), 1);
                Err::<(), _>(io::Error::other("no"))
            })
            .unwrap_err();
        assert_eq!(err.to_string(), "no");
        assert!(doc.read().is_empty());
    }

    #[test]
    fn a_damaged_file_is_an_error_naming_it() {
        let (tmp, dir) = dir();
        std::fs::write(tmp.path().join("doc.json"), b"{not json").unwrap();
        let err = Doc::open(dir, "doc.json").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("doc.json"), "{err}");
    }
}
