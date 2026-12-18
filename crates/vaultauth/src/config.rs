//! Settings, from the environment.

use std::{sync::Arc, time::Duration, time::SystemTime};

/// Who may log in with a password (`PASSWORD_LOGIN`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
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
    /// `all`, `admins` or `off`, case-insensitive.
    pub fn parse(s: &str) -> Option<PasswordLogin> {
        match s.trim().to_ascii_lowercase().as_str() {
            "all" => Some(PasswordLogin::All),
            "admins" => Some(PasswordLogin::Admins),
            "off" => Some(PasswordLogin::Off),
            _ => None,
        }
    }

    /// May an account with this role log in with a password?
    pub fn allows(self, admin: bool) -> bool {
        match self {
            PasswordLogin::All => true,
            PasswordLogin::Admins => admin,
            PasswordLogin::Off => false,
        }
    }
}

/// The wall clock; tests swap it.
pub type Now = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// Everything [`crate::Auth`] can be configured with.
#[derive(Clone)]
pub struct Config {
    /// `SESSION_TTL`: a session ends after this long without a request.
    pub session_ttl: Duration,
    /// `SETUP_LINK_TTL`: how long a one-time setup link works.
    pub setup_link_ttl: Duration,
    /// `PASSWORD_LOGIN`.
    pub password_login: PasswordLogin,
    /// `GUEST_PASS_DEFAULT`, `GUEST_PASS_MIN` and `GUEST_PASS_MAX`.
    pub guest_pass: PassLifetimes,
    /// `MEDIA_LINK_TTL`: how long a signed media link works.
    pub media_link_ttl: Duration,
    /// Mark the session cookie `Secure`. Browsers still send such a cookie
    /// to `http://localhost`, so this is on everywhere; tests turn it off.
    pub secure_cookie: bool,
    /// The clock.
    pub now: Now,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("session_ttl", &self.session_ttl)
            .field("setup_link_ttl", &self.setup_link_ttl)
            .field("password_login", &self.password_login)
            .field("guest_pass", &self.guest_pass)
            .field("media_link_ttl", &self.media_link_ttl)
            .field("secure_cookie", &self.secure_cookie)
            .finish_non_exhaustive()
    }
}

/// `SESSION_TTL` default: 30 days.
pub const SESSION_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// `SETUP_LINK_TTL` default: 48 hours.
pub const SETUP_LINK_TTL: Duration = Duration::from_secs(48 * 60 * 60);
/// `MEDIA_LINK_TTL` default: 7 days.
pub const MEDIA_LINK_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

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
            setup_link_ttl: SETUP_LINK_TTL,
            password_login: PasswordLogin::All,
            guest_pass: PassLifetimes::default(),
            media_link_ttl: MEDIA_LINK_TTL,
            secure_cookie: true,
            now: Arc::new(SystemTime::now),
        }
    }
}

impl Config {
    /// From `SESSION_TTL`, `SETUP_LINK_TTL` and `PASSWORD_LOGIN`; anything
    /// unset or invalid keeps its default (and an invalid value is logged).
    pub fn from_env() -> Config {
        let var = |name: &str| std::env::var(name).ok();
        Config::from_vars(var)
    }

    /// [`Config::from_env`] with the variables looked up by `var`.
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Config {
        let mut config = Config::default();
        let duration = |name: &str, default: Duration| {
            match var(name) {
            Some(v) => parse_duration(&v).unwrap_or_else(|| {
                tracing::warn!(var = name, value = %v, default_s = default.as_secs(), "ignoring invalid duration (use e.g. 3600, 90m, 48h or 30d)");
                default
            }),
            None => default,
        }
        };
        config.session_ttl = duration("SESSION_TTL", SESSION_TTL);
        config.setup_link_ttl = duration("SETUP_LINK_TTL", SETUP_LINK_TTL);
        config.media_link_ttl = duration("MEDIA_LINK_TTL", MEDIA_LINK_TTL);
        let d = PassLifetimes::default();
        let (min, max) = (
            duration("GUEST_PASS_MIN", d.min),
            duration("GUEST_PASS_MAX", d.max),
        );
        let (min, max) = if min <= max {
            (min, max)
        } else {
            tracing::warn!(
                min_s = min.as_secs(),
                max_s = max.as_secs(),
                "GUEST_PASS_MIN is above GUEST_PASS_MAX; using the defaults for both"
            );
            (d.min, d.max)
        };
        config.guest_pass = PassLifetimes {
            default: duration("GUEST_PASS_DEFAULT", d.default).clamp(min, max),
            min,
            max,
        };
        if let Some(v) = var("PASSWORD_LOGIN") {
            config.password_login = PasswordLogin::parse(&v).unwrap_or_else(|| {
                tracing::warn!(value = %v, "ignoring invalid PASSWORD_LOGIN (all, admins or off)");
                PasswordLogin::All
            });
        }
        config
    }
}

