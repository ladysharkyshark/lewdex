//! The ID store: which [`MediaId`] each library file has, for which version
//! of the file (its [`Stamp`]), and the reverse map from an ID to its paths.
//!
//! Kept in memory and written to `CACHE_DIR/ids.bin` by [`IdStore::flush`]
//! (temp file, `fsync`, atomic rename). The format is binary (#37), all
//! integers little-endian:
//!
//! ```text
//! magic   "PVIDS\0\0\0"
//! version u32
//! count   u64
//! count × { rel_len u32, rel (UTF-8), mtime_ns i64, size u64, id [u8; 16] }
//! check   u64   XXH3-64 of everything before it
//! ```
//!
//! A file that is missing, from another version, or fails its check is
//! ignored with a warning: everything in it can be hashed again.
//!
//! Records of files that disappear are kept for a while, by stamp only (see
//! [`IdStore::remove`]), so a rename or move, which keeps mtime and size, gets
//! its ID back without reading the file again.

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::{
        Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{generation::Generation, meta::model::Stamp};

use super::MediaId;

/// Name of the store inside `CACHE_DIR`.
pub const FILE_NAME: &str = "ids.bin";
const MAGIC: [u8; 8] = *b"PVIDS\0\0\0";
/// Bump when the layout or what an ID is computed over changes; an older
/// store is then dropped and everything is hashed again.
const VERSION: u32 = 1;
/// How long the ID of a vanished file is kept for a file with the same stamp.
pub const RENAME_GRACE: Duration = Duration::from_secs(2 * 60 * 60);

#[derive(Default)]
struct Maps {
    by_rel: HashMap<String, (Stamp, MediaId)>,
    by_id: HashMap<MediaId, BTreeSet<String>>,
    /// Vanished files: stamp → ID, and when they vanished.
    gone: HashMap<Stamp, (MediaId, Instant)>,
    /// `gone`'s keys, oldest first, so expiry is cheap.
    gone_order: VecDeque<(Instant, Stamp)>,
}

impl Maps {
    fn insert(&mut self, rel: &str, stamp: Stamp, id: MediaId) {
        if let Some((_, old)) = self.by_rel.insert(rel.to_owned(), (stamp, id)) {
            self.unlink(old, rel);
        }
        self.by_id.entry(id).or_default().insert(rel.to_owned());
    }

    fn remove(&mut self, rel: &str) -> Option<(Stamp, MediaId)> {
        let (stamp, id) = self.by_rel.remove(rel)?;
        self.unlink(id, rel);
        Some((stamp, id))
    }

    /// Forgets `rel`, keeping its ID by stamp for [`RENAME_GRACE`].
    fn bury(&mut self, rel: &str, now: Instant) -> bool {
        let Some((stamp, id)) = self.remove(rel) else {
            return false;
        };
        self.gone.insert(stamp, (id, now));
        self.gone_order.push_back((now, stamp));
        while let Some(&(at, stamp)) = self.gone_order.front()
            && now.duration_since(at) >= RENAME_GRACE
        {
            self.gone_order.pop_front();
            if self.gone.get(&stamp).is_some_and(|(_, t)| *t == at) {
                self.gone.remove(&stamp);
            }
        }
        true
    }

    fn unlink(&mut self, id: MediaId, rel: &str) {
        if let Some(rels) = self.by_id.get_mut(&id) {
            rels.remove(rel);
            if rels.is_empty() {
                self.by_id.remove(&id);
            }
        }
    }
}

pub struct IdStore {
    path: PathBuf,
    maps: RwLock<Maps>,
    dirty: AtomicBool,
    /// Bumped whenever an ID is added, changed or forgotten.
    generation: Generation,
    flushing: Mutex<()>,
}

impl std::fmt::Debug for IdStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdStore")
            .field("path", &self.path)
            .field("files", &self.len())
            .finish_non_exhaustive()
    }
}

