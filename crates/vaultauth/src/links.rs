//! Signed links: a user mints one for a file, or for their own orgasm log,
//! and anyone holding it can open that without logging in until it expires.
//!
//! A link is the page's ordinary URL plus `?exp=<unix seconds>&u=<user
//! id>&sig=<tag>`. The tag is HMAC-SHA256 (`hmac` + `sha2`), under a random
//! key kept in `STATE_DIR/auth/link.key`, over a domain label (one for
//! files, one for logs), the file's library path (files only), the expiry,
//! the minting user's ID and that user's link epoch, each length-prefixed.
//! Changing any of them, or the key, breaks the tag, and `hmac` checks it in
//! constant time. A file link never opens a log, nor the other way round.
//!
//! The epoch is not in the link: [`MediaLinks::verify`] takes the user's
//! current one from the account store, so raising it (log out everywhere, a
//! new password, "Revoke my shared links") ends every link the user minted
//! before, and removing the user ends them too. Whether the user may still see the file (section
//! visibility) is the app's to check, on every use.

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use statedir::StateDir;

use vaultclock::{Clock, unix_secs};

use crate::{UserId, Users, secret};

type HmacSha256 = Hmac<Sha256>;

/// File name of the key in `STATE_DIR/auth`.
pub const KEY_FILE: &str = "link.key";

/// Keep these uses of the key apart from each other and from any other.
const DOMAIN: &[u8] = b"lewdex media link v2";
const LOG_DOMAIN: &[u8] = b"lewdex orgasm log link v1";

/// What a link opens.
#[derive(Clone, Copy, Debug)]
enum Target<'a> {
    /// The file at this library path (slashes at either end don't count).
    File(&'a str),
    /// The minting user's orgasm log.
    Log,
}

/// Mints and checks signed links. Cheap to clone.
#[derive(Clone)]
pub struct MediaLinks {
    key: [u8; 32],
    users: Users,
    ttl: Duration,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for MediaLinks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaLinks")
            .field("ttl", &self.ttl)
            .finish_non_exhaustive()
    }
}

/// A freshly minted link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Minted {
    /// The query string to append to the file's URL, without the `?`.
    pub query: String,
    /// When it stops working.
    pub expires: SystemTime,
}

