//! Page bodies. The app's [`crate::PageFn`] wraps them in its layout.

use std::time::SystemTime;

use maud::{Html, html};

use crate::{Account, sessions::Login};

/// Shortest password accepted (NIST SP 800-63B's minimum).
pub const MIN_PASSWORD: usize = 8;
/// Longest password accepted, in bytes: Argon2 takes any length, but a
/// megabyte-long one is only a way to waste CPU.
pub const MAX_PASSWORD: usize = 256;

pub(crate) fn when(t: SystemTime) -> String {
    let secs = t
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let Ok(t) = time::OffsetDateTime::from_unix_timestamp(i64::try_from(secs).unwrap_or(0)) else {
        return String::new();
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02} UTC",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute()
    )
}

fn error(message: Option<&str>) -> Html {
    html! {
        @if let Some(m) = message { p.auth-error role="alert" { (m) } }
    }
}

fn notice(message: Option<&str>) -> Html {
    html! {
        @if let Some(m) = message { p.auth-notice role="status" { (m) } }
    }
}

pub(crate) fn login(next: &str, message: Option<&str>, no_accounts: bool) -> Html {
    html! {
        section.auth {
            h1 { "Log in" }
            (error(message))
            @if no_accounts {
                p { "There are no accounts yet. The server's log has a one-time link for creating the first admin; open it on the server's own machine." }
            } @else {
                form method="post" action="/login" {
                    input type="hidden" name="next" value=(next);
                    label { "Username" input name="username" autocomplete="username" required autofocus maxlength="32"; }
                    label { "Password" input type="password" name="password" autocomplete="current-password" required maxlength=(MAX_PASSWORD); }
                    button type="submit" { "Log in" }
                }
            }
        }
    }
}

fn new_password_fields() -> Html {
    html! {
        label { "Password" input type="password" name="password" autocomplete="new-password" required minlength=(MIN_PASSWORD) maxlength=(MAX_PASSWORD); }
        label { "Password again" input type="password" name="confirm" autocomplete="new-password" required minlength=(MIN_PASSWORD) maxlength=(MAX_PASSWORD); }
    }
}

pub(crate) fn first_admin(token: &str, message: Option<&str>) -> Html {
    html! {
        section.auth {
            h1 { "Create the first admin" }
            (error(message))
            form method="post" action={ "/setup/" (token) } {
                label { "Username" input name="username" autocomplete="username" required autofocus maxlength="32" pattern="[A-Za-z0-9._\\-]{1,32}"; }
                (new_password_fields())
                button type="submit" { "Create account" }
            }
        }
    }
}

pub(crate) fn setup(token: &str, username: &str, message: Option<&str>) -> Html {
    html! {
        section.auth {
            h1 { "Choose a password" }
            p { "For the account " strong { (username) } "." }
            (error(message))
            form method="post" action={ "/setup/" (token) } {
                input type="hidden" name="username" value=(username) autocomplete="username";
                (new_password_fields())
                button type="submit" { "Set password" }
            }
        }
    }
}

pub(crate) fn message(title: &str, text: &str) -> Html {
    html! {
        section.auth {
            h1 { (title) }
            p { (text) }
            p { a href="/" { "Back to the start" } }
        }
    }
}

/// One row of the account page's session list.
pub(crate) struct SessionRow<'a> {
    pub handle: &'a str,
    pub login: &'a Login,
    pub current: bool,
}

