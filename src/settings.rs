//! Every setting the server reads from its environment, in one place, with
//! one policy: a value that is set but can't be used stops startup with an
//! error naming the variable. Unset, or only whitespace, means the default.
//!
//! The README's settings tables list exactly the variables read here (a test
//! checks).

use std::{
    cell::RefCell, collections::BTreeSet, ffi::OsString, fmt, path::PathBuf, str::FromStr,
    sync::LazyLock, time::Duration,
};

use crate::{limits, recommend, sections::Visibility, security::AllowedHosts, thumbs};

/// One row of the README's settings tables, in the README's words.
#[derive(Debug)]
pub struct Documented {
    /// `A`, or `A` and `B` for a row of `A` / `B`.
    pub names: Vec<&'static str>,
    pub default: &'static str,
    pub meaning: &'static str,
}

/// Every setting the README documents, in its order: each table row whose
/// first cell is one or more `NAME`s. A test checks these are exactly the
/// variables [`Settings::from_vars`] reads, so `lewdex settings` can
/// print them.
pub fn documented() -> impl Iterator<Item = Documented> {
    include_str!("../README.md").lines().filter_map(|line| {
        let mut cells = line.strip_prefix('|')?.split('|').map(str::trim);
        let names = cells
            .next()?
            .split('/')
            .map(|name| name.trim().strip_prefix('`')?.strip_suffix('`'))
            .collect::<Option<Vec<_>>>()?;
        let is_name = |n: &&str| {
            !n.is_empty()
                && n.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        };
        if !names.iter().all(is_name) {
            return None;
        }
        Some(Documented {
            names,
            default: cells.next()?,
            meaning: cells.next()?,
        })
    })
}

/// A setting that is set but unusable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BadSetting {
    pub var: &'static str,
    pub value: String,
    pub why: String,
}

impl fmt::Display for BadSetting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}={:?}: {}", self.var, self.value, self.why)
    }
}

impl std::error::Error for BadSetting {}

impl From<BadSetting> for std::io::Error {
    fn from(e: BadSetting) -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, e)
    }
}

/// Where settings are looked up: the environment, or a map in tests.
/// Remembers every name asked for.
type Lookup<'a> = dyn Fn(&str) -> Option<OsString> + 'a;

pub struct Vars<'a> {
    get: Box<Lookup<'a>>,
    asked: RefCell<BTreeSet<&'static str>>,
}

impl fmt::Debug for Vars<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Vars")
            .field("asked", &self.asked)
            .finish_non_exhaustive()
    }
}