impl IdStore {
    /// Loads `cache_dir/ids.bin`, or starts empty.
    pub fn open(cache_dir: &Path) -> io::Result<IdStore> {
        fs::create_dir_all(cache_dir)?;
        let path = cache_dir.join(FILE_NAME);
        let mut maps = Maps::default();
        match fs::read(&path) {
            Ok(bytes) => match decode(&bytes) {
                Ok(records) => {
                    for (rel, stamp, id) in records {
                        maps.insert(&rel, stamp, id);
                    }
                    tracing::info!(files = maps.by_rel.len(), "media ID store loaded");
                }
                Err(why) => {
                    tracing::warn!(path = %path.display(), why, "ignoring the media ID store; files will be hashed again");
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok(IdStore {
            path,
            maps: RwLock::new(maps),
            dirty: AtomicBool::new(false),
            generation: Generation::default(),
            flushing: Mutex::new(()),
        })
    }

    pub fn len(&self) -> usize {
        self.read().by_rel.len()
    }

    /// Moves whenever an ID is added, changed or forgotten.
    pub fn generation(&self) -> u64 {
        self.generation.get()
    }

    /// The ID stored for `rel`, and the version of the file it is for.
    pub fn get(&self, rel: &str) -> Option<(Stamp, MediaId)> {
        self.read().by_rel.get(rel).copied()
    }

    /// The ID of `rel` if it was computed for the version `current`.
    pub fn id_of(&self, rel: &str, current: Option<Stamp>) -> Option<MediaId> {
        let (stamp, id) = self.get(rel)?;
        (Some(stamp) == current).then_some(id)
    }

    /// Every file with this ID, sorted. More than one only for duplicates.
    pub fn rels_of(&self, id: MediaId) -> Vec<String> {
        self.read()
            .by_id
            .get(&id)
            .map(|rels| rels.iter().cloned().collect())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub fn rels(&self) -> Vec<String> {
        self.read().by_rel.keys().cloned().collect()
    }

    /// Whether any library file has this ID now.
    pub fn contains_id(&self, id: MediaId) -> bool {
        self.read().by_id.contains_key(&id)
    }

    pub fn put(&self, rel: &str, stamp: Stamp, id: MediaId) {
        let mut maps = self.write();
        if maps.by_rel.get(rel) == Some(&(stamp, id)) {
            return;
        }
        maps.insert(rel, stamp, id);
        drop(maps);
        self.changed();
    }

    /// Forgets `rel`, keeping its ID for [`RENAME_GRACE`] for [`Self::adopt`].
    pub fn remove(&self, rel: &str) {
        if self.write().bury(rel, Instant::now()) {
            self.changed();
        }
    }

    /// Keeps the records `keep` says yes to (the rest as in [`Self::remove`])
    /// and says how many went.
    pub fn retain(&self, mut keep: impl FnMut(&str) -> bool) -> usize {
        let mut maps = self.write();
        let doomed: Vec<String> = maps.by_rel.keys().filter(|r| !keep(r)).cloned().collect();
        let now = Instant::now();
        for rel in &doomed {
            maps.bury(rel, now);
        }
        drop(maps);
        if !doomed.is_empty() {
            self.changed();
        }
        doomed.len()
    }

    /// The ID of a file that vanished lately with exactly this stamp: the
    /// same file under a new name, unless something set an identical
    /// nanosecond mtime on a file of identical size on purpose.
    pub fn adopt(&self, stamp: Stamp) -> Option<MediaId> {
        let maps = self.read();
        let (id, at) = maps.gone.get(&stamp)?;
        (at.elapsed() < RENAME_GRACE).then_some(*id)
    }

    fn changed(&self) {
        self.dirty.store(true, Ordering::Release);
        self.generation.bump();
    }

    /// Writes the store if anything changed since the last flush; says how
    /// many bytes it wrote. Blocking.
    pub fn flush(&self) -> io::Result<Option<usize>> {
        let _one_at_a_time = self.flushing.lock().unwrap_or_else(|e| e.into_inner());
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return Ok(None);
        }
        let bytes = {
            let maps = self.read();
            let mut records: Vec<_> = maps.by_rel.iter().collect();
            records.sort_unstable_by(|a, b| a.0.cmp(b.0));
            encode(
                records
                    .into_iter()
                    .map(|(rel, &(stamp, id))| (rel.as_str(), stamp, id)),
            )
        };
        let result = write_atomic(&self.path, &bytes).map(|()| Some(bytes.len()));
        if result.is_err() {
            self.dirty.store(true, Ordering::Release);
        }
        result
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Maps> {
        self.maps.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Maps> {
        self.maps.write().unwrap_or_else(|e| e.into_inner())
    }
}

fn encode<'a>(records: impl ExactSizeIterator<Item = (&'a str, Stamp, MediaId)>) -> Vec<u8> {
    let mut out = Vec::with_capacity(32 + records.len() * 96);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&(records.len() as u64).to_le_bytes());
    for (rel, stamp, id) in records {
        // A path is far below 4 GiB; the cast can't truncate in practice,
        // and decode would reject the file if it did.
        out.extend_from_slice(&u32::try_from(rel.len()).unwrap_or(u32::MAX).to_le_bytes());
        out.extend_from_slice(rel.as_bytes());
        out.extend_from_slice(&stamp.mtime_ns.to_le_bytes());
        out.extend_from_slice(&stamp.size.to_le_bytes());
        out.extend_from_slice(&id.0);
    }
    let check = xxhash_rust::xxh3::xxh3_64(&out);
    out.extend_from_slice(&check.to_le_bytes());
    out
}

fn decode(bytes: &[u8]) -> Result<Vec<(String, Stamp, MediaId)>, &'static str> {
    let (body, check) = bytes.split_last_chunk::<8>().ok_or("truncated")?;
    if xxhash_rust::xxh3::xxh3_64(body) != u64::from_le_bytes(*check) {
        return Err("checksum mismatch");
    }
    let mut r = Reader(body);
    if r.take::<8>()? != MAGIC {
        return Err("not a media ID store");
    }
    if u32::from_le_bytes(r.take()?) != VERSION {
        return Err("another version");
    }
    let count = u64::from_le_bytes(r.take()?);
    // Each record is at least 36 bytes, so a bad count can't allocate much.
    let mut out = Vec::with_capacity(usize::try_from(count).unwrap_or(0).min(body.len() / 36));
    for _ in 0..count {
        let len = u32::from_le_bytes(r.take()?) as usize;
        let rel = std::str::from_utf8(r.slice(len)?)
            .map_err(|_| "path is not UTF-8")?
            .to_owned();
        let stamp = Stamp {
            mtime_ns: i64::from_le_bytes(r.take()?),
            size: u64::from_le_bytes(r.take()?),
        };
        out.push((rel, stamp, MediaId(r.take()?)));
    }
    if !r.0.is_empty() {
        return Err("trailing bytes");
    }
    Ok(out)
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn slice(&mut self, n: usize) -> Result<&'a [u8], &'static str> {
        let (head, rest) = self.0.split_at_checked(n).ok_or("truncated")?;
        self.0 = rest;
        Ok(head)
    }

    fn take<const N: usize>(&mut self) -> Result<[u8; N], &'static str> {
        let (head, rest) = self.0.split_first_chunk::<N>().ok_or("truncated")?;
        self.0 = rest;
        Ok(*head)
    }
}