pub(crate) fn account(
    account: &Account,
    sessions: &[SessionRow<'_>],
    error_text: Option<&str>,
    notice_text: Option<&str>,
) -> Html {
    html! {
        section.auth.account {
            h1 { "Account" }
            p { "Logged in as " strong { (account.username) } @if account.is_admin() { " (admin)" } "." }
            (error(error_text))
            (notice(notice_text))
            h2 { "Sessions" }
            table.sessions {
                thead { tr { th { "Device" } th { "Logged in" } th { "Last seen" } th {} } }
                tbody {
                    @for s in sessions {
                        tr {
                            td { (s.login.device) @if s.current { " (this one)" } }
                            td { (when(s.login.created)) }
                            td { (when(s.login.last_seen)) }
                            td {
                                form method="post" action="/account/sessions/end" {
                                    input type="hidden" name="session" value=(s.handle);
                                    button type="submit" { "Log out" }
                                }
                            }
                        }
                    }
                }
            }
            form method="post" action="/account/sessions/end-all" {
                button type="submit" { "Log out everywhere" }
            }
            h2 { "Change password" }
            form method="post" action="/account/password" {
                input type="hidden" name="username" value=(account.username) autocomplete="username";
                label { "Current password" input type="password" name="current" autocomplete="current-password" required maxlength=(MAX_PASSWORD); }
                (new_password_fields())
                button type="submit" { "Change password" }
            }
            form method="post" action="/logout" {
                button type="submit" { "Log out" }
            }
        }
    }
}

pub(crate) fn admin_users(
    me: &Account,
    accounts: &[Account],
    pending: &[crate::UserId],
    error_text: Option<&str>,
    link: Option<(&str, &str)>,
) -> Html {
    html! {
        section.auth.admin-users {
            h1 { "Accounts" }
            p { a href="/admin/passes" { "Guest passes" } }
            (error(error_text))
            @if let Some((username, path)) = link {
                p.auth-notice role="status" {
                    "Send this one-time link to " strong { (username) } " so they can choose a password. It is shown only now. "
                    a.setup-link href=(path) { (path) }
                }
            }
            table.accounts {
                thead { tr { th { "Username" } th { "Role" } th { "Password" } th {} } }
                tbody {
                    @for a in accounts {
                        @let id = a.id.as_str();
                        tr {
                            td { (a.username) @if a.id == me.id { " (you)" } }
                            td { @if a.is_admin() { "admin" } @else { "user" } }
                            td {
                                @if pending.contains(&a.id) { "setup link sent" }
                                @else if a.password_hash.is_some() { "set" }
                                @else { "none" }
                            }
                            td.row-actions {
                                form method="post" action={ "/admin/users/" (id) "/reset" } {
                                    button type="submit" { "New setup link" }
                                }
                                form method="post" action={ "/admin/users/" (id) "/role" } {
                                    @if a.is_admin() {
                                        input type="hidden" name="role" value="user";
                                        button type="submit" { "Make user" }
                                    } @else {
                                        input type="hidden" name="role" value="admin";
                                        button type="submit" { "Make admin" }
                                    }
                                }
                                form method="post" action={ "/admin/users/" (id) "/remove" } {
                                    button type="submit" { "Remove" }
                                }
                            }
                        }
                    }
                }
            }
            h2 { "New account" }
            form method="post" action="/admin/users" {
                label { "Username" input name="username" required maxlength="32" pattern="[A-Za-z0-9._\\-]{1,32}"; }
                label { "Role"
                    select name="role" {
                        option value="user" selected { "user" }
                        option value="admin" { "admin" }
                    }
                }
                button type="submit" { "Create and get a setup link" }
            }
        }
    }
}

/// A duration as the largest whole unit that fits: "14 days", "3 hours".
pub(crate) fn span(d: std::time::Duration) -> String {
    let s = d.as_secs();
    let (n, unit) = if s >= 86_400 {
        (s / 86_400, "day")
    } else if s >= 3600 {
        (s / 3600, "hour")
    } else {
        (s / 60, "minute")
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

pub(crate) fn admin_passes(
    passes: &[crate::Pass],
    bounds: crate::PassLifetimes,
    now: u64,
    error_text: Option<&str>,
    issued: Option<(&crate::Pass, &str)>,
) -> Html {
    let at = |unix: u64| when(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(unix));
    let days = bounds.default.as_secs().is_multiple_of(86_400);
    let (amount, unit) = if days {
        (bounds.default.as_secs() / 86_400, "days")
    } else {
        (bounds.default.as_secs().div_ceil(3600), "hours")
    };
    html! {
        section.auth.admin-passes {
            h1 { "Guest passes" }
            p { a href="/admin/users" { "Accounts" } }
            p {
                "A guest pass lets whoever opens its link browse, stream and search read-only, without an account, until it expires or you revoke it. Guests can't download, edit or rate."
            }
            (error(error_text))
            @if let Some((pass, path)) = issued {
                p.auth-notice role="status" {
                    "Send this link for " strong { (pass.label) } ". It works until " (at(pass.expires)) " and is shown only now. "
                    a.pass-link href=(path) { (path) }
                }
            }
            @if passes.is_empty() {
                p { "No guest passes are active." }
            } @else {
                table.passes {
                    thead { tr { th { "Label" } th { "Created" } th { "Expires" } th {} } }
                    tbody {
                        @for p in passes {
                            tr {
                                td { (p.label) }
                                td { (at(p.created)) }
                                td { (at(p.expires)) " (in " (span(std::time::Duration::from_secs(p.expires.saturating_sub(now)))) ")" }
                                td.row-actions {
                                    form method="post" action={ "/admin/passes/" (p.id) "/revoke" } {
                                        button type="submit" { "Revoke" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            h2 { "New guest pass" }
            form method="post" action="/admin/passes" {
                label { "Label" input name="label" maxlength="80" placeholder="Who it's for"; }
                label { "Lasts"
                    input name="amount" type="number" min="1" step="1" required value=(amount);
                    select name="unit" {
                        option value="hours" selected[unit == "hours"] { "hours" }
                        option value="days" selected[unit == "days"] { "days" }
                    }
                }
                p.hint { "Between " (span(bounds.min)) " and " (span(bounds.max)) "; anything outside is brought within." }
                button type="submit" { "Create and get a link" }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn spans_use_the_largest_whole_unit() {
        let s = std::time::Duration::from_secs;
        assert_eq!(super::span(s(14 * 86_400)), "14 days");
        assert_eq!(super::span(s(86_400 + 7200)), "1 day");
        assert_eq!(super::span(s(3600)), "1 hour");
        assert_eq!(super::span(s(120)), "2 minutes");
    }

    #[test]
    fn times_are_utc_minutes() {
        let t = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        assert_eq!(super::when(t), "2027-01-15 08:00 UTC");
    }
}
