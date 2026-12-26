# Authentication

Accounts, logins, sessions, guest passes and signed links live in their own
crate, [`crates/vaultauth`](../crates/vaultauth/src/lib.rs), kept apart from
the app so the whole thing can be swapped for single sign-on later (#46; each
account already has a field for a linked sign-on subject). The crate decides
**who** is asking. What they may **see** is the app's decision
(see [HTTP](http.md#route-groups)), except that vaultauth refuses its own
admin pages to non-admins.

## What the app sees

* `Auth::routes()`: `/login`, `/logout`, `/setup/{token}`, `/account`,
  `/admin/users`, `/pass` and `/admin/passes`.
* `Auth::wrap()`: the layers that refuse cross-site writes (CSRF) and put an
  `Identity` into every request.
* `Identity`, also an extractor: `Stranger`, `Guest { pass }` or
  `User { id, admin }`.
* `Auth::users()`, to ask whether an account still exists and what it is
  called, and `Auth::media_links()` to verify signed links.
* Hooks: `on_account_removed` (the app deletes that user's data) and
  `account_section` (the app adds the Preferences section to `/account`).

```mermaid
flowchart TD
    req(["Request"]) --> bearer{"Authorization:<br/>Bearer?"}
    bearer -- "yes, a live token" --> user
    bearer -- "yes, a bad one" --> refused["401"]
    bearer -- no --> cookie{"Which cookie?"}
    cookie -- "session cookie" --> logins{"token hash in<br/>the login table,<br/>used within SESSION_TTL?"}
    cookie -- "guest cookie" --> pass{"pass exists,<br/>not expired,<br/>secret matches?"}
    cookie -- none --> stranger["Stranger"]
    logins -- yes --> user["User { id, admin }"]
    logins -- no --> stranger
    pass -- yes --> guest["Guest { pass }"]
    pass -- no --> stranger
    stranger -. "media route with a<br/>valid signed link" .-> asuser["answered as the<br/>link's user (app side)"]
```

## Accounts

`STATE_DIR/auth/users.json` holds, per account, a random ID, the username,
the role, the Argon2id password hash (`password-auth`) and the sign-on
subject. Nothing else about a person is kept anywhere, and all per-user data
elsewhere is keyed by the random ID.

New accounts and password resets go through **setup links**: an admin gets a
one-time `/setup/<token>` link, valid for `SETUP_LINK_TTL`, and only the
token's SHA-256 is stored. The **first admin** has two ways in: a setup link
logged at startup that only works from loopback with no forwarding headers,
or `lewdex create-admin` ([`src/cli.rs`](../src/cli.rs)) while the server is
stopped.

`PASSWORD_LOGIN` (`all`, `admins` or `off`) says who may log in with a
password at all, which is there for when sign-on arrives.

**Admins are trusted with users' private data.** A password reset hands the
admin a setup link for that account, so an admin can log in as any user and
read their log and watch history. Those files (`STATE_DIR/users/<id>/`) are
not encrypted at rest; they rely on file modes (0600 in 0700 folders). This
is a deliberate choice (security audit SEC-5, #199), not an oversight: keep
it in mind before adding anything that promises privacy from admins.

## Sessions

The session cookie holds a random login token minted at login (never one the
browser had before, so there is no session fixation). The table of live
logins is kept by the token's SHA-256, with the account ID, a rough device
label from the User-Agent ("Firefox on Linux"), and when it started and was
last used, in `auth/sessions.bin` + `sessions.log` (a `vaultfile` journal), so
a restart logs nobody out. A session ends after `SESSION_TTL` without a
request, `ABSOLUTE_SESSION_TTL` (90 days) after its login however much it is
used (the renewed cookie never outlives that), or when its token is dropped: "Log out", "Log out everywhere", a
password change (which drops the account's other sessions) or a removed
account.

The cookies (`__Host-lewdex_session`, `__Host-lewdex_guest` and
`__Host-lewdex_device`) are `HttpOnly`, `SameSite=Lax`, `Secure`, `Path=/`
and have no `Domain`. The `__Host-` prefix makes browsers hold them to that,
so another host under the same domain can't plant or overwrite one. Browsers
still accept `Secure` cookies, prefixed ones included, on `http://localhost`.

**Throttling** ([`throttle.rs`](../crates/vaultauth/src/throttle.rs)): failed
logins (and wrong current passwords on the account page) are delayed per
account from one client address, and per address, in memory only. The first
three are free; then 1 s, doubling, up to 15 minutes. A delay always runs
out, a success clears that account's count from that address, and an unknown
username takes the same path as a wrong password. Failures from one address
never delay another's attempts on the same account.

Each account also has a loose ceiling, `LOGIN_FAILURES_PER_HOUR` (100),
counted from anywhere in an hour-long window that starts at its first failure
and that nothing extends. Past it, only a **known device** may try until the
window ends: a browser holding the `__Host-lewdex_device` cookie for that
account, set at every login, holding the user ID, an expiry a year out and an
HMAC tag under `link.key` with its own domain label. The cookie does nothing
else.

## App tokens

A user makes a token on `/account` for a program that isn't the browser (see
the [JSON API](api.md)). `auth/tokens.json` holds its ID, account, label,
creation and expiry times, and the SHA-256 of the 256-bit secret, which is
shown once ([`tokens.rs`](../crates/vaultauth/src/tokens.rs)).

`Authorization: Bearer <token>` gives a request the account's own `Identity`,
admin role included. The token decides alone: the request's cookies are
dropped before anything reads them, and a bad token is a 401 rather than a
stranger. That is also why such a request may skip the CSRF check. It is not
a session, so vaultauth's own pages (`/account`, `/admin/users`,
`/admin/passes`) don't accept it: a leaked token can't make another token,
change the password or make accounts.

A token ends when it is revoked or expires, and all of an account's end with
"Log out everywhere", a new password (changed or set through a setup link) or
the account.

## Guest passes

A pass is an ID, a label, its creation and expiry times, and the SHA-256 of a
256-bit random secret, in `auth/passes.json`. The link `/pass#<id>.<secret>`
is shown once and never stored, so a leaked `passes.json` can't be turned into
working links. The secret is in the URL fragment, which browsers never send,
so it stays out of request logs here and at any proxy: `GET /pass` is a page
whose script (`/pass.js`) clears the fragment with `history.replaceState` and
POSTs the ID and secret to `/pass`, which sets a guest cookie holding them,
checked against the store on every request, so revoking a pass ends it for
every browser at once. Nothing about who uses a pass is kept.

## Signed media links

"Share link" mints the file's ordinary URL plus
`?exp=<unix seconds>&u=<user id>&sig=<tag>`
([`links.rs`](../crates/vaultauth/src/links.rs)). The tag is HMAC-SHA256
under a random key in `auth/link.key`, over a domain label, the library path,
the expiry, the user ID and the user's **link epoch**, each length-prefixed.
Minting stores nothing. The epoch is a counter on the account, not in the
link: "Revoke my shared links", "Log out everywhere" and a new password
(changed or set through a setup link) raise it, which ends every link the
user minted before.

On use, the app's `media` gate verifies the tag and that the user still
exists, then answers as that user, so `LibPath` checks the user can still see
the file. The request's `Identity` stays `Stranger`, so rate limits still
apply. Deleting `link.key` and restarting ends every link.

"Share my log" on `/me/log` mints `/log/shared?exp=…&u=…&sig=…` the same
way, under its own domain label and without a path, so a file link never
opens a log or the other way round. `/log/shared` is a `public` route that
checks the link itself (404 otherwise) and renders the user's log as that
user sees the library: each entry's time and, for files the user can still
see, the title. It never links to the files, so it shares no media.

## Client addresses

[`client.rs`](../crates/vaultauth/src/client.rs): the client is the TCP peer,
or, when the peer is in `TRUSTED_PROXIES`, the address that proxy says it
forwarded for, reading `X-Forwarded-For` from the right and stopping at the
first address that isn't a trusted proxy. Addresses live only in memory.
