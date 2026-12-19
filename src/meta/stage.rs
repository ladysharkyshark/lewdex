//! Staging an edit: getting a private, writable copy of a file next to it.
//!
//! The write path never touches the original. It asks the `Stager` for a copy,
//! patches that copy and renames it over the original when it is verified.
//!
//! * On copy-on-write filesystems (btrfs, XFS with reflinks, bcachefs, ZFS with
//!   block cloning) the copy is a **reflink**: an instant clone that shares every
//!   block with the original. Patching the clone then only allocates new blocks
//!   for the bytes that really change, so a metadata edit costs a few KiB of
//!   writes instead of the size of the file.
//! * Everywhere else it is an ordinary copy, preceded by a free-space check so a
//!   full disk is reported as such instead of failing half way through.
//!
//! `patch` is the other half: it writes only the blocks that differ, so a patch
//! that rewrites bytes with identical contents costs nothing. `execute` puts the
//! two together for a `tagpatch::Plan`.

use std::{
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
};

use tagpatch::Plan;

use super::MetaError;

/// Headroom required on top of what is about to be written.
const MARGIN: u64 = 16 << 20;

/// Granularity of [`patch`]. Copy-on-write filesystems allocate in units of this
/// size or larger, so skipping unchanged 4 KiB windows is what saves writes.
pub const PATCH_BLOCK: u64 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Staged {
    /// A reflink: shares all blocks with the original.
    Cloned,
    /// A full copy of the bytes.
    Copied,
}

#[derive(Debug, Clone, Copy)]
pub struct Stager {
    reflink: bool,
}

impl Default for Stager {
    fn default() -> Self {
        Self::new()
    }
}

impl Stager {
    /// Tries a reflink first and falls back to a copy.
    pub const fn new() -> Self {
        Self { reflink: true }
    }

    /// Never reflinks. For filesystems where cloning misbehaves, and for testing the fallback.
    pub const fn copy_only() -> Self {
        Self { reflink: false }
    }

    /// Creates `dst` (which must not exist) as a copy of `src`, with `src`'s permissions.
    pub fn stage_copy(&self, src: &Path, dst: &Path) -> Result<Staged, MetaError> {
        if self.reflink {
            match reflink_copy::reflink(src, dst) {
                Ok(()) => {
                    tracing::debug!(?src, "staged with a reflink");
                    return Ok(Staged::Cloned);
                }
                // Not a copy-on-write filesystem, or src and dst are on different
                // ones. `reflink` removes a half-created dst itself.
                Err(e) => tracing::debug!(?src, error = %e, "reflink not available, copying"),
            }
        }
        self.ensure_space_like(src, dst)?;
        copy_new(src, dst)?;
        tracing::debug!(?src, "staged with a full copy");
        Ok(Staged::Copied)
    }

    /// Fails with `NoSpace` unless the filesystem holding `dst` has room for
    /// `needed` more bytes (plus a margin).
    pub fn ensure_space(&self, dst: &Path, needed: u64) -> Result<(), MetaError> {
        let dir = dst
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let Ok(st) = rustix::fs::statvfs(dir) else {
            return Ok(()); // cannot tell: let the write itself report ENOSPC
        };
        let avail = st.f_bavail.saturating_mul(st.f_frsize);
        let want = needed.saturating_add(MARGIN);
        if avail < want {
            return Err(MetaError::NoSpace(format!(
                "{} MiB free, {} MiB needed",
                avail >> 20,
                want >> 20
            )));
        }
        Ok(())
    }

    /// Writes the output of `plan` (made from `src`) to `dst`, which must not
    /// exist yet. A plan that keeps every source byte at its offset is applied
    /// as a patch of a staged copy; any other plan is streamed into a new file.
    pub fn execute(&self, plan: &Plan, src: &Path, dst: &Path) -> Result<(), MetaError> {
        let mut r = fs::File::open(src)?;
        self.execute_from(plan, &mut r, src, dst)
    }

    /// Like [`execute`](Self::execute), using the already-open source for plans
    /// that stream the source into a new file.
    pub fn execute_from(
        &self,
        plan: &Plan,
        src: &mut fs::File,
        src_path: &Path,
        dst: &Path,
    ) -> Result<(), MetaError> {
        if plan.is_in_place() {
            self.stage_copy(src_path, dst)?;
            let mut w = fs::OpenOptions::new().read(true).write(true).open(dst)?;
            // The copy must be the file the plan was made from.
            if w.metadata()?.len() != plan.source_len() {
                return Err(MetaError::Conflict);
            }
            for (offset, bytes) in plan.patches() {
                patch(&mut w, offset, bytes)?;
            }
            if plan.len() != plan.source_len() {
                w.set_len(plan.len())?;
            }
            return Ok(());
        }
        self.ensure_space(dst, plan.len())?;
        let mut w = io::BufWriter::with_capacity(1 << 20, fs::File::create_new(dst)?);
        plan.write_to(src, &mut w)?;
        w.flush()?;
        Ok(())
    }

