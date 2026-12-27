//! The file table: the only copy of per-file data. Everything else (folder
//! nodes, the search index) refers to files by [`FileId`].
//!
//! Ids are stable for as long as a file keeps its path: a rescan that finds
//! the same `rel` again updates the record in place. A removed id is retired
//! and only handed out again once every id-holding subscriber of the
//! [`ChangeFeed`](super::feed::ChangeFeed) has acknowledged the `Removed`
//! event, so a stale posting can never point at a different file.

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::Duration,
};

use crate::{
    library::{FileEntry, Kind},
    mediaid::MediaId,
    meta::model::Stamp,
    text::SortKey,
};

/// Index of a record in the [`FileTable`].
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct FileId(pub u32);

impl FileId {
    fn slot(self) -> usize {
        usize::try_from(self.0).expect("u32 fits in usize")
    }
}

pub use crate::meta::records::MetaState;

#[derive(Clone, Debug)]
pub struct FileRecord {
    /// Path relative to the media root, `/`-separated.
    pub rel: Arc<str>,
    pub kind: Kind,
    pub size: u64,
    /// mtime and size when the index last saw the file; `None` if the
    /// filesystem gives no usable mtime.
    pub stamp: Option<Stamp>,
    /// When the app first saw the file, in nanoseconds since the Unix epoch.
    /// Seeded by the index's [`AddedSource`](super::AddedSource); the metadata
    /// store may replace it with the value it persisted.
    pub added: i64,
    /// Collation key of the file name.
    pub name_key: SortKey,
    /// Collation key of the title, when the metadata has a non-blank one.
    /// Kept in step with `meta` by the catalogue.
    pub title_key: Option<SortKey>,
    /// A video's still image beside it, if the scanner found one.
    pub still: Option<super::Sidecar>,
    pub meta: MetaState,
    /// The content ID the hashing pass found, with the version of the file
    /// it is for; see [`Self::content_id`].
    pub content: Option<(Stamp, MediaId)>,
}

impl FileRecord {
    /// What the name sort orders by: the title's key, else the file name's.
    pub fn display_key(&self) -> &SortKey {
        self.title_key.as_ref().unwrap_or(&self.name_key)
    }

    /// The title key `meta` calls for.
    pub fn title_key_of(meta: &MetaState) -> Option<SortKey> {
        meta.snapshot()?.metadata.display_title().map(SortKey::new)
    }

    /// The content ID of the file as the catalogue knows it now: `None`
    /// until the hashing pass has caught up with its current version.
    pub fn content_id(&self) -> Option<MediaId> {
        let (stamp, id) = self.content?;
        (Some(stamp) == self.stamp).then_some(id)
    }

    pub fn name(&self) -> &str {
        self.rel.rsplit('/').next().unwrap_or(&self.rel)
    }

    /// The folder holding the file (`""` for the media root).
    pub fn parent(&self) -> &str {
        self.rel.rsplit_once('/').map_or("", |(p, _)| p)
    }

    /// Release date from the embedded metadata (`YYYY`, `YYYY-MM` or
    /// `YYYY-MM-DD`), if it is known and not empty.
    pub fn released(&self) -> Option<&str> {
        self.meta
            .snapshot()?
            .metadata
            .date
            .as_deref()
            .filter(|d| !d.is_empty())
    }

    /// Width and height as the file shows, once the metadata pass has read
    /// it ([`FileEntry::shape`]).
    pub fn shape(&self) -> Option<(u32, u32)> {
        let info = &self.meta.snapshot()?.info;
        Some((info.width?, info.height?)).filter(|&(w, h)| w > 0 && h > 0)
    }

    /// How long it plays, once the metadata pass has read it.
    pub fn duration(&self) -> Option<Duration> {
        Duration::try_from_secs_f64(self.meta.snapshot()?.info.duration_secs?).ok()
    }