/// `90` (seconds), `90s`, `15m`, `48h` or `30d`; at least a minute, at most
/// ten years.
pub fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    let (number, unit) = match s.find(|c: char| !c.is_ascii_digit()) {
        Some(i) => (&s[..i], s[i..].trim()),
        None => (s, "s"),
    };
    let scale = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        _ => return None,
    };
    let secs = number.parse::<u64>().ok()?.checked_mul(scale)?;
    (60..=10 * 366 * 24 * 60 * 60)
        .contains(&secs)
        .then(|| Duration::from_secs(secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("3600"), Some(Duration::from_secs(3600)));
        assert_eq!(parse_duration(" 90m "), Some(Duration::from_secs(5400)));
        assert_eq!(parse_duration("48h"), Some(SETUP_LINK_TTL));
        assert_eq!(parse_duration("30d"), Some(SESSION_TTL));
        for bad in [
            "",
            "d",
            "5",
            "59s",
            "1w",
            "-1h",
            "1.5h",
            "99999999999999999999d",
        ] {
            assert_eq!(parse_duration(bad), None, "{bad}");
        }
    }

    #[test]
    fn from_vars() {
        let c = Config::from_vars(|name| {
            match name {
                "SESSION_TTL" => Some("7d"),
                "SETUP_LINK_TTL" => Some("junk"),
                "PASSWORD_LOGIN" => Some("Admins"),
                _ => None,
            }
            .map(str::to_owned)
        });
        assert_eq!(c.session_ttl, Duration::from_secs(7 * 86400));
        assert_eq!(c.setup_link_ttl, SETUP_LINK_TTL);
        assert_eq!(c.password_login, PasswordLogin::Admins);
        let c = Config::from_vars(|_| Some("off".into()));
        assert_eq!(c.password_login, PasswordLogin::Off);
        assert_eq!(c.session_ttl, SESSION_TTL);
    }

    #[test]
    fn guest_pass_lifetimes_and_media_links() {
        let vars = |pairs: &'static [(&'static str, &'static str)]| {
            Config::from_vars(move |name| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| (*v).to_owned())
            })
        };
        let c = vars(&[]);
        assert_eq!(c.guest_pass, PassLifetimes::default());
        assert_eq!(c.media_link_ttl, MEDIA_LINK_TTL);
        let h = |n: u64| Duration::from_secs(n * 3600);
        let c = vars(&[
            ("GUEST_PASS_MIN", "2h"),
            ("GUEST_PASS_MAX", "7d"),
            ("GUEST_PASS_DEFAULT", "30d"),
            ("MEDIA_LINK_TTL", "1d"),
        ]);
        assert_eq!(c.guest_pass.min, h(2));
        assert_eq!(c.guest_pass.max, h(168));
        assert_eq!(c.guest_pass.default, h(168), "default clamped to max");
        assert_eq!(c.guest_pass.clamp(Duration::from_secs(1)), h(2));
        assert_eq!(c.guest_pass.clamp(h(1000)), h(168));
        assert_eq!(c.media_link_ttl, h(24));
        let c = vars(&[("GUEST_PASS_MIN", "9d"), ("GUEST_PASS_MAX", "1d")]);
        assert_eq!(c.guest_pass, PassLifetimes::default(), "min above max");
        let c = vars(&[("GUEST_PASS_DEFAULT", "soon"), ("MEDIA_LINK_TTL", "x")]);
        assert_eq!(c.guest_pass, PassLifetimes::default());
        assert_eq!(c.media_link_ttl, MEDIA_LINK_TTL);
    }

    #[test]
    fn password_login_policy() {
        assert!(PasswordLogin::All.allows(false));
        assert!(PasswordLogin::Admins.allows(true) && !PasswordLogin::Admins.allows(false));
        assert!(!PasswordLogin::Off.allows(true));
        assert_eq!(PasswordLogin::parse("nope"), None);
    }
}