    /// `ensure_space` for a write that produces about as many bytes as `src` has.
    pub fn ensure_space_like(&self, src: &Path, dst: &Path) -> Result<(), MetaError> {
        self.ensure_space(dst, fs::metadata(src)?.len())
    }
}

/// Copies `src` to a new file `dst` with `src`'s permissions. Unlike
/// `fs::copy`, never opens an existing `dst`: a file (or a symlink) planted at
/// that name is an error, not something to write through. A half-written `dst`
/// is removed.
fn copy_new(src: &Path, dst: &Path) -> io::Result<()> {
    let mut r = fs::File::open(src)?;
    let perms = r.metadata()?.permissions();
    let mut w = fs::File::create_new(dst)?;
    let done = io::copy(&mut r, &mut w).and_then(|_| w.set_permissions(perms));
    if done.is_err() {
        drop(w);
        let _ = fs::remove_file(dst);
    }
    done
}

/// Writes `bytes` at `offset`, skipping every [`PATCH_BLOCK`]-aligned window that
/// already holds exactly those bytes. Returns the number of bytes written.
pub fn patch(f: &mut fs::File, offset: u64, bytes: &[u8]) -> io::Result<u64> {
    let end = offset + bytes.len() as u64;
    let mut written = 0u64;
    let mut pos = offset;
    let mut cur = vec![0u8; PATCH_BLOCK as usize];
    while pos < end {
        let stop = ((pos / PATCH_BLOCK + 1) * PATCH_BLOCK).min(end);
        let new = &bytes[(pos - offset) as usize..(stop - offset) as usize];
        f.seek(SeekFrom::Start(pos))?;
        let got = read_full(f, &mut cur[..new.len()])?;
        if got != new.len() || cur[..got] != *new {
            f.seek(SeekFrom::Start(pos))?;
            f.write_all(new)?;
            written += new.len() as u64;
        }
        pos = stop;
    }
    Ok(written)
}