    /// An owned summary, for callers outside the index lock.
    pub fn entry(&self) -> FileEntry {
        FileEntry {
            name: self.name().to_owned(),
            title: self
                .meta
                .snapshot()
                .and_then(|s| s.metadata.display_title())
                .map(str::to_owned),
            rel: self.rel.to_string(),
            kind: self.kind,
            size: self.size,
            stamp: self.stamp,
            shape: self.shape(),
            content: self.content_id(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct FileTable {
    slots: Vec<Option<FileRecord>>,
    by_rel: HashMap<Arc<str>, FileId>,
    /// Ids that can be reused right away.
    free: Vec<FileId>,
    /// Removed ids with the feed generation that announced their removal.
    retired: VecDeque<(u64, FileId)>,
}

impl FileTable {
    pub fn get(&self, id: FileId) -> Option<&FileRecord> {
        self.slots.get(id.slot())?.as_ref()
    }

    pub fn id_of(&self, rel: &str) -> Option<FileId> {
        self.by_rel.get(rel).copied()
    }

    /// Number of live records.
    pub fn len(&self) -> usize {
        self.by_rel.len()
    }

    /// Every live record, in id order.
    pub fn iter(&self) -> impl Iterator<Item = (FileId, &FileRecord)> {
        self.slots.iter().enumerate().filter_map(|(i, r)| {
            Some((
                FileId(u32::try_from(i).expect("ids fit in u32")),
                r.as_ref()?,
            ))
        })
    }

    pub(super) fn get_mut(&mut self, id: FileId) -> Option<&mut FileRecord> {
        self.slots.get_mut(id.slot())?.as_mut()
    }

    /// Stores a record for a path the table doesn't hold yet.
    pub(super) fn insert(&mut self, record: FileRecord) -> FileId {
        debug_assert!(!self.by_rel.contains_key(&record.rel));
        let rel = Arc::clone(&record.rel);
        let id = if let Some(id) = self.free.pop() {
            self.slots[id.slot()] = Some(record);
            id
        } else {
            let id = FileId(u32::try_from(self.slots.len()).expect("fewer than 2^32 files"));
            self.slots.push(Some(record));
            id
        };
        self.by_rel.insert(rel, id);
        id
    }

    /// Removes a record. Its id is retired until `generation` is acknowledged
    /// (see [`FileTable::reclaim`]).
    pub(super) fn remove(&mut self, id: FileId, generation: u64) -> Option<FileRecord> {
        let record = self.slots.get_mut(id.slot())?.take()?;
        self.by_rel.remove(&record.rel);
        self.retired.push_back((generation, id));
        Some(record)
    }

    /// Makes ids retired at or before `acked` reusable.
    pub(super) fn reclaim(&mut self, acked: u64) {
        while let Some(&(generation, id)) = self.retired.front() {
            if generation > acked {
                break;
            }
            self.retired.pop_front();
            self.free.push(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(rel: &str) -> FileRecord {
        FileRecord {
            rel: rel.into(),
            kind: Kind::Video,
            size: 1,
            stamp: None,
            added: 0,
            name_key: SortKey::new(rel),
            title_key: None,
            still: None,
            meta: MetaState::Pending,
            content: None,
        }
    }

    #[test]
    fn ids_are_reused_only_after_acknowledgement() {
        let mut t = FileTable::default();
        let a = t.insert(record("a.mp4"));
        assert_eq!(t.remove(a, 5).unwrap().rel.as_ref(), "a.mp4");
        assert!(t.get(a).is_none());
        assert!(t.id_of("a.mp4").is_none());
        t.reclaim(4);
        let b = t.insert(record("b.mp4"));
        assert_ne!(a, b, "retired id handed out before its removal was seen");
        t.reclaim(5);
        let c = t.insert(record("c.mp4"));
        assert_eq!(a, c);
        assert_eq!(t.len(), 2);
        assert_eq!(
            t.iter().map(|(_, r)| r.name()).collect::<Vec<_>>(),
            ["c.mp4", "b.mp4"]
        );
    }

    #[test]
    fn record_paths() {
        let r = record("pro/Studio/clip.mp4");
        assert_eq!(r.name(), "clip.mp4");
        assert_eq!(r.parent(), "pro/Studio");
        let r = record("top.mp4");
        assert_eq!(r.parent(), "");
        assert!(r.released().is_none());
    }
}
