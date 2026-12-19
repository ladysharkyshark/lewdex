//! Logs: a header followed by appended, individually checked frames.
//!
//! ```text
//!  ┌──────────┬───────────┬───────────┬─────┐
//!  │ header   │ frame 0   │ frame 1   │ ... │
//!  └──────────┴───────────┴───────────┴─────┘
//!
//!  frame: ┌─────┬──────────────────────┬───────┐
//!         │ len │ body: postcard(value)│ check │
//!         └─────┴──────────────────────┴───────┘
//!           u32   len bytes              u32
//! ```
//!
//! See the [crate documentation](crate#log) for the exact rules.
//!
//! [`open`] reads a log and returns its entries with an [`Appender`] for new
//! ones; [`rewrite`] replaces a log with a given set of entries, which is
//! also how a log is compacted or cleared.

use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Write as _},
    marker::PhantomData,
    path::Path,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{Error, HEADER_LEN, Kind, MAX_FRAME, Store, check, header, len64, write_atomic};

/// Bytes a frame adds around its body: the length and the check.
pub const FRAME_OVERHEAD: usize = 8;

/// Why reading a log stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tail {
    /// Every frame was read, up to the end of the file.
    Clean,
    /// The last frame runs past the end of the file: an append was cut short.
    Truncated,
    /// The frame at [`Decoded::valid_len`] is damaged; it and everything after
    /// it are ignored.
    Damaged(Damage),
}

/// What is wrong with a damaged frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Damage {
    /// Its length is over [`MAX_FRAME`].
    Length(u32),
    /// Its check doesn't match its length and body.
    Check,
    /// It passed its check but its body is not a value of the type.
    Decode(postcard::Error),
    /// Its body holds more bytes than its value.
    TrailingBytes(usize),
}

impl fmt::Display for Damage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Damage::Length(n) => write!(f, "frame length {n} is over the {MAX_FRAME}-byte limit"),
            Damage::Check => f.write_str("frame checksum mismatch"),
            Damage::Decode(e) => write!(f, "cannot decode frame: {e}"),
            Damage::TrailingBytes(n) => write!(f, "{n} bytes after the frame's value"),
        }
    }
}

/// A decoded log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decoded<T> {
    /// The values of every good frame, in order.
    pub entries: Vec<T>,
    /// Length of the good part of the file: the header and the good frames.
    pub valid_len: u64,
    /// Why reading stopped at `valid_len`.
    pub tail: Tail,
}

/// Appends `value` as one frame to `out`.
///
/// # Errors
///
/// [`Error::Encode`], or [`Error::TooLarge`] for a body over [`MAX_FRAME`].
/// `out` is unchanged on error.
pub fn encode_frame<T: Serialize + ?Sized>(value: &T, out: &mut Vec<u8>) -> Result<(), Error> {
    let body = postcard::to_allocvec(value).map_err(Error::Encode)?;
    let len = u32::try_from(body.len())
        .ok()
        .filter(|n| *n <= MAX_FRAME)
        .ok_or(Error::TooLarge { len: body.len() })?;
    let start = out.len();
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&body);
    let check = check::frame(out.get(start..).unwrap_or_default());
    out.extend_from_slice(&check.to_le_bytes());
    Ok(())
}

/// Encodes a whole log file of `store` holding `values`.
///
/// # Errors
///
/// As [`encode_frame`].
pub fn encode<'v, T: Serialize + ?Sized + 'v>(
    store: &Store,
    values: impl IntoIterator<Item = &'v T>,
) -> Result<Vec<u8>, Error> {
    let mut out = header::encode(store, Kind::Log).to_vec();
    for v in values {
        encode_frame(v, &mut out)?;
    }
    Ok(out)
}

/// One frame read from the front of a buffer.
enum Frame<'a> {
    /// A good frame's body, and the frame's full length.
    Good(&'a [u8], usize),
    Truncated,
    Damaged(Damage),
}

fn read_frame(bytes: &[u8]) -> Frame<'_> {
    let Some((len, rest)) = bytes.split_first_chunk::<4>() else {
        return Frame::Truncated;
    };
    let n = u32::from_le_bytes(*len);
    if n > MAX_FRAME {
        return Frame::Damaged(Damage::Length(n));
    }
    // n <= MAX_FRAME, so these fit in usize and can't overflow.
    let body_len = n as usize;
    let Some((body, rest)) = rest.split_at_checked(body_len) else {
        return Frame::Truncated;
    };
    let Some((check, _)) = rest.split_first_chunk::<4>() else {
        return Frame::Truncated;
    };
    let covered_len = body_len.saturating_add(4);
    let covered = bytes.get(..covered_len).unwrap_or_default();
    if check::frame(covered) != u32::from_le_bytes(*check) {
        return Frame::Damaged(Damage::Check);
    }
    Frame::Good(body, covered_len.saturating_add(4))
}

/// Decodes a log file of `store`.
///
/// Frames are read until the end of the file or the first frame that is
/// truncated or damaged; [`Decoded::tail`] says which.
///
/// # Errors
///
/// A header error ([`Error::Magic`], [`Error::Version`], ...) or
/// [`Error::TooShort`]. Problems with frames are not errors: they end up in
/// [`Decoded::tail`].
pub fn decode<'a, T: Deserialize<'a>>(store: &Store, file: &'a [u8]) -> Result<Decoded<T>, Error> {
    header::verify(store, Kind::Log, file)?;
    let mut entries = Vec::new();
    let mut at = HEADER_LEN;
    let tail = loop {
        let rest = file.get(at..).unwrap_or_default();
        if rest.is_empty() {
            break Tail::Clean;
        }
        match read_frame(rest) {
            Frame::Good(body, size) => match postcard::take_from_bytes(body) {
                Ok((value, [])) => {
                    entries.push(value);
                    at = at.saturating_add(size);
                }
                Ok((_, extra)) => break Tail::Damaged(Damage::TrailingBytes(extra.len())),
                Err(e) => break Tail::Damaged(Damage::Decode(e)),
            },
            Frame::Truncated => break Tail::Truncated,
            Frame::Damaged(d) => break Tail::Damaged(d),
        }
    };
    Ok(Decoded {
        entries,
        valid_len: len64(at),
        tail,
    })
}