fn read_full(f: &mut fs::File, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_copy_copies_bytes_and_permissions_whatever_the_filesystem() {
        let tmp = crate::testutil::scratch();
        let d = tmp.path();
        let src = d.join("a.bin");
        fs::write(&src, b"hello").unwrap();
        for (i, st) in [Stager::new(), Stager::copy_only()].into_iter().enumerate() {
            let dst = d.join(format!("b{i}.bin"));
            let how = st.stage_copy(&src, &dst).unwrap();
            assert_eq!(fs::read(&dst).unwrap(), b"hello");
            assert_eq!(
                fs::metadata(&dst).unwrap().permissions(),
                fs::metadata(&src).unwrap().permissions()
            );
            if !st.reflink {
                assert_eq!(how, Staged::Copied);
            }
        }
    }

    #[test]
    fn staging_over_an_existing_file_is_an_error_not_an_overwrite() {
        let tmp = crate::testutil::scratch();
        let d = tmp.path();
        let (src, dst) = (d.join("a"), d.join("b"));
        fs::write(&src, b"a").unwrap();
        fs::write(&dst, b"b").unwrap();
        // Neither the reflink path nor the copy path may write into an existing
        // file, or through a symlink planted at the destination name.
        for st in [Stager::new(), Stager::copy_only()] {
            assert!(st.stage_copy(&src, &dst).is_err());
            assert_eq!(fs::read(&src).unwrap(), b"a");
            assert_eq!(fs::read(&dst).unwrap(), b"b");
        }
        let victim = d.join("victim");
        fs::write(&victim, b"v").unwrap();
        let link = d.join("link");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        for st in [Stager::new(), Stager::copy_only()] {
            assert!(st.stage_copy(&src, &link).is_err());
            assert_eq!(fs::read(&victim).unwrap(), b"v");
        }
    }

    #[test]
    fn space_check_refuses_absurd_sizes_and_accepts_small_ones() {
        let tmp = crate::testutil::scratch();
        let d = tmp.path();
        let f = d.join("x");
        assert!(Stager::new().ensure_space(&f, 1024).is_ok());
        assert!(matches!(
            Stager::new().ensure_space(&f, u64::MAX / 2),
            Err(MetaError::NoSpace(_))
        ));
    }

    #[test]
    fn patch_writes_only_the_windows_that_differ() {
        let tmp = crate::testutil::scratch();
        let d = tmp.path();
        let p = d.join("f");
        let orig: Vec<u8> = (0..5 * PATCH_BLOCK as usize)
            .map(|i| (i % 251) as u8)
            .collect();
        fs::write(&p, &orig).unwrap();
        let mut f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&p)
            .unwrap();

        // identical bytes: nothing written
        assert_eq!(patch(&mut f, 100, &orig[100..3 * 4096]).unwrap(), 0);
        // one changed byte in the middle window: one window written
        let mut changed = orig.clone();
        changed[4096 + 5] ^= 0xff;
        assert_eq!(patch(&mut f, 0, &changed).unwrap(), PATCH_BLOCK);
        assert_eq!(fs::read(&p).unwrap(), changed);
        // appending past the end writes the new bytes
        assert_eq!(patch(&mut f, changed.len() as u64, b"tail").unwrap(), 4);
        assert_eq!(&fs::read(&p).unwrap()[changed.len()..], b"tail");
    }

    fn piece(start: u64, len: u64) -> tagpatch::Piece {
        tagpatch::Piece::Src { start, len }
    }

    fn bytes(b: &[u8]) -> tagpatch::Piece {
        tagpatch::Piece::Bytes(b.to_vec())
    }

    #[test]
    fn execute_patches_in_place_and_streams_everything_else() {
        let tmp = crate::testutil::scratch();
        let d = tmp.path();
        let src = d.join("src");
        let orig: Vec<u8> = (0..3 * PATCH_BLOCK as usize)
            .map(|i| (i % 249) as u8)
            .collect();
        fs::write(&src, &orig).unwrap();
        let n = orig.len() as u64;
        let cases: Vec<(Vec<tagpatch::Piece>, bool)> = vec![
            // overwrite in the middle
            (
                vec![piece(0, 5000), bytes(b"XYZ"), piece(5003, n - 5003)],
                true,
            ),
            // grow at the end
            (vec![piece(0, n), bytes(b"tail")], true),
            // shrink at the end
            (vec![piece(0, n - 100)], true),
            // insert: everything behind moves
            (vec![piece(0, 10), bytes(b"ins"), piece(10, n - 10)], false),
            // drop a range
            (vec![piece(0, 10), piece(20, n - 20)], false),
        ];
        for (i, (pieces, in_place)) in cases.into_iter().enumerate() {
            let plan = Plan::new(pieces, n).unwrap();
            assert_eq!(plan.is_in_place(), in_place, "case {i}");
            let mut want = Vec::new();
            plan.write_to(&mut io::Cursor::new(&orig), &mut want)
                .unwrap();
            for st in [Stager::new(), Stager::copy_only()] {
                let dst = d.join(format!("out{i}-{}", st.reflink));
                st.execute(&plan, &src, &dst).unwrap();
                assert_eq!(fs::read(&dst).unwrap(), want, "case {i}");
            }
        }
        assert_eq!(fs::read(&src).unwrap(), orig, "the source is never written");
    }

    #[test]
    fn execute_refuses_a_source_that_changed_since_planning() {
        let tmp = crate::testutil::scratch();
        let d = tmp.path();
        let src = d.join("src");
        fs::write(&src, vec![7u8; 1000]).unwrap();
        let in_place = Plan::new(vec![piece(0, 10), bytes(b"ab"), piece(12, 988)], 1000).unwrap();
        let moved = Plan::new(vec![bytes(b"ab"), piece(0, 1000)], 1000).unwrap();
        fs::write(&src, vec![7u8; 999]).unwrap();
        assert!(matches!(
            Stager::copy_only().execute(&in_place, &src, &d.join("a")),
            Err(MetaError::Conflict)
        ));
        assert!(
            Stager::copy_only()
                .execute(&moved, &src, &d.join("b"))
                .is_err()
        );
    }

    #[test]
    fn execute_never_overwrites_an_existing_destination() {
        let tmp = crate::testutil::scratch();
        let d = tmp.path();
        let (src, dst) = (d.join("src"), d.join("dst"));
        fs::write(&src, b"0123456789").unwrap();
        fs::write(&dst, b"keep").unwrap();
        let moved = Plan::new(vec![bytes(b"x"), piece(0, 10)], 10).unwrap();
        let in_place = Plan::new(vec![bytes(b"x"), piece(1, 9)], 10).unwrap();
        for plan in [&moved, &in_place] {
            for st in [Stager::new(), Stager::copy_only()] {
                assert!(st.execute(plan, &src, &dst).is_err());
                assert_eq!(fs::read(&dst).unwrap(), b"keep");
            }
        }
    }
}
