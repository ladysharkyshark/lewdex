//! App tokens, stored in `STATE_DIR/auth/tokens.json`: how a program other
//! than the browser acts as an account. A user makes one on the account
//! page and gives it to the app, which sends it as
//! `Authorization: Bearer <token>`.
//!
//! A token is an ID, its account, a label, its creation and expiry times,
//! and the SHA-256 of a 256-bit random secret. The secret is shown once and
//! never stored. A request with a token is its account's (the same
//! [`Identity`](crate::Identity) as in the browser), but it is not a
//! session: `/account`, `/admin/users` and `/admin/passes` need one, so a
//! token can't make more tokens, change the password or make accounts.
//!
//! Revoking a token deletes it. Logging out everywhere and a new password
//! delete all of the account's.

use std::{sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};
use statedir::{JsonDoc, StateDir};
use vaultclock::{Clock, unix_secs};

use crate::{UserId, passes::clean_label, secret};

/// File name in `STATE_DIR/auth`.
const FILE: &str = "tokens.json";

/// One stored token.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Token {
    /// What the account page calls it.
    pub id: String,
    pub user: UserId,
    /// What the user wrote to remember which app has it.
    pub label: String,
    /// Seconds since the Unix epoch.
    pub created: u64,
    /// Seconds since the Unix epoch; `None` never expires.
    pub expires: Option<u64>,
    /// SHA-256 of the secret, hex.
    digest: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Data {
    #[serde(default)]
    tokens: Vec<Token>,
}

/// The token store. Reads are in memory; every change is written to disk
/// before it takes effect, and a failed write changes nothing.
#[derive(Clone)]
pub(crate) struct Tokens {
    doc: Arc<JsonDoc<Data>>,
    clock: Arc<dyn Clock>,
}

impl Tokens {
    /// Loads `tokens.json` from `dir` (none yet: no tokens). A file that
    /// can't be parsed is an error.
    pub fn open(dir: StateDir, clock: Arc<dyn Clock>) -> std::io::Result<Tokens> {
        Ok(Tokens {
            doc: Arc::new(JsonDoc::open(dir, FILE)?),
            clock,
        })
    }

    fn live(&self, token: &Token) -> bool {
        token
            .expires
            .is_none_or(|at| at > unix_secs(self.clock.now()))
    }

    /// Changes the tokens that haven't expired, dropping the rest. Blocking.
    fn change(&self, change: impl FnOnce(&mut Vec<Token>)) -> std::io::Result<()> {
        self.doc.change(|data| {
            data.tokens.retain(|t| self.live(t));
            change(&mut data.tokens);
            Ok(())
        })
    }

    /// Makes a token for `user` and returns its secret. Blocking.
    pub fn issue(
        &self,
        user: UserId,
        label: &str,
        lifetime: Option<Duration>,
    ) -> std::io::Result<String> {
        let secret = secret::token();
        let created = unix_secs(self.clock.now());
        let token = Token {
            id: secret::token16(),
            user,
            label: clean_label(label),
            created,
            expires: lifetime.map(|l| created.saturating_add(l.as_secs())),
            digest: secret::digest(&secret),
        };
        self.change(|tokens| tokens.push(token))?;
        Ok(secret)
    }

    /// Ends the token `id` of `user`, if there is one. Blocking.
    pub fn revoke(&self, user: &UserId, id: &str) -> std::io::Result<()> {
        self.change(|tokens| tokens.retain(|t| t.user != *user || t.id != id))
    }

    /// Ends every token of `user`. Blocking.
    pub fn revoke_all(&self, user: &UserId) -> std::io::Result<()> {
        self.change(|tokens| tokens.retain(|t| t.user != *user))
    }

    /// The working tokens of `user`, oldest first.
    pub fn of(&self, user: &UserId) -> Vec<Token> {
        self.doc
            .read()
            .tokens
            .iter()
            .filter(|t| t.user == *user && self.live(t))
            .cloned()
            .collect()
    }

    /// The account whose token `secret` is. Compared by hash, so timing says
    /// nothing useful about the secret.
    pub fn check(&self, secret: &str) -> Option<UserId> {
        let digest = secret::digest(secret);
        self.doc
            .read()
            .tokens
            .iter()
            .find(|t| t.digest == digest && self.live(t))
            .map(|t| t.user.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::users::tests::{ManualClock, clock};

    const HOUR: Duration = Duration::from_secs(3600);

    #[test]
    fn tokens_expire_survive_a_restart_and_are_only_stored_hashed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::open(tmp.path()).unwrap();
        let (now, t): (_, Arc<ManualClock>) = clock();
        let tokens = Tokens::open(dir.clone(), Arc::clone(&now)).unwrap();
        let (a, b) = (UserId::random(), UserId::random());
        let forever = tokens.issue(a.clone(), " Phone\n", None).unwrap();
        let short = tokens.issue(a.clone(), "Script", Some(HOUR)).unwrap();
        let other = tokens.issue(b.clone(), "TV", None).unwrap();
        let file = std::fs::read_to_string(tmp.path().join(FILE)).unwrap();
        assert!(!file.contains(&forever) && file.contains("\"Phone\""));

        let tokens = Tokens::open(dir, now).unwrap();
        assert_eq!(tokens.check(&short), Some(a.clone()));
        t.advance(HOUR);
        assert_eq!(tokens.check(&short), None, "expired");
        assert_eq!(tokens.check(&forever), Some(a.clone()));
        assert_eq!(tokens.check(""), None);

        // Nobody ends someone else's token.
        let id = tokens.of(&b)[0].id.clone();
        tokens.revoke(&a, &id).unwrap();
        assert_eq!(tokens.check(&other), Some(b.clone()));
        tokens.revoke(&b, &id).unwrap();
        assert_eq!(tokens.check(&other), None);
        tokens.revoke_all(&a).unwrap();
        assert!(tokens.of(&a).is_empty());
        assert_eq!(tokens.check(&forever), None);
    }
}