impl<'a> Vars<'a> {
    pub fn env() -> Vars<'static> {
        Vars::from_os(|name| std::env::var_os(name))
    }

    fn from_os(get: impl Fn(&str) -> Option<OsString> + 'a) -> Vars<'a> {
        Vars {
            get: Box::new(get),
            asked: RefCell::default(),
        }
    }

    #[cfg(test)]
    pub fn from_fn(get: impl Fn(&str) -> Option<String> + 'a) -> Vars<'a> {
        Vars::from_os(move |name| get(name).map(OsString::from))
    }

    #[cfg(test)]
    pub fn from_pairs(pairs: &[(&str, &str)]) -> Vars<'static> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        Vars::from_fn(move |name| {
            pairs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        })
    }

    fn raw(&self, var: &'static str) -> Option<OsString> {
        self.asked.borrow_mut().insert(var);
        (self.get)(var).filter(|v| !v.to_string_lossy().trim().is_empty())
    }

    /// The value, trimmed; `None` when unset or blank.
    pub fn text(&self, var: &'static str) -> Result<Option<String>, BadSetting> {
        match self.raw(var) {
            None => Ok(None),
            Some(v) => match v.into_string() {
                Ok(s) => Ok(Some(s.trim().to_owned())),
                Err(v) => Err(BadSetting {
                    var,
                    value: v.to_string_lossy().into_owned(),
                    why: "not valid UTF-8".into(),
                }),
            },
        }
    }

    /// `parse` of the value, or `default` when unset.
    pub fn get<T>(
        &self,
        var: &'static str,
        default: T,
        parse: impl FnOnce(&str) -> Result<T, String>,
    ) -> Result<T, BadSetting> {
        match self.text(var)? {
            None => Ok(default),
            Some(v) => parse(&v).map_err(|why| BadSetting { var, value: v, why }),
        }
    }

    /// A duration with a unit (`90s`, `15m`, `48h`, `30d`, `500ms`,
    /// `1h 30m`), within `min..=max`. A bare number is refused: seconds or
    /// minutes is too easy to get wrong.
    pub fn duration(
        &self,
        var: &'static str,
        default: Duration,
        min: Duration,
        max: Duration,
    ) -> Result<Duration, BadSetting> {
        self.get(var, default, |v| {
            let d = humantime::parse_duration(v).map_err(|e| e.to_string())?;
            if d < min || d > max {
                return Err(format!(
                    "must be from {} to {}",
                    humantime::format_duration(min),
                    humantime::format_duration(max)
                ));
            }
            Ok(d)
        })
    }

    /// A whole number above zero.
    pub fn count<T: FromStr + PartialOrd + Default>(
        &self,
        var: &'static str,
        default: T,
    ) -> Result<T, BadSetting> {
        self.get(var, default, |v| match v.parse::<T>() {
            Ok(n) if n > T::default() => Ok(n),
            _ => Err("expected a whole number above zero".to_owned()),
        })
    }

    /// `on`/`off` (or `1`/`0`, `true`/`false`, `yes`/`no`).
    pub fn switch(&self, var: &'static str, default: bool) -> Result<bool, BadSetting> {
        self.get(var, default, |v| match v.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => Err("expected on or off".to_owned()),
        })
    }

    /// A path, taken as it is (it need not be UTF-8).
    pub fn path(&self, var: &'static str, default: &str) -> PathBuf {
        self.raw(var)
            .map_or_else(|| PathBuf::from(default), PathBuf::from)
    }
}

/// External programs, looked up on `PATH` unless set. Read on first use,
/// since tests run them too.
pub static FFMPEG: LazyLock<OsString> = LazyLock::new(|| tool("FFMPEG", "ffmpeg"));
pub static FFPROBE: LazyLock<OsString> = LazyLock::new(|| tool("FFPROBE", "ffprobe"));
#[cfg(test)]
const TOOLS: [&str; 2] = ["FFMPEG", "FFPROBE"];

fn tool(var: &'static str, default: &str) -> OsString {
    Vars::env().raw(var).unwrap_or_else(|| default.into())
}

/// Shortest and longest lifetime accepted for sessions and links.
const MIN_TTL: Duration = Duration::from_secs(60);
const MAX_TTL: Duration = Duration::from_secs(10 * 366 * 24 * 60 * 60);

/// Everything the server is configured with.
#[derive(Clone, Debug)]
pub struct Settings {
    /// `MEDIA_ROOT`.
    pub media_root: PathBuf,
    /// `CACHE_DIR`.
    pub cache_dir: PathBuf,
    /// `STATE_DIR`.
    pub state_dir: PathBuf,
    /// `TRASH_DIR`: `MEDIA_ROOT/.trash` unless set.
    pub trash_dir: PathBuf,
    /// `BIND`: `host:port`.
    pub bind: String,
    /// `ALLOWED_HOSTS`.
    pub allowed_hosts: AllowedHosts,
    /// `RATING_MIN_VOTES`.
    pub rating_min_votes: u32,
    /// `RESUME_MIN_PCT`, `RESUME_MAX_PCT` and `RESUME_MIN_SECS`.
    pub resume: crate::userdata::history::Bounds,
    /// `THUMB_SIZE` and `PREVIEW_SIZE`.
    pub thumb_sizes: thumbs::Sizes,
    /// `THUMB_JOBS` and `PREVIEW_JOBS`: ffmpeg runs at once for stills and
    /// for previews.
    pub thumb_jobs: usize,
    pub preview_jobs: usize,
    /// `GUEST_THUMB_JOBS`: thumbnails and previews made at once for guests
    /// and signed-link holders, apart from the slots above.
    pub guest_thumb_jobs: usize,
    /// `SIMFEAT_JOBS`.
    pub simfeat_jobs: usize,
    /// `EMBEDDED_THUMBS`.
    pub embedded_thumbs: bool,
    /// `SIDECAR_STILLS`.
    pub sidecar_stills: bool,
    /// `REFLINK`.
    pub reflink: bool,
    /// `EDITING`.
    pub editing: bool,
    /// `NEW_SECTION_VISIBILITY`.
    pub new_sections: Visibility,
    /// `SESSION_TTL`, `ABSOLUTE_SESSION_TTL`, `SETUP_LINK_TTL`, `PASSWORD_LOGIN`, `GUEST_PASS_*`,
    /// `MEDIA_LINK_TTL` and `LOGIN_FAILURES_PER_HOUR`.
    pub auth: vaultauth::Config,
    /// `TRUSTED_PROXIES`, `RATE_LIMIT_LOCAL`, `GUEST_*` and `GLOBAL_*`.
    pub limits: limits::Config,
    /// `REC_*`.
    pub recommend: recommend::Config,
}

