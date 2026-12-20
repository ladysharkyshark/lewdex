//! The output of an edit, described before a single byte is written.

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
};

use crate::{Error, Result, add};

/// Granularity of [`Plan::patch_in_place`]. Copy-on-write filesystems
/// allocate in units of this size or larger, so skipping unchanged 4 KiB
/// windows is what keeps a reflinked copy sharing its blocks.
pub const PATCH_BLOCK: u64 = 4096;

/// A run of output bytes: either literal, or copied verbatim from the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    /// These bytes, as they are.
    Bytes(Vec<u8>),
    /// `len` bytes of the source, starting at offset `start`.
    Src {
        /// Offset of the first byte in the source.
        start: u64,
        /// Number of bytes.
        len: u64,
    },
}

impl Piece {
    /// Number of output bytes this piece stands for.
    pub fn len(&self) -> u64 {
        match self {
            Piece::Bytes(b) => b.len() as u64,
            Piece::Src { len, .. } => *len,
        }
    }
}

/// Total length of `p`; fails if it does not fit in a u64.
pub(crate) fn pieces_len(p: &[Piece]) -> Result<u64> {
    p.iter().try_fold(0u64, |acc, x| add(acc, x.len()))
}

/// Buffer size for streaming source ranges.
const COPY_BUF: u64 = 1 << 20;

/// Calls `f` on `len` bytes of `src` starting at `start`, in chunks of at most
/// [`COPY_BUF`] bytes.
pub(crate) fn for_each_chunk<R: Read + Seek + ?Sized>(
    src: &mut R,
    start: u64,
    len: u64,
    f: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    if len == 0 {
        return Ok(());
    }
    src.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; usize::try_from(COPY_BUF.min(len)).unwrap_or(1 << 20)];
    let mut left = len;
    while left > 0 {
        let n = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        // `n <= buf.len()`, so this always finds the slice.
        let chunk = buf
            .get_mut(..n)
            .ok_or_else(|| io::Error::other("chunk size"))?;
        src.read_exact(chunk)?;
        f(chunk)?;
        left = left.saturating_sub(n as u64);
    }
    Ok(())
}

/// The complete output of an edit, as literal bytes and ranges of the source.
///
/// See [Executing a plan](crate#executing-a-plan) for how to carry one out.
///
/// Built by [`mp4::plan`](crate::mp4::plan) and [`mkv::plan`](crate::mkv::plan).
/// Pieces are normalised on construction: empty pieces are dropped, and
/// neighbours that continue each other (literal bytes after literal bytes, a
/// source range that starts where the previous one ended) are merged, so a
/// Segment of thousands of Clusters is one source range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pieces: Vec<Piece>,
    src_len: u64,
}

