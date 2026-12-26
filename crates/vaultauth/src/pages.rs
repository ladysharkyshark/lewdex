//! Page bodies. The app's [`crate::PageFn`] wraps them in its layout.

use std::time::SystemTime;

use maud::{Html, html};

use crate::{Account, sessions::Login, tokens::Token};

/// Shortest password accepted (NIST SP 800-63B's minimum).
pub const MIN_PASSWORD: usize = 8;
/// Longest password accepted, in bytes: Argon2 takes any length, but a
/// megabyte-long one is only a way to waste CPU.
pub const MAX_PASSWORD: usize = 256;

pub(crate) fn when(t: SystemTime) -> String {
    let secs = vaultclock::unix_secs(t);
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

/// A Material Symbols icon, from the app's Beer CSS icon font. Decorative:
/// the text beside it carries the meaning.
fn icon(name: &str) -> Html {
    html! { i aria-hidden="true" { (name) } }
}

fn error(message: Option<&str>) -> Html {
    html! {
        @if let Some(m) = message {
            div.auth-alert.error-container role="alert" { (icon("error")) span { (m) } }
        }
    }
}

fn notice(message: Option<&str>) -> Html {
    html! {
        @if let Some(m) = message {
            div.auth-alert.secondary-container role="status" { (icon("check_circle")) span { (m) } }
        }
    }
}

/// A one-time link shown to an admin: the text around it, then the link.
fn link_notice(text: Html, path: &str) -> Html {
    html! {
        div.auth-alert.secondary-container role="status" {
            (icon("link"))
            div {
                p.no-margin { (text) }
                a.auth-link href=(path) { (path) }
            }
        }
    }
}

/// A Beer outlined text field with a floating label. `input` must carry
/// `id` and `placeholder=" "`: without Beer's JavaScript, the label stays
/// up only while the placeholder isn't shown.
fn field(id: &str, label: &str, input: Html, help: Option<&str>) -> Html {
    html! {
        div.field.label.border {
            (input)
            label for=(id) { (label) }
            @if let Some(h) = help { output { (h) } }
        }
    }
}

fn submit(text: &str) -> Html {
    html! { button.responsive.auth-submit type="submit" { (text) } }
}

/// The narrow card that the login and setup pages sit in.
fn card(title: &str, body: Html) -> Html {
    html! {
        article.auth-card.border {
            h1 { (title) }
            (body)
        }
    }
}

/// A button that asks before it posts `action`: a Beer dialog opened as a
/// popover, so it needs no JavaScript.
fn confirm(id: &str, label: &str, question: &str, detail: &str, action: &str) -> Html {
    html! {
        button.border.small.error-text type="button" popovertarget=(id) { (label) }
        dialog #(id) popover {
            h2.auth-dialog-title { (question) }
            p { (detail) }
            div.row.right-align {
                button.transparent type="button" popovertarget=(id) popovertargetaction="hide" { "Cancel" }
                form method="post" action=(action) {
                    button.error type="submit" { (label) }
                }
            }
        }
    }
}

pub(crate) fn login(next: &str, message: Option<&str>, no_accounts: bool) -> Html {
    card(
        "Log in",
        html! {
            (error(message))
            @if no_accounts {
                p { "There are no accounts yet. The server's log has a one-time link for creating the first admin; open it on the server's own machine." }
            } @else {
                form method="post" action="/login" {
                    input type="hidden" name="next" value=(next);
                    (field("username", "Username", html! {
                        input #username name="username" placeholder=" " autocomplete="username" required autofocus maxlength="32";
                    }, None))
                    (field("password", "Password", html! {
                        input #password type="password" name="password" placeholder=" " autocomplete="current-password" required maxlength=(MAX_PASSWORD);
                    }, None))
                    (submit("Log in"))
                }
            }
        },
    )
}

fn new_password_fields() -> Html {
    html! {
        (field("password", "New password", html! {
            input #password type="password" name="password" placeholder=" " autocomplete="new-password" required minlength=(MIN_PASSWORD) maxlength=(MAX_PASSWORD);
        }, Some(&format!("At least {MIN_PASSWORD} characters"))))
        (field("confirm", "New password again", html! {
            input #confirm type="password" name="confirm" placeholder=" " autocomplete="new-password" required minlength=(MIN_PASSWORD) maxlength=(MAX_PASSWORD);
        }, None))
    }
}

fn username_field(autofocus: bool) -> Html {
    field(
        "username",
        "Username",
        html! {
            input #username name="username" placeholder=" " autocomplete="username" required autofocus[autofocus] maxlength="32" pattern="[A-Za-z0-9._\\-]{1,32}";
        },
        Some("Letters, digits, dots, dashes and underscores"),
    )
}

pub(crate) fn first_admin(token: &str, message: Option<&str>) -> Html {
    card(
        "Create the first admin",
        html! {
            (error(message))
            form method="post" action={ "/setup/" (token) } {
                (username_field(true))
                (new_password_fields())
                (submit("Create account"))
            }
        },
    )
}