impl Settings {
    pub fn from_vars(vars: &Vars<'_>) -> Result<Settings, BadSetting> {
        let (stills, previews) = thumbs::default_jobs();
        let sizes = thumbs::Sizes::default();
        let media_root = vars.path("MEDIA_ROOT", "media");
        Ok(Settings {
            trash_dir: vars
                .raw("TRASH_DIR")
                .map_or_else(|| media_root.join(crate::trash::DEFAULT_DIR), PathBuf::from),
            media_root,
            cache_dir: vars.path("CACHE_DIR", "cache"),
            state_dir: vars.path("STATE_DIR", "state"),
            // Checked here, so a typo fails before anything else starts.
            bind: vars.get("BIND", "127.0.0.1:3000".to_owned(), |v| {
                let host_port = v
                    .rsplit_once(':')
                    .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok());
                if host_port || v.parse::<std::net::SocketAddr>().is_ok() {
                    Ok(v.to_owned())
                } else {
                    Err("expected host:port, such as 127.0.0.1:3000".to_owned())
                }
            })?,
            allowed_hosts: AllowedHosts::parse(&vars.text("ALLOWED_HOSTS")?.unwrap_or_default()),
            rating_min_votes: vars.get(
                "RATING_MIN_VOTES",
                crate::userdata::ratings::DEFAULT_MIN_VOTES,
                |v| v.parse().map_err(|_| "expected a whole number".to_owned()),
            )?,
            resume: crate::userdata::history::Bounds::from_vars(vars)?,
            thumb_sizes: thumbs::Sizes {
                still: vars.get("THUMB_SIZE", sizes.still, |v| {
                    thumbs::parse_edge(v).ok_or_else(|| {
                        format!(
                            "want a whole number of pixels from {} to {}",
                            thumbs::MIN_EDGE,
                            thumbs::MAX_EDGE
                        )
                    })
                })?,
                preview: vars.get("PREVIEW_SIZE", sizes.preview, |v| {
                    thumbs::parse_preview(v).ok_or_else(|| {
                        format!(
                            "want an even width in pixels from {} to {}",
                            thumbs::MIN_EDGE,
                            thumbs::MAX_EDGE
                        )
                    })
                })?,
            },
            thumb_jobs: vars.count("THUMB_JOBS", stills)?,
            preview_jobs: vars.count("PREVIEW_JOBS", previews)?,
            guest_thumb_jobs: vars.count("GUEST_THUMB_JOBS", 1)?,
            simfeat_jobs: vars.count("SIMFEAT_JOBS", 1)?,
            embedded_thumbs: vars.switch("EMBEDDED_THUMBS", true)?,
            sidecar_stills: vars.switch("SIDECAR_STILLS", true)?,
            reflink: vars.switch("REFLINK", true)?,
            editing: vars.switch("EDITING", true)?,
            new_sections: vars.get("NEW_SECTION_VISIBILITY", Visibility::Admins, |v| {
                v.trim()
                    .parse()
                    .map_err(|_| "expected guests, users or admins".to_owned())
            })?,
            auth: auth(vars)?,
            limits: limits::Config::from_vars(vars)?,
            recommend: recommend::Config::from_vars(vars)?,
        })
    }
}