impl Plan {
    /// A plan from `pieces`, where `src_len` is the length of the source the
    /// `Src` pieces refer to. The pieces are normalised as described on
    /// [`Plan`].
    ///
    /// The writers in this crate build their plans with this; it is public so
    /// that other code can describe outputs in the same form (and so tests can
    /// build plans by hand).
    ///
    /// ```
    /// use tagpatch::{Piece, Plan};
    ///
    /// let plan = Plan::new(
    ///     vec![
    ///         Piece::Src { start: 0, len: 4 },
    ///         Piece::Bytes(b"new".to_vec()),
    ///         Piece::Src { start: 7, len: 3 },
    ///     ],
    ///     10,
    /// )?;
    /// assert!(plan.is_in_place());
    /// assert_eq!(plan.patches().collect::<Vec<_>>(), [(4, &b"new"[..])]);
    ///
    /// let mut out = Vec::new();
    /// plan.write_to(&mut std::io::Cursor::new(b"0123456789"), &mut out)?;
    /// assert_eq!(out, b"0123new789");
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::InvalidEdit`] if a source range does not lie inside the
    /// source, or the output length does not fit in a `u64`.
    pub fn new(pieces: Vec<Piece>, src_len: u64) -> Result<Plan> {
        // From here on the output length fits in a u64, which is what lets
        // `len`, `is_in_place` and `patches` use plain (saturating) sums.
        let mut total = 0u64;
        for p in &pieces {
            if let Piece::Src { start, len } = p
                && start.checked_add(*len).is_none_or(|end| end > src_len)
            {
                return Err(Error::InvalidEdit(format!(
                    "source range {start}+{len} is outside a {src_len}-byte source"
                )));
            }
            total = total
                .checked_add(p.len())
                .ok_or_else(|| Error::InvalidEdit("output length overflows".into()))?;
        }
        let mut out: Vec<Piece> = Vec::with_capacity(pieces.len());
        for p in pieces.into_iter().filter(|p| p.len() > 0) {
            match (out.last_mut(), p) {
                (Some(Piece::Bytes(prev)), Piece::Bytes(b)) => prev.extend_from_slice(&b),
                // Both ranges were checked to lie inside the source above.
                (Some(Piece::Src { start, len }), Piece::Src { start: s, len: l })
                    if start.saturating_add(*len) == s =>
                {
                    *len = len.saturating_add(l);
                }
                (_, p) => out.push(p),
            }
        }
        Ok(Plan {
            pieces: out,
            src_len,
        })
    }

    /// The normalised pieces, in output order.
    pub fn pieces(&self) -> &[Piece] {
        &self.pieces
    }

    /// Length of the output.
    pub fn len(&self) -> u64 {
        // `new` checked that this sum fits.
        self.pieces
            .iter()
            .fold(0u64, |a, p| a.saturating_add(p.len()))
    }

    /// Length of the source the plan was made from.
    pub fn source_len(&self) -> u64 {
        self.src_len
    }

    /// Whether every source range lands at its own offset, so the output is the
    /// source with [`patches`](Self::patches) written over it, then truncated or
    /// extended to [`len`](Self::len).
    pub fn is_in_place(&self) -> bool {
        let mut at = 0u64;
        for p in &self.pieces {
            if let Piece::Src { start, .. } = p
                && *start != at
            {
                return false;
            }
            at = at.saturating_add(p.len());
        }
        true
    }

    /// Every literal piece with its offset in the output.
    ///
    /// For an in-place plan these are exactly the bytes that differ from the
    /// source (or lie past its end); for any other plan they are of little use
    /// on their own.
    pub fn patches(&self) -> impl Iterator<Item = (u64, &[u8])> {
        self.pieces
            .iter()
            .scan(0u64, |at, p| {
                let off = *at;
                *at = at.saturating_add(p.len());
                Some((off, p))
            })
            .filter_map(|(off, p)| match p {
                Piece::Bytes(b) => Some((off, b.as_slice())),
                Piece::Src { .. } => None,
            })
    }

    /// Applies an in-place plan to `file`: the source it was made from, or a
    /// copy of it, open for reading and writing. Returns the number of bytes
    /// written.
    ///
    /// Each of the [`patches`](Self::patches) is compared with what `file`
    /// holds, one [`PATCH_BLOCK`]-aligned window at a time, and only windows
    /// that differ are written; then `file` is truncated or extended to
    /// [`len`](Self::len). `file` is not synced. This is not atomic: see
    /// [Executing a plan](crate#executing-a-plan).
    ///
    /// # Errors
    ///
    /// [`Error::NotInPlace`](crate::Error::NotInPlace) unless
    /// [`is_in_place`](Self::is_in_place) holds,
    /// [`Error::SourceChanged`](crate::Error::SourceChanged) if the length of
    /// `file` is not [`source_len`](Self::source_len) (nothing is written
    /// then), and [`Error::Io`](crate::Error::Io) for an I/O error, after
    /// which `file` holds part of the output.
    pub fn patch_in_place(&self, file: &mut File) -> Result<u64> {
        if !self.is_in_place() {
            return Err(Error::NotInPlace);
        }
        let actual = file.metadata()?.len();
        if actual != self.src_len {
            return Err(Error::SourceChanged {
                actual,
                planned: self.src_len,
            });
        }
        let mut old = [0u8; PATCH_BLOCK as usize];
        let mut written = 0u64;
        for (mut pos, mut rest) in self.patches() {
            while !rest.is_empty() {
                // Up to the next window boundary.
                let room = usize::try_from(PATCH_BLOCK.saturating_sub(pos % PATCH_BLOCK))
                    .unwrap_or(usize::MAX);
                let (new, tail) = rest.split_at(room.min(rest.len()));
                let Some(old) = old.get_mut(..new.len()) else {
                    break; // never: `room` is at most one window
                };
                file.seek(SeekFrom::Start(pos))?;
                let same = match file.read_exact(old) {
                    Ok(()) => old == new,
                    // Past the end of the file: new bytes.
                    Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => false,
                    Err(e) => return Err(e.into()),
                };
                if !same {
                    file.seek(SeekFrom::Start(pos))?;
                    file.write_all(new)?;
                    written = written.saturating_add(new.len() as u64);
                }
                pos = pos.saturating_add(new.len() as u64);
                rest = tail;
            }
        }
        if self.len() != self.src_len {
            file.set_len(self.len())?;
        }
        Ok(written)
    }

    /// Streams the whole output to `w`, reading source ranges from `src`.
    ///
    /// `src` must be the file the plan was made from; its length is checked so a
    /// source that changed size since planning is refused instead of producing a
    /// short or garbled output. `w` is not flushed or synced.
    ///
    /// `w` must not write to the source itself: the output can overwrite data
    /// that later pieces still read. Use [`patch_in_place`](Self::patch_in_place) to
    /// edit in place.
    ///
    /// # Errors
    ///
    /// [`Error::Io`](crate::Error::Io) for an I/O error from `src` or `w`,
    /// [`Error::SourceChanged`](crate::Error::SourceChanged) if the length of
    /// `src` is not [`source_len`](Self::source_len), and
    /// [`Error::Io`](crate::Error::Io) containing
    /// [`UnexpectedEof`](io::ErrorKind::UnexpectedEof) if it ends early anyway.
    /// After an error, `w` holds part of the output.
    pub fn write_to<R: Read + Seek + ?Sized, W: Write + ?Sized>(
        &self,
        src: &mut R,
        w: &mut W,
    ) -> Result<()> {
        let len = src.seek(SeekFrom::End(0))?;
        if len != self.src_len {
            return Err(crate::Error::SourceChanged {
                actual: len,
                planned: self.src_len,
            });
        }
        for p in &self.pieces {
            match p {
                Piece::Bytes(b) => w.write_all(b)?,
                Piece::Src { start, len } => {
                    src.seek(SeekFrom::Start(*start))?;
                    // `io::copy` lets the kernel copy between two files
                    // (`copy_file_range`, which can also share extents on
                    // copy-on-write filesystems) instead of bouncing every byte
                    // through user space.
                    let n = io::copy(&mut Read::take(&mut *src, *len), w)?;
                    if n != *len {
                        return Err(crate::Error::Io(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "source ended early",
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn src() -> Cursor<Vec<u8>> {
        Cursor::new((0u8..100).collect())
    }

    #[test]
    fn in_place_when_every_source_range_keeps_its_offset() {
        let p = Plan::new(
            vec![
                Piece::Src { start: 0, len: 10 },
                Piece::Bytes(vec![0xAA; 5]),
                Piece::Src { start: 15, len: 85 },
            ],
            100,
        )
        .unwrap();
        assert!(p.is_in_place());
        assert_eq!(p.len(), 100);
        let patches: Vec<_> = p.patches().collect();
        assert_eq!(patches, vec![(10, &[0xAA; 5][..])]);
    }

    #[test]
    fn patch_in_place_writes_only_the_windows_that_differ() {
        let b = PATCH_BLOCK as usize;
        let orig: Vec<u8> = (0..5 * b).map(|i| (i % 251) as u8).collect();
        let n = orig.len() as u64;
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(&orig).unwrap();
        let mut run = |pieces: Vec<Piece>, want: &[u8]| {
            let w = Plan::new(pieces, n)
                .unwrap()
                .patch_in_place(&mut f)
                .unwrap();
            let mut got = Vec::new();
            f.seek(SeekFrom::Start(0)).unwrap();
            f.read_to_end(&mut got).unwrap();
            assert_eq!(got, want);
            w
        };

        // Identical bytes: nothing written.
        let same = vec![
            Piece::Src { start: 0, len: 100 },
            Piece::Bytes(orig[100..3 * b].to_vec()),
            Piece::Src {
                start: 3 * b as u64,
                len: n - 3 * b as u64,
            },
        ];
        assert_eq!(run(same, &orig), 0);
        // One changed byte in the second window: one window written.
        let mut changed = orig.clone();
        changed[b + 5] ^= 0xff;
        assert_eq!(
            run(vec![Piece::Bytes(changed.clone())], &changed),
            PATCH_BLOCK
        );
        // Growing writes only the new bytes.
        let mut grown = changed.clone();
        grown.extend_from_slice(b"tail");
        let tail = vec![
            Piece::Src { start: 0, len: n },
            Piece::Bytes(b"tail".to_vec()),
        ];
        assert_eq!(run(tail, &grown), 4);
    }

    #[test]
    fn patch_in_place_refuses_a_moving_plan_or_another_source() {
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(&[0; 10]).unwrap();
        let moving = Plan::new(vec![Piece::Src { start: 1, len: 9 }], 10).unwrap();
        assert!(matches!(
            moving.patch_in_place(&mut f),
            Err(Error::NotInPlace)
        ));
        let other = Plan::new(vec![Piece::Bytes(vec![1; 11])], 11).unwrap();
        assert!(matches!(
            other.patch_in_place(&mut f),
            Err(Error::SourceChanged {
                actual: 10,
                planned: 11
            })
        ));
    }

    #[test]
    fn a_shifted_range_is_not_in_place() {
        let p = Plan::new(
            vec![
                Piece::Src { start: 0, len: 10 },
                Piece::Bytes(vec![1; 6]),
                Piece::Src { start: 15, len: 85 },
            ],
            100,
        )
        .unwrap();
        assert!(!p.is_in_place());
        let mut out = Vec::new();
        p.write_to(&mut src(), &mut out).unwrap();
        assert_eq!(out.len(), 101);
        assert_eq!(&out[..10], &(0u8..10).collect::<Vec<_>>()[..]);
        assert_eq!(&out[10..16], &[1; 6]);
        assert_eq!(&out[16..], &(15u8..100).collect::<Vec<_>>()[..]);
    }

    #[test]
    fn empty_pieces_are_dropped() {
        let p = Plan::new(
            vec![
                Piece::Bytes(Vec::new()),
                Piece::Src { start: 0, len: 4 },
                Piece::Src { start: 50, len: 0 },
            ],
            100,
        )
        .unwrap();
        assert_eq!(p.pieces().len(), 1);
        assert!(p.is_in_place());
    }

    #[test]
    fn neighbours_are_merged() {
        let p = Plan::new(
            vec![
                Piece::Src { start: 0, len: 4 },
                Piece::Src { start: 4, len: 6 },
                Piece::Bytes(vec![1]),
                Piece::Bytes(vec![2, 3]),
                Piece::Src { start: 20, len: 5 },
                Piece::Src { start: 30, len: 5 },
            ],
            100,
        )
        .unwrap();
        assert_eq!(
            p.pieces(),
            [
                Piece::Src { start: 0, len: 10 },
                Piece::Bytes(vec![1, 2, 3]),
                Piece::Src { start: 20, len: 5 },
                Piece::Src { start: 30, len: 5 },
            ]
        );
    }

    #[test]
    fn write_to_refuses_a_source_of_another_length() {
        let p = Plan::new(vec![Piece::Src { start: 0, len: 4 }], 99).unwrap();
        let err = p.write_to(&mut src(), &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("source changed"));
    }

    #[test]
    fn source_ranges_must_lie_inside_the_source() {
        for bad in [
            Piece::Src { start: 0, len: 101 },
            Piece::Src { start: 100, len: 1 },
            Piece::Src {
                start: u64::MAX,
                len: 2,
            },
        ] {
            assert!(matches!(
                Plan::new(vec![bad], 100),
                Err(Error::InvalidEdit(_))
            ));
        }
        assert!(Plan::new(vec![Piece::Src { start: 100, len: 0 }], 100).is_ok());
    }
}