/// Temp file in the same directory, `fsync`, rename over `dst`, `fsync` the
/// directory.
fn write_atomic(dst: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = dst.with_extension(format!("bin.{}.tmp", std::process::id()));
    let result = (|| {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, dst)?;
        if let Some(dir) = dst.parent()
            && let Ok(d) = fs::File::open(dir)
        {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::scratch;

    fn st(mtime_ns: i64, size: u64) -> Stamp {
        Stamp { mtime_ns, size }
    }

    fn id(n: u8) -> MediaId {
        MediaId([n; 16])
    }

    #[test]
    fn round_trips_through_the_file() {
        let dir = scratch();
        let s = IdStore::open(dir.path()).unwrap();
        s.put("pro/a.mp4", st(1, 10), id(1));
        s.put("pro/ü/b.mkv", st(-5, 20), id(2));
        s.put("amateur/c.jpg", st(3, 30), id(1));
        assert_eq!(s.flush().unwrap().map(|n| n > 0), Some(true));
        assert_eq!(s.flush().unwrap(), None, "nothing changed since");

        let t = IdStore::open(dir.path()).unwrap();
        assert_eq!(t.len(), 3);
        assert_eq!(t.get("pro/ü/b.mkv"), Some((st(-5, 20), id(2))));
        assert_eq!(t.rels_of(id(1)), ["amateur/c.jpg", "pro/a.mp4"]);
    }

    #[test]
    fn a_damaged_or_foreign_file_is_ignored() {
        let dir = scratch();
        let s = IdStore::open(dir.path()).unwrap();
        s.put("a.mp4", st(1, 1), id(1));
        s.flush().unwrap();
        let path = dir.path().join(FILE_NAME);
        let good = fs::read(&path).unwrap();

        let mut flipped = good.clone();
        flipped[20] ^= 1;
        let mut wrong_version = good.clone();
        wrong_version[8] = 9;
        for bad in [
            flipped,
            wrong_version,
            good[..good.len() - 1].to_vec(),
            b"{\"json\": true}".to_vec(),
            Vec::new(),
        ] {
            fs::write(&path, &bad).unwrap();
            assert_eq!(IdStore::open(dir.path()).unwrap().len(), 0);
        }
    }

    #[test]
    fn the_layout_is_pinned() {
        let bytes = encode([("a", st(1, 2), id(7))].into_iter());
        let mut want = b"PVIDS\0\0\0".to_vec();
        want.extend_from_slice(&1u32.to_le_bytes());
        want.extend_from_slice(&1u64.to_le_bytes());
        want.extend_from_slice(&1u32.to_le_bytes());
        want.push(b'a');
        want.extend_from_slice(&1i64.to_le_bytes());
        want.extend_from_slice(&2u64.to_le_bytes());
        want.extend_from_slice(&[7; 16]);
        assert_eq!(&bytes[..bytes.len() - 8], &want[..]);
        assert_eq!(decode(&bytes).unwrap(), [("a".to_owned(), st(1, 2), id(7))]);
    }

    #[test]
    fn a_vanished_file_lends_its_id_to_one_with_the_same_stamp() {
        let dir = scratch();
        let s = IdStore::open(dir.path()).unwrap();
        s.put("old/name.mp4", st(5, 50), id(3));
        s.put("other.mp4", st(6, 60), id(4));
        s.remove("old/name.mp4");
        assert_eq!(s.get("old/name.mp4"), None);
        assert!(s.rels_of(id(3)).is_empty());
        assert_eq!(s.adopt(st(5, 50)), Some(id(3)));
        assert_eq!(s.adopt(st(5, 51)), None, "different size");
        assert_eq!(s.retain(|r| r != "other.mp4"), 1);
        assert_eq!(s.adopt(st(6, 60)), Some(id(4)));
    }

    #[test]
    fn the_generation_moves_with_every_change_but_not_with_a_repeat() {
        let dir = scratch();
        let s = IdStore::open(dir.path()).unwrap();
        let mut last = s.generation();
        let mut moved = |s: &IdStore| {
            let now = s.generation();
            let moved = now != last;
            last = now;
            moved
        };
        s.put("a.mp4", st(1, 1), id(1));
        assert!(moved(&s));
        s.put("a.mp4", st(1, 1), id(1));
        assert!(!moved(&s), "the same record again");
        s.put("a.mp4", st(2, 1), id(2));
        assert!(moved(&s), "a new ID at the same count");
        s.remove("a.mp4");
        assert!(moved(&s));
        s.put("b.mp4", st(3, 1), id(3));
        moved(&s);
        assert_eq!(s.retain(|_| false), 1);
        assert!(moved(&s));
    }

    #[test]
    fn a_new_id_replaces_the_old_in_the_reverse_map() {
        let dir = scratch();
        let s = IdStore::open(dir.path()).unwrap();
        s.put("a.mp4", st(1, 1), id(1));
        s.put("a.mp4", st(2, 1), id(2));
        assert!(s.rels_of(id(1)).is_empty());
        assert_eq!(s.rels_of(id(2)), ["a.mp4"]);
        assert_eq!(s.id_of("a.mp4", Some(st(2, 1))), Some(id(2)));
        assert_eq!(s.id_of("a.mp4", Some(st(1, 1))), None, "stale version");
        assert_eq!(s.id_of("a.mp4", None), None);
    }
}