impl MediaLinks {
    /// Reads the key from `dir`, or makes one when there is none. A key file
    /// of the wrong size is an error rather than replaced, so damage is
    /// noticed instead of silently ending every link. Deleting the file
    /// ends every link at the next start.
    pub fn open(
        dir: &StateDir,
        users: Users,
        ttl: Duration,
        clock: Arc<dyn Clock>,
    ) -> std::io::Result<MediaLinks> {
        let key = match dir.read(KEY_FILE)? {
            Some(bytes) => <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "{}/{KEY_FILE} is not a 32-byte key; delete it to make a new one (this ends every signed link)",
                        dir.path().display()
                    ),
                )
            })?,
            None => {
                let key = secret::bytes::<32>();
                dir.write(KEY_FILE, &key)?;
                key
            }
        };
        Ok(MediaLinks {
            key,
            users,
            ttl,
            clock,
        })
    }

    /// `MEDIA_LINK_TTL`.
    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// HMAC-SHA256 under the key over `fields`, each length-prefixed. The
    /// first is a domain label, which keeps each use of the key apart.
    pub(crate) fn mac(&self, fields: &[&[u8]]) -> HmacSha256 {
        let mut mac =
            HmacSha256::new_from_slice(&self.key).expect("HMAC takes a key of any length");
        for field in fields {
            mac.update(&(field.len() as u64).to_be_bytes());
            mac.update(field);
        }
        mac
    }

    fn link_mac(&self, target: Target<'_>, expires: u64, user: &str, epoch: u32) -> HmacSha256 {
        let (expires, user, epoch) = (expires.to_string(), user.as_bytes(), epoch.to_be_bytes());
        match target {
            Target::File(rel) => self.mac(&[
                DOMAIN,
                rel.trim_matches('/').as_bytes(),
                expires.as_bytes(),
                user,
                &epoch,
            ]),
            Target::Log => self.mac(&[LOG_DOMAIN, expires.as_bytes(), user, &epoch]),
        }
    }

    /// A link to `rel` (a library path; slashes at either end don't count)
    /// for `user`, lasting [`MediaLinks::ttl`]. One for an account that
    /// doesn't exist never works.
    pub fn mint(&self, rel: &str, user: &UserId) -> Minted {
        self.mint_for(Target::File(rel), user)
    }

    /// A link to `user`'s orgasm log, like [`MediaLinks::mint`].
    pub fn mint_log(&self, user: &UserId) -> Minted {
        self.mint_for(Target::Log, user)
    }

    fn mint_for(&self, target: Target<'_>, user: &UserId) -> Minted {
        let now = self.clock.now();
        let expires = unix_secs(now).saturating_add(self.ttl.as_secs());
        let epoch = self.users.get(user).map_or(0, |a| a.link_epoch);
        let tag = self
            .link_mac(target, expires, user.as_str(), epoch)
            .finalize()
            .into_bytes();
        Minted {
            query: format!("exp={expires}&u={user}&sig={}", URL_SAFE_NO_PAD.encode(tag)),
            expires: vaultclock::from_unix_secs(expires),
        }
    }

    /// The user whose link a request for `rel` carries in `query`, if the
    /// signature is genuine (under the user's current epoch), it hasn't
    /// expired and the user still exists.
    /// A repeated `exp`, `u` or `sig` is refused as ambiguous; other
    /// parameters are ignored.
    pub fn verify(&self, rel: &str, query: &str) -> Option<UserId> {
        self.verify_for(Target::File(rel), query)
    }

    /// The user whose orgasm log the link in `query` opens, checked like
    /// [`MediaLinks::verify`].
    pub fn verify_log(&self, query: &str) -> Option<UserId> {
        self.verify_for(Target::Log, query)
    }

    fn verify_for(&self, target: Target<'_>, query: &str) -> Option<UserId> {
        let (mut exp, mut user, mut sig) = (None, None, None);
        for (k, v) in form_urlencoded::parse(query.as_bytes()) {
            let slot = match &*k {
                "exp" => &mut exp,
                "u" => &mut user,
                "sig" => &mut sig,
                _ => continue,
            };
            if slot.replace(v).is_some() {
                return None;
            }
        }
        let expires: u64 = exp?.parse().ok()?;
        let user: UserId = user?.parse().ok()?;
        let sig = URL_SAFE_NO_PAD.decode(sig?.as_bytes()).ok()?;
        if unix_secs(self.clock.now()) >= expires {
            return None;
        }
        let epoch = self.users.get(&user)?.link_epoch;
        self.link_mac(target, expires, user.as_str(), epoch)
            .verify_slice(&sig)
            .ok()?;
        Some(user)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Role,
        users::tests::{ManualClock, clock},
    };

    const DAY: Duration = Duration::from_secs(86_400);

    struct Fixture {
        _tmp: tempfile::TempDir,
        links: MediaLinks,
        users: Users,
        user: UserId,
        t: Arc<ManualClock>,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::open(tmp.path()).unwrap();
        let (now, t) = clock();
        let users = Users::open(dir.clone(), Arc::clone(&now)).unwrap();
        users.create_first_admin("admin", "x".into()).unwrap();
        let (user, _) = users.create("friend", Role::User, DAY).unwrap();
        let links = MediaLinks::open(&dir, users.clone(), 7 * DAY, now).unwrap();
        Fixture {
            _tmp: tmp,
            links,
            users,
            user,
            t,
        }
    }

    #[test]
    fn a_link_works_until_it_expires() {
        let f = fixture();
        let m = f.links.mint("pro/a b.mp4", &f.user);
        assert_eq!(m.expires, f.t.now() + 7 * DAY, "MEDIA_LINK_TTL from now");
        assert_eq!(
            f.links.verify("pro/a b.mp4", &m.query),
            Some(f.user.clone())
        );
        assert_eq!(
            f.links.verify("/pro/a b.mp4/", &m.query),
            Some(f.user.clone())
        );
        f.t.advance(7 * DAY - Duration::from_secs(1));
        assert!(f.links.verify("pro/a b.mp4", &m.query).is_some());
        f.t.advance(Duration::from_secs(1));
        assert_eq!(f.links.verify("pro/a b.mp4", &m.query), None);
    }

    #[test]
    fn any_change_breaks_the_link() {
        let f = fixture();
        let q = f.links.mint("pro/a.mp4", &f.user).query;
        assert_eq!(f.links.verify("pro/b.mp4", &q), None, "another file");
        assert_eq!(f.links.verify("pro", &q), None, "its folder");
        let exp = q.split('&').next().unwrap();
        let later = q.replace(exp, "exp=99999999999");
        assert_eq!(f.links.verify("pro/a.mp4", &later), None, "longer life");
        let admin = f.users.by_name("admin").unwrap().id;
        let other = q.replace(f.user.as_str(), admin.as_str());
        assert_eq!(f.links.verify("pro/a.mp4", &other), None, "another user");
        let sig = q.rsplit_once("sig=").unwrap().1;
        let mut bytes = URL_SAFE_NO_PAD.decode(sig).unwrap();
        bytes[31] ^= 1;
        let flipped = q.replace(sig, &URL_SAFE_NO_PAD.encode(&bytes));
        assert_eq!(f.links.verify("pro/a.mp4", &flipped), None);
        let short = q.replace(sig, &sig[..20]);
        assert_eq!(f.links.verify("pro/a.mp4", &short), None, "truncated tag");
    }

    #[test]
    fn a_log_link_opens_only_its_users_log() {
        let f = fixture();
        let log = f.links.mint_log(&f.user);
        assert_eq!(log.expires, f.t.now() + 7 * DAY);
        assert_eq!(f.links.verify_log(&log.query), Some(f.user.clone()));
        assert_eq!(f.links.verify("", &log.query), None, "not a file link");
        let file = f.links.mint("", &f.user).query;
        assert_eq!(f.links.verify_log(&file), None, "not a log link");
        let admin = f.users.by_name("admin").unwrap().id;
        let other = log.query.replace(f.user.as_str(), admin.as_str());
        assert_eq!(f.links.verify_log(&other), None, "another user's log");
        f.users.revoke_links(&f.user).unwrap();
        assert_eq!(f.links.verify_log(&log.query), None, "revoked");
        let fresh = f.links.mint_log(&f.user).query;
        f.t.advance(7 * DAY);
        assert_eq!(f.links.verify_log(&fresh), None, "expired");
    }

    #[test]
    fn another_key_rejects_it() {
        let f = fixture();
        let q = f.links.mint("a.mp4", &f.user).query;
        let other = MediaLinks {
            key: [9; 32],
            ..f.links.clone()
        };
        assert_eq!(other.verify("a.mp4", &q), None);
    }

    #[test]
    fn removing_the_user_ends_their_links() {
        let f = fixture();
        let q = f.links.mint("a.mp4", &f.user).query;
        f.users.remove(&f.user).unwrap();
        assert_eq!(f.links.verify("a.mp4", &q), None);
    }

    #[test]
    fn raising_the_epoch_ends_older_links_only() {
        let f = fixture();
        let old = f.links.mint("a.mp4", &f.user).query;
        f.users.revoke_links(&f.user).unwrap();
        assert_eq!(f.links.verify("a.mp4", &old), None, "revoked");
        let new = f.links.mint("a.mp4", &f.user).query;
        assert_eq!(f.links.verify("a.mp4", &new), Some(f.user.clone()));
        f.users.set_password(&f.user, "h".into()).unwrap();
        assert_eq!(f.links.verify("a.mp4", &new), None, "a new password");
        let admin = f.users.by_name("admin").unwrap().id;
        let theirs = f.links.mint("a.mp4", &admin).query;
        f.users.revoke_links(&f.user).unwrap();
        assert_eq!(
            f.links.verify("a.mp4", &theirs),
            Some(admin),
            "other users' links go on"
        );
    }

    #[test]
    fn malformed_or_ambiguous_queries_are_refused() {
        let f = fixture();
        let q = f.links.mint("a.mp4", &f.user).query;
        let u = f.user.as_str();
        for bad in [
            String::new(),
            format!("exp=1&u={u}"),
            format!("exp=x&u={u}&sig=AAAA"),
            format!("exp=-1&u={u}&sig=AAAA"),
            "exp=99999999999&u=../x&sig=AAAA".to_owned(),
            format!("exp=99999999999&u={u}&sig=%%%"),
            format!("{q}&u={u}"),
            format!("{q}&exp=1"),
            format!("{q}&sig=AAAA"),
        ] {
            assert_eq!(f.links.verify("a.mp4", &bad), None, "{bad}");
        }
        assert!(f.links.verify("a.mp4", &format!("t=5&{q}#x")).is_none());
        assert!(f.links.verify("a.mp4", &format!("t=5&{q}")).is_some());
    }

    #[test]
    fn the_key_is_made_once_and_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::open(tmp.path()).unwrap();
        let (now, _t) = clock();
        let users = Users::open(dir.clone(), Arc::clone(&now)).unwrap();
        let (id, _) = users.create("u", Role::User, DAY).unwrap();
        let a = MediaLinks::open(&dir, users.clone(), DAY, Arc::clone(&now)).unwrap();
        let b = MediaLinks::open(&dir, users, DAY, now).unwrap();
        assert_eq!(a.key, b.key);
        assert_ne!(a.key, [0; 32]);
        let q = a.mint("a.mp4", &id).query;
        assert_eq!(b.verify("a.mp4", &q), Some(id), "a restart keeps links");
        assert_eq!(std::fs::read(tmp.path().join(KEY_FILE)).unwrap(), a.key);
    }

    #[test]
    fn a_damaged_key_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::open(tmp.path()).unwrap();
        let (now, _t) = clock();
        let users = Users::open(dir.clone(), Arc::clone(&now)).unwrap();
        dir.write(KEY_FILE, b"short").unwrap();
        let err = MediaLinks::open(&dir, users, DAY, now).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }
}
