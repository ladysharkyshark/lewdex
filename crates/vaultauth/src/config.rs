//! Settings. The app reads them from its environment and passes them in.

use std::{sync::Arc, time::Duration};

use vaultclock::{Clock, SystemClock};

/// Who may log in with a password (`PASSWORD_LOGIN`).
/// `all`, `admins` or `off`, case-insensitive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, strum::EnumString)]
#[strum(serialize_all = "lowercase", ascii_case_insensitive)]
pub enum PasswordLogin {
    /// Everyone (`all`, the default).
    #[default]
    All,
    /// Admins only (`admins`): the others use single sign-on.
    Admins,
    /// Nobody (`off`).
    Off,
}

impl PasswordLogin {
    /// May an account with this role log in with a password?
    pub fn allows(self, admin: bool) -> bool {
        match self {
            PasswordLogin::All => true,
            PasswordLogin::Admins => admin,
            PasswordLogin::Off => false,
        }
    }
}

/// Everything [`crate::Auth`] can be configured with.
#[derive(Clone)]
pub struct Config {
    /// `SESSION_TTL`: a session ends after this long without a request.
    pub session_ttl: Duration,
    /// `ABSOLUTE_SESSION_TTL`: a session ends this long after its login,
    /// however much it is used.
    pub absolute_session_ttl: Duration,
    /// `SETUP_LINK_TTL`: how long a one-time setup link works.
    pub setup_link_ttl: Duration,
    /// `PASSWORD_LOGIN`.
    pub password_login: PasswordLogin,
    /// `GUEST_PASS_DEFAULT`, `GUEST_PASS_MIN` and `GUEST_PASS_MAX`.
    pub guest_pass: PassLifetimes,
    /// `MEDIA_LINK_TTL`: how long a signed media link works.
    pub media_link_ttl: Duration,
    /// `LOGIN_FAILURES_PER_HOUR`: failed password attempts on one account,
    /// from anywhere, before only browsers it logged in from before may try
    /// for the rest of the hour.
    pub login_failures_per_hour: u32,
    /// Mark the cookies `Secure`. Browsers still send such a cookie to
    /// `http://localhost`, so this is on everywhere; tests turn it off.
    /// Browsers refuse a `__Host-` cookie that isn't `Secure`.
    pub secure_cookie: bool,
    /// The clock.
    pub clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("session_ttl", &self.session_ttl)
            .field("absolute_session_ttl", &self.absolute_session_ttl)
            .field("setup_link_ttl", &self.setup_link_ttl)
            .field("password_login", &self.password_login)
            .field("guest_pass", &self.guest_pass)
            .field("media_link_ttl", &self.media_link_ttl)
            .field("login_failures_per_hour", &self.login_failures_per_hour)
            .field("secure_cookie", &self.secure_cookie)
            .finish_non_exhaustive()
    }
}

/// `SESSION_TTL` default: 30 days.
pub const SESSION_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// `ABSOLUTE_SESSION_TTL` default: 90 days.
pub const ABSOLUTE_SESSION_TTL: Duration = Duration::from_secs(90 * 24 * 60 * 60);
/// `SETUP_LINK_TTL` default: 48 hours.
pub const SETUP_LINK_TTL: Duration = Duration::from_secs(48 * 60 * 60);
/// `MEDIA_LINK_TTL` default: 24 hours.
pub const MEDIA_LINK_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a guest pass may last. The admin picks a lifetime per pass,
/// pre-filled with `default` and clamped between `min` and `max`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PassLifetimes {
    /// `GUEST_PASS_DEFAULT`, 14 days.
    pub default: Duration,
    /// `GUEST_PASS_MIN`, 1 hour.
    pub min: Duration,
    /// `GUEST_PASS_MAX`, 90 days.
    pub max: Duration,
}

impl Default for PassLifetimes {
    fn default() -> PassLifetimes {
        PassLifetimes {
            default: Duration::from_secs(14 * 24 * 60 * 60),
            min: Duration::from_secs(60 * 60),
            max: Duration::from_secs(90 * 24 * 60 * 60),
        }
    }
}

impl PassLifetimes {
    /// `wanted`, brought within the bounds.
    pub fn clamp(&self, wanted: Duration) -> Duration {
        wanted.clamp(self.min, self.max)
    }
}

impl Default for Config {
    fn default() -> Config {
        Config {
            session_ttl: SESSION_TTL,
            absolute_session_ttl: ABSOLUTE_SESSION_TTL,
            setup_link_ttl: SETUP_LINK_TTL,
            password_login: PasswordLogin::All,
            guest_pass: PassLifetimes::default(),
            media_link_ttl: MEDIA_LINK_TTL,
            login_failures_per_hour: crate::throttle::CEILING,
            secure_cookie: true,
            clock: Arc::new(SystemClock),
        }
    }
}
