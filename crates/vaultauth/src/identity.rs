//! Who is asking: the one thing the app learns from this crate.

use std::{convert::Infallible, fmt, net::IpAddr};

use axum::{extract::FromRequestParts, http::request::Parts};
use serde::{Deserialize, Serialize};

/// An account's opaque, permanent ID: 128 random bits as 32 hex digits. It
/// never changes (renames, role changes and password resets keep it), so
/// anything the app stores per user is keyed by it and nothing else.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct UserId(String);

impl UserId {
    /// A fresh random ID.
    pub(crate) fn random() -> UserId {
        UserId(crate::secret::hex(&crate::secret::bytes::<16>()))
    }

    /// The ID as 32 lowercase hex digits.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for UserId {
    type Error = &'static str;
    fn try_from(s: String) -> Result<UserId, Self::Error> {
        if s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            Ok(UserId(s))
        } else {
            Err("a user ID is 32 lowercase hex digits")
        }
    }
}

impl std::str::FromStr for UserId {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<UserId, Self::Err> {
        UserId::try_from(s.to_owned())
    }
}

impl From<UserId> for String {
    fn from(id: UserId) -> String {
        id.0
    }
}

impl fmt::Display for UserId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A guest pass's opaque, random ID (see [`crate::passes`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PassId(String);

impl PassId {
    pub(crate) fn new(id: String) -> PassId {
        PassId(id)
    }

    /// Any pass ID, for the app's tests (feature `test-support`).
    #[cfg(feature = "test-support")]
    pub fn test(id: &str) -> PassId {
        PassId(id.to_owned())
    }

    /// The ID as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PassId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Who sent a request. The layer from [`crate::Auth::apply`] puts one in
/// every request's extensions (`req.extensions().get::<Identity>()`), and
/// handlers can take it as an extractor. A request that never went through
/// the layer is a [`Identity::Stranger`].
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum Identity {
    /// Not logged in and no guest pass.
    #[default]
    Stranger,
    /// Holds a valid guest pass: read-only access to what guests may see.
    Guest {
        /// The pass, so it can be revoked or shown.
        pass: PassId,
    },
    /// A logged-in account.
    User {
        /// The account; key anything stored per user by it.
        id: UserId,
        /// Whether the account is an admin, as of this request.
        admin: bool,
    },
}

impl Identity {
    /// A logged-in admin.
    pub fn is_admin(&self) -> bool {
        matches!(self, Identity::User { admin: true, .. })
    }

    /// A logged-in account, admin or not.
    pub fn is_user(&self) -> bool {
        matches!(self, Identity::User { .. })
    }

    /// Neither logged in nor holding a guest pass.
    pub fn is_stranger(&self) -> bool {
        matches!(self, Identity::Stranger)
    }

    /// The account, when logged in.
    pub fn user_id(&self) -> Option<&UserId> {
        match self {
            Identity::User { id, .. } => Some(id),
            _ => None,
        }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Identity {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Identity, Infallible> {
        Ok(parts
            .extensions
            .get::<Identity>()
            .cloned()
            .unwrap_or_default())
    }
}

/// Where a request came from, as far as this crate needs to know. The layer
/// fills it in from the TCP peer (`ConnectInfo<SocketAddr>`) unless an outer
/// layer already put one in the request's extensions, which is how a layer
/// that knows the trusted proxies (`TRUSTED_PROXIES`) hands over the real
/// client address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Client {
    /// The client's address, if known. Login failures are throttled per
    /// address.
    pub ip: Option<IpAddr>,
    /// The request came straight from this machine: a loopback peer and no
    /// forwarding header. Only such a request may use the first-admin setup
    /// link.
    pub local: bool,
}

impl Client {
    /// From the TCP peer and the request headers, trusting no proxy: any
    /// forwarding header makes the request non-local, and the address is the
    /// peer's.
    pub fn from_peer(peer: Option<IpAddr>, headers: &axum::http::HeaderMap) -> Client {
        let forwarded = ["forwarded", "x-forwarded-for", "x-real-ip"]
            .iter()
            .any(|h| headers.contains_key(*h));
        Client {
            ip: peer,
            local: !forwarded && peer.is_some_and(|ip| ip.to_canonical().is_loopback()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, HeaderValue};

    #[test]
    fn user_ids_are_32_hex_digits() {
        let id = UserId::random();
        assert_eq!(id.as_str().len(), 32);
        assert_eq!(id.as_str().parse::<UserId>().unwrap(), id);
        assert_ne!(UserId::random(), id);
        for bad in ["", "abc", &"A".repeat(32), &"g".repeat(32), &"0".repeat(33)] {
            assert!(bad.parse::<UserId>().is_err(), "{bad}");
        }
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(serde_json::from_str::<UserId>(&json).unwrap(), id);
        assert!(serde_json::from_str::<UserId>("\"../x\"").is_err());
    }

    #[test]
    fn only_an_unforwarded_loopback_peer_is_local() {
        let none = HeaderMap::new();
        let mut fwd = HeaderMap::new();
        fwd.insert("x-forwarded-for", HeaderValue::from_static("1.2.3.4"));
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let lan: IpAddr = "192.168.1.2".parse().unwrap();
        assert!(Client::from_peer(Some(lo), &none).local);
        assert!(Client::from_peer(Some(mapped), &none).local);
        assert!(Client::from_peer(Some("::1".parse().unwrap()), &none).local);
        assert!(!Client::from_peer(Some(lo), &fwd).local);
        assert!(!Client::from_peer(Some(lan), &none).local);
        assert!(!Client::from_peer(None, &none).local);
    }

    #[test]
    fn identity_predicates() {
        let admin = Identity::User {
            id: UserId::random(),
            admin: true,
        };
        let user = Identity::User {
            id: UserId::random(),
            admin: false,
        };
        let guest = Identity::Guest {
            pass: PassId("p".into()),
        };
        assert!(admin.is_admin() && admin.is_user() && admin.user_id().is_some());
        assert!(!user.is_admin() && user.is_user());
        assert!(!guest.is_user() && !guest.is_stranger() && guest.user_id().is_none());
        assert!(Identity::default().is_stranger());
    }
}
