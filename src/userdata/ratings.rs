//! Likes and dislikes (#48).
//!
//! Each user's votes are one file, `users/<user>/ratings`, rewritten
//! atomically on every change (it is small: 25 bytes a vote). Totals per
//! file are rebuilt in memory at startup from every user's file.
//!
//! Everyone sees totals, never who voted which way. A total is hidden until
//! a file has [`Ratings::min_votes`] votes (`RATING_MIN_VOTES`), because with
//! a handful of users a total that moves right after one person's visit gives
//! their vote away; admins always see raw totals.
//!
//! ```text
//! magic   "PVRATE\0\0"
//! version u32
//! count   u32
//! count × { id [u8; 16], vote u8 (1 like, 2 dislike), at i64 ns }
//! check   u64   XXH3-64 of everything before it
//! ```

use parking_lot::Mutex;
use std::{
    collections::{BTreeMap, HashMap},
    io,
    time::SystemTime,
};

use statedir::StateDir;

use crate::mediaid::MediaId;

use crate::clock::{from_unix_ns, unix_ns};

use super::{Revisions, UserKey, user_dir, users_on_disk};

const FILE: &str = "ratings";
const MAGIC: [u8; 8] = *b"PVRATE\0\0";
const VERSION: u32 = 1;
/// Default for `RATING_MIN_VOTES`.
pub const DEFAULT_MIN_VOTES: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vote {
    Like,
    Dislike,
}

impl Vote {
    fn byte(self) -> u8 {
        match self {
            Vote::Like => 1,
            Vote::Dislike => 2,
        }
    }

    fn from_byte(b: u8) -> Option<Vote> {
        match b {
            1 => Some(Vote::Like),
            2 => Some(Vote::Dislike),
            _ => None,
        }
    }
}

/// How a video or photo was rated, summed over every user.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    pub likes: u32,
    pub dislikes: u32,
}

impl Tally {
    pub fn votes(self) -> u32 {
        self.likes.saturating_add(self.dislikes)
    }

    fn add(&mut self, vote: Vote) {
        match vote {
            Vote::Like => self.likes = self.likes.saturating_add(1),
            Vote::Dislike => self.dislikes = self.dislikes.saturating_add(1),
        }
    }

    fn sub(&mut self, vote: Vote) {
        match vote {
            Vote::Like => self.likes = self.likes.saturating_sub(1),
            Vote::Dislike => self.dislikes = self.dislikes.saturating_sub(1),
        }
    }
}

type UserVotes = BTreeMap<MediaId, (Vote, i64)>;

#[derive(Default)]
struct Inner {
    by_user: HashMap<UserKey, UserVotes>,
    totals: HashMap<MediaId, Tally>,
}

pub struct Ratings {
    users: StateDir,
    min_votes: u32,
    inner: Mutex<Inner>,
    revisions: Revisions,
}

impl std::fmt::Debug for Ratings {
    // Never prints a vote.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ratings")
            .field("min_votes", &self.min_votes)
            .finish_non_exhaustive()
    }
}

impl Ratings {
    /// Loads every user's votes from `users` (`STATE_DIR/users`). A file that
    /// fails its check is reported and left alone (it is never overwritten
    /// until that user votes again). Blocking.
    pub fn open(users: StateDir, min_votes: u32) -> io::Result<Ratings> {
        let mut inner = Inner::default();
        for user in users_on_disk(&users)? {
            let Some(bytes) = user_dir(&users, &user)?.read(FILE)? else {
                continue;
            };
            match decode(&bytes) {
                Ok(votes) => {
                    for (id, (vote, _)) in &votes {
                        inner.totals.entry(*id).or_default().add(*vote);
                    }
                    inner.by_user.insert(user, votes);
                }
                Err(why) => {
                    tracing::error!(
                        why,
                        "a user's ratings file is damaged; their votes are not counted"
                    );
                }
            }
        }
        Ok(Ratings {
            users,
            min_votes,
            inner: Mutex::new(inner),
            revisions: Revisions::default(),
        })
    }