fn auth(vars: &Vars<'_>) -> Result<vaultauth::Config, BadSetting> {
    let d = vaultauth::Config::default();
    let ttl = |var, default| vars.duration(var, default, MIN_TTL, MAX_TTL);
    let min = ttl("GUEST_PASS_MIN", d.guest_pass.min)?;
    let max = ttl("GUEST_PASS_MAX", d.guest_pass.max)?;
    if min > max {
        return Err(BadSetting {
            var: "GUEST_PASS_MIN",
            value: vars.text("GUEST_PASS_MIN")?.unwrap_or_default(),
            why: format!(
                "is above GUEST_PASS_MAX ({})",
                humantime::format_duration(max)
            ),
        });
    }
    let default = vars.duration(
        "GUEST_PASS_DEFAULT",
        d.guest_pass.default.clamp(min, max),
        min,
        max,
    )?;
    Ok(vaultauth::Config {
        session_ttl: ttl("SESSION_TTL", d.session_ttl)?,
        absolute_session_ttl: ttl("ABSOLUTE_SESSION_TTL", d.absolute_session_ttl)?,
        setup_link_ttl: ttl("SETUP_LINK_TTL", d.setup_link_ttl)?,
        media_link_ttl: ttl("MEDIA_LINK_TTL", d.media_link_ttl)?,
        login_failures_per_hour: vars
            .count("LOGIN_FAILURES_PER_HOUR", d.login_failures_per_hour)?,
        guest_pass: vaultauth::PassLifetimes { default, min, max },
        password_login: vars.get("PASSWORD_LOGIN", d.password_login, |v| {
            v.trim()
                .parse()
                .map_err(|_| "expected all, admins or off".to_owned())
        })?,
        ..d
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(pairs: &[(&str, &str)]) -> Result<Settings, BadSetting> {
        Settings::from_vars(&Vars::from_pairs(pairs))
    }

    #[test]
    fn unset_means_the_defaults() {
        let s = with(&[]).unwrap();
        assert_eq!(s.media_root, PathBuf::from("media"));
        assert_eq!(s.bind, "127.0.0.1:3000");
        assert!(s.editing && s.reflink && s.embedded_thumbs && s.sidecar_stills);
        assert_eq!(s.new_sections, Visibility::Admins);
        assert_eq!(s.simfeat_jobs, 1);
        assert_eq!(s.auth.session_ttl, vaultauth::Config::default().session_ttl);
        assert_eq!(s.limits, limits::Config::default());
        assert_eq!(s.recommend, recommend::Config::default());
    }

    #[test]
    fn values_are_read() {
        let s = with(&[
            ("BIND", "0.0.0.0:8080"),
            ("EDITING", "off"),
            ("REFLINK", " No "),
            ("NEW_SECTION_VISIBILITY", "users"),
            ("RATING_MIN_VOTES", "0"),
            ("THUMB_SIZE", "320"),
            ("PREVIEW_SIZE", "640"),
            ("THUMB_JOBS", "3"),
            ("GUEST_THUMB_JOBS", "2"),
            ("SESSION_TTL", "90m"),
            ("ABSOLUTE_SESSION_TTL", "7d"),
            ("SETUP_LINK_TTL", "1h 30m"),
            ("GUEST_PASS_MIN", "2h"),
            ("GUEST_PASS_MAX", "30d"),
            ("GUEST_PASS_DEFAULT", "7d"),
            ("PASSWORD_LOGIN", "admins"),
            ("LOGIN_FAILURES_PER_HOUR", "20"),
        ])
        .unwrap();
        assert_eq!(s.bind, "0.0.0.0:8080");
        assert!(!s.editing && !s.reflink);
        assert_eq!(s.new_sections, Visibility::Users);
        assert_eq!(s.rating_min_votes, 0);
        assert_eq!(s.thumb_sizes.still, 320);
        assert_eq!(s.thumb_sizes.preview, 640);
        assert_eq!(s.thumb_jobs, 3);
        assert_eq!(s.guest_thumb_jobs, 2);
        const H: u64 = 3600;
        assert_eq!(s.auth.session_ttl, Duration::from_secs(H * 3 / 2));
        assert_eq!(s.auth.absolute_session_ttl, Duration::from_secs(7 * 24 * H));
        assert_eq!(s.auth.setup_link_ttl, Duration::from_secs(H * 3 / 2));
        assert_eq!(s.auth.guest_pass.min, Duration::from_secs(2 * H));
        assert_eq!(s.auth.guest_pass.max, Duration::from_secs(30 * 24 * H));
        assert_eq!(s.auth.guest_pass.default, Duration::from_secs(7 * 24 * H));
        assert_eq!(s.auth.password_login, vaultauth::PasswordLogin::Admins);
        assert_eq!(s.auth.login_failures_per_hour, 20);
    }

    #[test]
    fn blank_means_unset() {
        assert!(with(&[("EDITING", "  ")]).unwrap().editing);
    }

    #[test]
    fn every_bad_value_stops_startup_naming_its_variable() {
        for (var, value) in [
            ("BIND", "3000"),
            ("BIND", "localhost:http"),
            ("REFLINK", "maybe"),
            ("EDITING", "auto"),
            ("EMBEDDED_THUMBS", "2"),
            ("SESSION_TTL", "30"),
            ("SESSION_TTL", "30s"),
            ("SESSION_TTL", "100y"),
            ("ABSOLUTE_SESSION_TTL", "90"),
            ("MEDIA_LINK_TTL", "soon"),
            ("PASSWORD_LOGIN", "some"),
            ("LOGIN_FAILURES_PER_HOUR", "0"),
            ("GUEST_PASS_MIN", "100d"),
            ("GUEST_PASS_DEFAULT", "1y"),
            ("NEW_SECTION_VISIBILITY", "everyone"),
            ("RATING_MIN_VOTES", "-1"),
            ("THUMB_SIZE", "8"),
            ("PREVIEW_SIZE", "641"),
            ("THUMB_JOBS", "0"),
            ("GUEST_THUMB_JOBS", "0"),
            ("SIMFEAT_JOBS", "two"),
            ("GUEST_STREAM_BURST", "20"),
            ("REC_DEBUG", "maybe"),
        ] {
            let err = with(&[(var, value)]).unwrap_err();
            assert_eq!(err.var, var, "{var}={value}");
            assert_eq!(err.value, value.trim());
            assert!(err.to_string().starts_with(var), "{err}");
        }
    }

    #[test]
    fn durations_need_a_unit() {
        let v = Vars::from_pairs(&[("D", "90")]);
        let err = v
            .duration("D", Duration::ZERO, Duration::ZERO, Duration::MAX)
            .unwrap_err();
        assert!(err.why.contains("unit"), "{err}");
        for (text, secs) in [
            ("90s", 90),
            ("15m", 900),
            ("48h", 172_800),
            ("30d", 2_592_000),
        ] {
            let v = Vars::from_pairs(&[("D", text)]);
            assert_eq!(
                v.duration("D", Duration::ZERO, Duration::ZERO, Duration::MAX),
                Ok(Duration::from_secs(secs))
            );
        }
    }

    #[test]
    fn the_readme_lists_every_setting_and_nothing_else() {
        let vars = Vars::from_pairs(&[]);
        Settings::from_vars(&vars).unwrap();
        let mut read: BTreeSet<String> = vars
            .asked
            .borrow()
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        read.extend(TOOLS.iter().map(|s| (*s).to_owned()));
        let documented: BTreeSet<String> = documented()
            .flat_map(|row| row.names)
            .map(str::to_owned)
            .collect();
        let missing: Vec<_> = read.difference(&documented).collect();
        let extra: Vec<_> = documented.difference(&read).collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "not in the README: {missing:?}; in the README but never read: {extra:?}"
        );
    }
}