/// Appends values of type `T` to an open log.
///
/// The appender is typed so that only the log's own type can be written: a
/// non-self-describing format can't tell an `i32` from a `u32` on the way
/// back in.
///
/// Every [`push`](Appender::push) or [`push_all`](Appender::push_all) is one
/// `write` and one `fdatasync`: when it returns `Ok`, the values are on disk.
/// If either step fails, the file is cut back to where the batch began, so a
/// failed append never leaves a torn frame in front of later ones.
pub struct Appender<T: ?Sized> {
    file: File,
    len: u64,
    poisoned: bool,
    buf: Vec<u8>,
    _type: PhantomData<fn(&T)>,
}

impl<T: ?Sized> fmt::Debug for Appender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Appender")
            .field("file", &self.file)
            .field("len", &self.len)
            .field("poisoned", &self.poisoned)
            .finish_non_exhaustive()
    }
}

impl<T: Serialize + ?Sized> Appender<T> {
    fn new(file: File, len: u64) -> Appender<T> {
        Appender {
            file,
            len,
            poisoned: false,
            buf: Vec::new(),
            _type: PhantomData,
        }
    }

    /// Appends `value` as one frame.
    ///
    /// # Errors
    ///
    /// As [`push_all`](Appender::push_all).
    pub fn push(&mut self, value: &T) -> Result<(), Error> {
        self.push_all([value]).map(drop)
    }

    /// Appends each of `values` as a frame, with a single write and sync.
    /// Returns how many frames were written.
    ///
    /// # Errors
    ///
    /// [`Error::Encode`] or [`Error::TooLarge`] before anything is written;
    /// [`Error::Io`] if writing fails (the batch is then undone); or
    /// [`Error::Poisoned`] if an earlier failure could not be undone.
    pub fn push_all<'v>(&mut self, values: impl IntoIterator<Item = &'v T>) -> Result<usize, Error>
    where
        T: 'v,
    {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        self.buf.clear();
        let mut count = 0_usize;
        for v in values {
            encode_frame(v, &mut self.buf)?;
            count = count.saturating_add(1);
        }
        if self.buf.is_empty() {
            return Ok(0);
        }
        match self
            .file
            .write_all(&self.buf)
            .and_then(|()| self.file.sync_data())
        {
            Ok(()) => {
                self.len = self.len.saturating_add(len64(self.buf.len()));
                Ok(count)
            }
            Err(e) => {
                if self
                    .file
                    .set_len(self.len)
                    .and_then(|()| self.file.sync_data())
                    .is_err()
                {
                    self.poisoned = true;
                }
                Err(Error::Io(e))
            }
        }
    }

    /// The log's length in bytes, header included.
    pub fn len(&self) -> u64 {
        self.len
    }
}

/// A log read by [`open`].
#[derive(Debug)]
pub struct Opened<T> {
    /// The values of every good frame, in order.
    pub entries: Vec<T>,
    /// Why reading stopped. Anything but [`Tail::Clean`] means the file was
    /// cut back to its last good frame; callers may want to log that.
    pub tail: Tail,
    /// Appends to the log, after its last good frame.
    pub appender: Appender<T>,
}

/// Opens the log at `path`, creating an empty one with permissions `mode`
/// if there is none.
///
/// A truncated or damaged tail is cut off the file (and reported in
/// [`Opened::tail`]) before the appender is handed out. The caller must be
/// the only writer of the file.
///
/// # Errors
///
/// [`Error::Io`], or a header error as in [`decode`]. A file with a bad
/// header is left alone: replace it with [`rewrite`] to start over.
pub fn open<T: Serialize + DeserializeOwned>(
    path: impl AsRef<Path>,
    store: &Store,
    mode: u32,
) -> Result<Opened<T>, Error> {
    let path = path.as_ref();
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Opened {
                entries: Vec::new(),
                tail: Tail::Clean,
                appender: rewrite(path, store, mode, [])?,
            });
        }
        Err(e) => return Err(Error::Io(e)),
    };
    let decoded = decode::<T>(store, &bytes)?;
    let file = OpenOptions::new().append(true).open(path)?;
    if decoded.valid_len != len64(bytes.len()) {
        file.set_len(decoded.valid_len)?;
        file.sync_all()?;
    }
    Ok(Opened {
        entries: decoded.entries,
        tail: decoded.tail,
        appender: Appender::new(file, decoded.valid_len),
    })
}

/// Replaces the log at `path` with one holding `values`, atomically, with
/// permissions `mode`, and returns an appender for it. With no values this
/// clears the log.
///
/// # Errors
///
/// As [`encode_frame`], or [`Error::Io`].
pub fn rewrite<'v, T: Serialize + ?Sized + 'v>(
    path: impl AsRef<Path>,
    store: &Store,
    mode: u32,
    values: impl IntoIterator<Item = &'v T>,
) -> Result<Appender<T>, Error> {
    let path = path.as_ref();
    let bytes = encode(store, values)?;
    write_atomic(path, &bytes, mode)?;
    let file = OpenOptions::new().append(true).open(path)?;
    Ok(Appender::new(file, len64(bytes.len())))
}