pub(crate) fn setup(token: &str, username: &str, message: Option<&str>) -> Html {
    card(
        "Choose a password",
        html! {
            p { "For the account " strong { (username) } "." }
            (error(message))
            form method="post" action={ "/setup/" (token) } {
                input type="hidden" name="username" value=(username) autocomplete="username";
                (new_password_fields())
                (submit("Set password"))
            }
        },
    )
}

pub(crate) fn message(title: &str, text: &str) -> Html {
    card(
        title,
        html! {
            p { (text) }
            div.row.right-align {
                a.button.border href="/" { "Back to the start" }
            }
        },
    )
}

/// A new app token, on a page of its own: the only time it is shown.
pub(crate) fn new_token(token: &str) -> Html {
    card(
        "New app token",
        html! {
            p { "Copy it into the app now. It won't be shown again." }
            (field("token", "Token", html! {
                input #token value=(token) placeholder=" " readonly autofocus;
            }, None))
            div.row.right-align {
                a.button.border href="/account" { "Back to your account" }
            }
        },
    )
}

/// One row of the account page's session list.
pub(crate) struct SessionRow<'a> {
    pub handle: &'a str,
    pub login: &'a Login,
    pub current: bool,
}

pub(crate) fn account(
    account: &Account,
    app_sections: &Html,
    sessions: &[SessionRow<'_>],
    tokens: &[Token],
    error_text: Option<&str>,
    notice_text: Option<&str>,
) -> Html {
    html! {
        section.auth-page {
            div.row.auth-head {
                h1.max { "Account" }
                form method="post" action="/logout" {
                    button.border type="submit" { (icon("logout")) span { "Log out" } }
                }
            }
            p {
                "Logged in as " strong { (account.username) }
                @if account.is_admin() { " (admin)" } "."
            }
            (error(error_text))
            (notice(notice_text))
            (app_sections)
            h2 { "Sessions" }
            ul.list.border.auth-list {
                @for s in sessions {
                    li {
                        (icon(if s.current { "devices" } else { "computer" }))
                        div.max {
                            div { (s.login.device) @if s.current { " (this one)" } }
                            div.auth-sub {
                                "Logged in " (when(s.login.created)) " · last seen " (when(s.login.last_seen))
                            }
                        }
                        form method="post" action="/account/sessions/end" {
                            input type="hidden" name="session" value=(s.handle);
                            button.border.small type="submit" { "Log out" }
                        }
                    }
                }
            }
            form method="post" action="/account/sessions/end-all" {
                button.border type="submit" { (icon("logout")) span { "Log out everywhere" } }
            }
            h2 { "App tokens" }
            p.auth-sub { "A token lets another app use Lewdex as you, with everything you can see and do except managing accounts and guest passes. Logging out everywhere or changing your password ends them all." }
            @if !tokens.is_empty() {
                ul.list.border.auth-list {
                    @for t in tokens {
                        li {
                            (icon("key"))
                            div.max {
                                div { @if t.label.is_empty() { "Unnamed" } @else { (t.label) } }
                                div.auth-sub {
                                    "Made " (when(vaultclock::from_unix_secs(t.created)))
                                    @if let Some(at) = t.expires { " · expires " (when(vaultclock::from_unix_secs(at))) }
                                }
                            }
                            form method="post" action="/account/tokens/revoke" {
                                input type="hidden" name="token" value=(t.id);
                                button.border.small type="submit" { "Revoke" }
                            }
                        }
                    }
                }
            }
            form.auth-form method="post" action="/account/tokens" {
                (field("token-label", "App", html! {
                    input #token-label name="label" placeholder=" " required maxlength="80" autocomplete="off";
                }, Some("To tell your tokens apart")))
                (field("token-days", "Works for", html! {
                    select #token-days name="days" {
                        option value="0" { "Until revoked" }
                        option value="30" { "30 days" }
                        option value="365" { "1 year" }
                    }
                }, None))
                div.row.right-align { button type="submit" { "Make a token" } }
            }
            h2 { "Shared links" }
            p.auth-sub { "Links you made with \"Share link\" or \"Share my log\" work without a login until they expire. Logging out everywhere or changing your password ends them too." }
            form method="post" action="/account/links/revoke" {
                button.border type="submit" { (icon("link_off")) span { "Revoke my shared links" } }
            }
            h2 { "Change password" }
            form.auth-form method="post" action="/account/password" {
                input type="hidden" name="username" value=(account.username) autocomplete="username";
                (field("current", "Current password", html! {
                    input #current type="password" name="current" placeholder=" " autocomplete="current-password" required maxlength=(MAX_PASSWORD);
                }, None))
                (new_password_fields())
                div.row.right-align { button type="submit" { "Change password" } }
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
        section.auth-page {
            div.row.auth-head {
                h1.max { "Accounts" }
                a.button.border href="/admin/passes" { (icon("confirmation_number")) span { "Guest passes" } }
            }
            (error(error_text))
            @if let Some((username, path)) = link {
                (link_notice(html! {
                    "Send this one-time link to " strong { (username) } " so they can choose a password. It is shown only now."
                }, path))
            }
            ul.list.border.auth-list {
                @for a in accounts {
                    @let id = a.id.as_str();
                    li {
                        (icon(if a.is_admin() { "shield_person" } else { "person" }))
                        div.max {
                            div { strong { (a.username) } @if a.id == me.id { " (you)" } }
                            div.auth-sub {
                                @if a.is_admin() { "Admin" } @else { "User" }
                                " · password "
                                @if pending.contains(&a.id) { "setup link sent" }
                                @else if a.password_hash.is_some() { "set" }
                                @else { "none" }
                            }
                        }
                        div.auth-actions {
                            form method="post" action={ "/admin/users/" (id) "/reset" } {
                                button.border.small type="submit" { "New setup link" }
                            }
                            form method="post" action={ "/admin/users/" (id) "/role" } {
                                @if a.is_admin() {
                                    input type="hidden" name="role" value="user";
                                    button.border.small type="submit" { "Make user" }
                                } @else {
                                    input type="hidden" name="role" value="admin";
                                    button.border.small type="submit" { "Make admin" }
                                }
                            }
                            (confirm(
                                &format!("remove-{id}"),
                                "Remove",
                                &format!("Remove {}?", a.username),
                                "They are logged out everywhere, the links they shared stop working, and everything kept for the account goes with it. This can't be undone.",
                                &format!("/admin/users/{id}/remove"),
                            ))
                        }
                    }
                }
            }
            h2 { "New account" }
            form.auth-form method="post" action="/admin/users" {
                (username_field(false))
                (field("role", "Role", html! {
                    select #role name="role" {
                        option value="user" selected { "User" }
                        option value="admin" { "Admin" }
                    }
                }, None))
                div.row.right-align { button type="submit" { "Create and get a setup link" } }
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
    let at = |unix: u64| when(vaultclock::from_unix_secs(unix));
    let days = bounds.default.as_secs().is_multiple_of(86_400);
    let (amount, unit) = if days {
        (bounds.default.as_secs() / 86_400, "days")
    } else {
        (bounds.default.as_secs().div_ceil(3600), "hours")
    };
    let range = format!(
        "Between {} and {}; anything outside is brought within.",
        span(bounds.min),
        span(bounds.max)
    );
    html! {
        section.auth-page {
            div.row.auth-head {
                h1.max { "Guest passes" }
                a.button.border href="/admin/users" { (icon("group")) span { "Accounts" } }
            }
            p {
                "A guest pass lets whoever opens its link browse, stream and search read-only, without an account, until it expires or you revoke it. Guests can't download, edit or rate."
            }
            (error(error_text))
            @if let Some((pass, path)) = issued {
                (link_notice(html! {
                    "Send this link" @if !pass.label.is_empty() { " for " strong { (pass.label) } } ". It works until " (at(pass.expires)) " and is shown only now."
                }, path))
            }
            @if passes.is_empty() {
                p.auth-sub { "No guest passes are active." }
            } @else {
                ul.list.border.auth-list {
                    @for p in passes {
                        @let label = if p.label.is_empty() { "Unlabelled pass" } else { p.label.as_str() };
                        li {
                            (icon("confirmation_number"))
                            div.max {
                                div { strong { (label) } }
                                div.auth-sub {
                                    "Created " (at(p.created)) " · expires " (at(p.expires))
                                    " (in " (span(std::time::Duration::from_secs(p.expires.saturating_sub(now)))) ")"
                                }
                            }
                            div.auth-actions {
                                (confirm(
                                    &format!("revoke-{}", p.id),
                                    "Revoke",
                                    &format!("Revoke \u{201c}{label}\u{201d}?"),
                                    "Its link stops working at once, also for guests already browsing with it.",
                                    &format!("/admin/passes/{}/revoke", p.id),
                                ))
                            }
                        }
                    }
                }
            }
            h2 { "New guest pass" }
            form.auth-form method="post" action="/admin/passes" {
                (field("label", "Label", html! {
                    input #label name="label" maxlength="80" placeholder=" ";
                }, Some("Who it's for")))
                div.row.auth-lasts {
                    (field("amount", "Lasts", html! {
                        input #amount name="amount" type="number" min="1" step="1" required value=(amount) placeholder=" ";
                    }, Some(&range)))
                    (field("unit", "Unit", html! {
                        select #unit name="unit" {
                            option value="hours" selected[unit == "hours"] { "hours" }
                            option value="days" selected[unit == "days"] { "days" }
                        }
                    }, None))
                }
                div.row.right-align { button type="submit" { "Create and get a link" } }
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
        let t = vaultclock::from_unix_secs(1_800_000_000);
        assert_eq!(super::when(t), "2027-01-15 08:00 UTC");
    }
}