    pub fn users(&self) -> &StateDir {
        &self.users
    }

    pub fn min_votes(&self) -> u32 {
        self.min_votes
    }

    /// Sets (or with `None`, clears) `user`'s vote on `id`. The file is
    /// written before memory changes, so a failed write changes nothing.
    /// Blocking.
    pub fn vote(
        &self,
        user: &UserKey,
        id: MediaId,
        vote: Option<Vote>,
        at: SystemTime,
    ) -> io::Result<()> {
        let mut inner = self.lock();
        let mut mine = inner.by_user.get(user).cloned().unwrap_or_default();
        let old = match vote {
            Some(v) => {
                // Re-sending the same vote keeps when it was first cast.
                if mine.get(&id).is_some_and(|(o, _)| *o == v) {
                    return Ok(());
                }
                mine.insert(id, (v, unix_ns(at))).map(|(o, _)| o)
            }
            None => match mine.remove(&id) {
                Some((o, _)) => Some(o),
                None => return Ok(()),
            },
        };
        user_dir(&self.users, user)?.write(FILE, &encode(&mine))?;
        let tally = inner.totals.entry(id).or_default();
        if let Some(o) = old {
            tally.sub(o);
        }
        if let Some(v) = vote {
            tally.add(v);
        }
        if tally.votes() == 0 {
            inner.totals.remove(&id);
        }
        inner.by_user.insert(user.clone(), mine);
        self.revisions.bump(user);
        Ok(())
    }

    /// Changes whenever `user`'s votes do.
    pub fn revision(&self, user: &UserKey) -> u64 {
        self.revisions.of(user)
    }

    /// Every vote `user` cast, with when, in no particular order.
    pub fn votes(&self, user: &UserKey) -> Vec<(MediaId, Vote, SystemTime)> {
        let inner = self.lock();
        inner
            .by_user
            .get(user)
            .into_iter()
            .flatten()
            .map(|(id, (v, at))| (*id, *v, from_unix_ns(*at)))
            .collect()
    }

    /// `user`'s own vote on `id`.
    pub fn vote_of(&self, user: &UserKey, id: MediaId) -> Option<Vote> {
        self.lock().by_user.get(user)?.get(&id).map(|(v, _)| *v)
    }

    /// The videos and photos `user` liked, most recent first.
    pub fn liked(&self, user: &UserKey) -> Vec<(MediaId, SystemTime)> {
        let inner = self.lock();
        let mut out: Vec<_> = inner
            .by_user
            .get(user)
            .into_iter()
            .flatten()
            .filter(|(_, (v, _))| *v == Vote::Like)
            .map(|(id, (_, at))| (*id, *at))
            .collect();
        out.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        out.into_iter()
            .map(|(id, at)| (id, from_unix_ns(at)))
            .collect()
    }

    /// The totals for `id` as the viewer may see them: `None` while there are
    /// fewer than [`Self::min_votes`] votes, unless `raw` (admins).
    pub fn totals(&self, id: MediaId, raw: bool) -> Option<Tally> {
        let tally = self.lock().totals.get(&id).copied().unwrap_or_default();
        (raw || tally.votes() >= self.min_votes).then_some(tally)
    }

    /// Deletes `user`'s votes and takes them out of the totals. Blocking.
    pub fn forget(&self, user: &UserKey) -> io::Result<()> {
        let mut inner = self.lock();
        let dir = self.users.path().join(user.as_str());
        if dir.is_dir() {
            user_dir(&self.users, user)?.remove(FILE)?;
        }
        self.revisions.bump(user);
        if let Some(mine) = inner.by_user.remove(user) {
            for (id, (vote, _)) in mine {
                let tally = inner.totals.entry(id).or_default();
                tally.sub(vote);
                if tally.votes() == 0 {
                    inner.totals.remove(&id);
                }
            }
        }
        Ok(())
    }

    fn lock(&self) -> parking_lot::MutexGuard<'_, Inner> {
        self.inner.lock()
    }
}

fn encode(votes: &UserVotes) -> Vec<u8> {
    let mut out = Vec::with_capacity(24 + votes.len() * 25);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    // Far fewer than 4 billion files in a library.
    out.extend_from_slice(&u32::try_from(votes.len()).unwrap_or(u32::MAX).to_le_bytes());
    for (id, (vote, at)) in votes {
        out.extend_from_slice(&id.0);
        out.push(vote.byte());
        out.extend_from_slice(&at.to_le_bytes());
    }
    let check = xxhash_rust::xxh3::xxh3_64(&out);
    out.extend_from_slice(&check.to_le_bytes());
    out
}

fn decode(bytes: &[u8]) -> Result<UserVotes, &'static str> {
    let (body, check) = bytes.split_last_chunk::<8>().ok_or("truncated")?;
    if xxhash_rust::xxh3::xxh3_64(body) != u64::from_le_bytes(*check) {
        return Err("checksum mismatch");
    }
    let (head, mut rest) = body.split_first_chunk::<16>().ok_or("truncated")?;
    let (magic, version_count) = head.split_at(8);
    if magic != MAGIC {
        return Err("not a ratings file");
    }
    let version = u32::from_le_bytes(version_count[..4].try_into().map_err(|_| "truncated")?);
    let count = u32::from_le_bytes(version_count[4..].try_into().map_err(|_| "truncated")?);
    if version != VERSION {
        return Err("another version");
    }
    let mut out = UserVotes::new();
    for _ in 0..count {
        let (rec, tail) = rest.split_first_chunk::<25>().ok_or("truncated")?;
        rest = tail;
        let (id, rec) = rec.split_first_chunk::<16>().ok_or("truncated")?;
        let (&vote, at) = rec.split_first().ok_or("truncated")?;
        let vote = Vote::from_byte(vote).ok_or("bad vote")?;
        let at = i64::from_le_bytes(at.try_into().map_err(|_| "truncated")?);
        out.insert(MediaId(*id), (vote, at));
    }
    if !rest.is_empty() {
        return Err("trailing bytes");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        testutil::scratch,
        userdata::{USERS, at, id},
    };

    fn key(s: &str) -> UserKey {
        UserKey::new(s).unwrap()
    }

    fn open(dir: &std::path::Path, min: u32) -> Ratings {
        let state = StateDir::open(dir.join("state")).unwrap();
        Ratings::open(state.subdir(USERS).unwrap(), min).unwrap()
    }

    #[test]
    fn totals_stay_hidden_below_the_minimum_except_for_admins() {
        let dir = scratch();
        let r = open(dir.path(), 3);
        let v = id(1);
        r.vote(&key("a"), v, Some(Vote::Like), at(1)).unwrap();
        r.vote(&key("b"), v, Some(Vote::Dislike), at(2)).unwrap();
        assert_eq!(r.totals(v, false), None);
        assert_eq!(
            r.totals(v, true),
            Some(Tally {
                likes: 1,
                dislikes: 1
            })
        );
        r.vote(&key("c"), v, Some(Vote::Like), at(3)).unwrap();
        assert_eq!(
            r.totals(v, false),
            Some(Tally {
                likes: 2,
                dislikes: 1
            })
        );
        // Unrated: zero for admins, hidden for everyone else.
        assert_eq!(r.totals(id(2), true), Some(Tally::default()));
        assert_eq!(r.totals(id(2), false), None);
        // A minimum of zero shows even an empty total.
        assert_eq!(
            open(scratch().path(), 0).totals(id(2), false),
            Some(Tally::default())
        );
    }

    #[test]
    fn changing_and_clearing_a_vote_moves_the_totals() {
        let dir = scratch();
        let r = open(dir.path(), 0);
        let (a, v) = (key("a"), id(1));
        r.vote(&a, v, Some(Vote::Like), at(1)).unwrap();
        r.vote(&a, v, Some(Vote::Like), at(9)).unwrap(); // repeat: no change
        assert_eq!(
            r.totals(v, true),
            Some(Tally {
                likes: 1,
                dislikes: 0
            })
        );
        r.vote(&a, v, Some(Vote::Dislike), at(2)).unwrap();
        assert_eq!(
            r.totals(v, true),
            Some(Tally {
                likes: 0,
                dislikes: 1
            })
        );
        assert_eq!(r.vote_of(&a, v), Some(Vote::Dislike));
        r.vote(&a, v, None, at(3)).unwrap();
        r.vote(&a, v, None, at(4)).unwrap(); // nothing to clear
        assert_eq!(r.totals(v, true), Some(Tally::default()));
        assert_eq!(r.vote_of(&a, v), None);
    }

    #[test]
    fn votes_survive_a_restart_and_the_liked_list_is_newest_first() {
        let dir = scratch();
        {
            let r = open(dir.path(), 1);
            r.vote(&key("a"), id(1), Some(Vote::Like), at(10)).unwrap();
            r.vote(&key("a"), id(2), Some(Vote::Like), at(30)).unwrap();
            r.vote(&key("a"), id(3), Some(Vote::Dislike), at(20))
                .unwrap();
            r.vote(&key("b"), id(1), Some(Vote::Like), at(5)).unwrap();
        }
        let r = open(dir.path(), 1);
        assert_eq!(r.liked(&key("a")), [(id(2), at(30)), (id(1), at(10))]);
        assert_eq!(r.liked(&key("nobody")), []);
        assert_eq!(
            r.totals(id(1), false),
            Some(Tally {
                likes: 2,
                dislikes: 0
            })
        );
        assert_eq!(
            r.totals(id(3), false),
            Some(Tally {
                likes: 0,
                dislikes: 1
            })
        );
        let file = dir.path().join("state/users/a/ratings");
        assert_eq!(std::fs::metadata(&file).unwrap().len(), 24 + 3 * 25);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn a_damaged_file_is_not_counted_and_not_overwritten_by_others() {
        let dir = scratch();
        {
            let r = open(dir.path(), 0);
            r.vote(&key("a"), id(1), Some(Vote::Like), at(1)).unwrap();
            r.vote(&key("b"), id(1), Some(Vote::Like), at(1)).unwrap();
        }
        let file = dir.path().join("state/users/a/ratings");
        let mut bytes = std::fs::read(&file).unwrap();
        bytes[18] ^= 0xFF;
        std::fs::write(&file, &bytes).unwrap();
        let r = open(dir.path(), 0);
        assert_eq!(
            r.totals(id(1), true),
            Some(Tally {
                likes: 1,
                dislikes: 0
            })
        );
        r.vote(&key("b"), id(2), Some(Vote::Like), at(2)).unwrap();
        assert_eq!(
            std::fs::read(&file).unwrap(),
            bytes,
            "someone else's vote touched it"
        );
    }

    #[test]
    fn decode_rejects_anything_but_its_own_format() {
        let mut votes = UserVotes::new();
        votes.insert(id(4), (Vote::Dislike, -3));
        let good = encode(&votes);
        assert_eq!(decode(&good).unwrap(), votes);
        for n in 0..good.len() {
            assert!(decode(&good[..n]).is_err(), "prefix of {n} bytes");
        }
        let mut bad_vote = good.clone();
        bad_vote[16 + 16] = 7; // header, then the first record's ID
        let body = &bad_vote[..bad_vote.len() - 8];
        let check = xxhash_rust::xxh3::xxh3_64(body).to_le_bytes();
        let resealed = [body, &check].concat();
        assert_eq!(decode(&resealed), Err("bad vote"));
    }
}
