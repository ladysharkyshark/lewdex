//! Request-rate limits and bandwidth pacing for guests and strangers.
//!
//! Two layers. [`identify`], outside the auth layers, works out the
//! request's [`Client`] once, honouring `TRUSTED_PROXIES`, so these limits,
//! login throttling and the local-only first-admin link all see the real
//! client behind a trusted proxy. [`guard`], inside them so the `Identity` is known, lets
//! exempt requests straight through (signed-in users, and local unforwarded
//! requests unless `RATE_LIMIT_LOCAL=limit`), and counts
//! the rest against a per-client limit and then a global one, answering
//! `429` with `Retry-After` when either is spent. The sign-in pages and
//! static assets only count against the per-client limit (see
//! [`skips_global`]), so a flood of strangers can't lock everyone out of
//! `/login`. A request it limited
//! carries a [`Paced`] extension, which the file handlers use to pace the
//! body they send (see [`pacing`]).
//!
//! Every setting is an environment variable (see [`config`]). Client
//! addresses stay in memory, are dropped once a client is idle, and are never
//! logged.

pub mod config;
pub mod pacing;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use governor::{
    Quota, RateLimiter,
    middleware::NoOpMiddleware,
    state::{InMemoryState, NotKeyed, keyed::DashMapStateStore},
};

pub use config::{Config, LocalMode};
use pacing::{Bucket, PacedBody, Streams};
use parking_lot::Mutex;
use vaultauth::{Client, ClientKey};

use crate::clock::{GovernorClock, Ticker};

type Keyed =
    RateLimiter<ClientKey, DashMapStateStore<ClientKey>, GovernorClock, NoOpMiddleware<Duration>>;
type Direct = RateLimiter<NotKeyed, InMemoryState, GovernorClock, NoOpMiddleware<Duration>>;

/// Decides whether a request is exempt from limits by who is asking. Runs
/// after the client is known.
pub type Exemption = Arc<dyn Fn(&Request) -> bool + Send + Sync>;

/// The default exemption: a signed-in account (user or admin). Guests and
/// strangers are limited, including a stranger with a signed media link.
pub fn signed_in(req: &Request) -> bool {
    req.extensions()
        .get::<vaultauth::Identity>()
        .is_some_and(vaultauth::Identity::is_user)
}

/// How often idle clients are forgotten.
pub const PRUNE_EVERY: Duration = Duration::from_secs(60);

pub struct Limiter {
    config: Config,
    ticker: Arc<dyn Ticker>,
    per_client: Keyed,
    global: Direct,
    streams: Arc<Streams>,
    ceiling: Arc<Mutex<Bucket>>,
    exempt: Exemption,
}

impl std::fmt::Debug for Limiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Limiter")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// A quota of `rps` a second with bursts of `burst`.
fn quota(rps: f64, burst: u32) -> Quota {
    let burst = std::num::NonZeroU32::new(burst).unwrap_or(std::num::NonZeroU32::MIN);
    // A tiny rate would overflow `Duration`; once a day is as slow as it gets.
    let period = Duration::try_from_secs_f64(1.0 / rps)
        .unwrap_or(Duration::from_secs(86400))
        .clamp(Duration::from_nanos(1), Duration::from_secs(86400));
    Quota::with_period(period)
        .expect("period is above zero")
        .allow_burst(burst)
}

impl Limiter {
    pub fn new(config: Config, ticker: Arc<dyn Ticker>) -> Limiter {
        let clock = GovernorClock(Arc::clone(&ticker));
        Limiter {
            per_client: RateLimiter::dashmap_with_clock(
                quota(config.guest_rps, config.guest_burst),
                clock.clone(),
            ),
            global: RateLimiter::direct_with_clock(
                quota(config.global_rps, config.global_burst),
                clock,
            ),
            streams: Streams::new(config.streams),
            // One second's worth may go at once.
            ceiling: Arc::new(Mutex::new(Bucket::new(config.ceiling, config.ceiling))),
            exempt: Arc::new(signed_in),
            ticker,
            config,
        }
    }

    /// Who is exempt by identity. Until there are accounts, nobody is.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "signed-in users are exempted once accounts land (#41)"
        )
    )]
    #[must_use]
    pub fn exempting(mut self, exempt: Exemption) -> Limiter {
        self.exempt = exempt;
        self
    }

    /// Logs the settings (no addresses: there are none yet).
    pub fn log(&self) {
        let c = &self.config;
        tracing::info!(
            trusted_proxies = ?c.trusted_proxies,
            local = ?c.local,
            guest_rps = c.guest_rps,
            guest_burst = c.guest_burst,
            global_rps = c.global_rps,
            global_burst = c.global_burst,
            stream_factor = c.stream_factor,
            stream_burst_s = c.stream_burst.as_secs_f64(),
            fallback_mbit = c.fallback_rate * 8.0 / 1e6,
            streams = c.streams,
            ceiling_mib = c.ceiling / (1024.0 * 1024.0),
            "guest limits"
        );
    }

    /// Counts one request from `client`, against the global limit too when
    /// `global`: `Err` holds how long until it would be allowed. The global
    /// limit is only spent by requests the client's own limit let through,
    /// so one greedy client can't use it up alone.
    fn admit(&self, client: ClientKey, global: bool) -> Result<(), Duration> {
        let now = self.ticker.elapsed();
        self.per_client
            .check_key(&client)
            .map_err(|n| n.wait_time_from(now))?;
        if !global {
            return Ok(());
        }
        self.global.check().map_err(|n| n.wait_time_from(now))
    }

    /// Forgets clients whose limit has refilled, so idle addresses don't
    /// stay in memory.
    pub fn prune(&self) {
        self.per_client.retain_recent();
        self.per_client.shrink_to_fit();
    }

    /// Prunes every `every`, forever.
    pub async fn prune_every(self: Arc<Self>, every: Duration) {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            self.prune();
        }
    }

    /// Clients the per-client limit remembers.
    #[cfg(test)]
    fn remembered(&self) -> usize {
        self.per_client.len()
    }
}

/// On a request the limiter counted: the response body should be paced.
#[derive(Clone, Debug)]
pub struct Paced {
    limiter: Arc<Limiter>,
    client: ClientKey,
}

impl Paced {
    /// The pacing for `req`, if it was limited.
    pub fn of(req: &Request) -> Option<Paced> {
        req.extensions().get::<Paced>().cloned()
    }

    /// Paces a file response. `bit_rate` is the file's average, in bits a
    /// second; unknown (photos, videos the metadata pass hasn't reached)
    /// means `GUEST_FALLBACK_RATE`. The stream gets `GUEST_STREAM_BURST` of
    /// playback at full speed, then `GUEST_STREAM_FACTOR` times its rate, and
    /// takes one of the client's `GUEST_STREAMS` slots while it lasts.
    pub fn file(&self, resp: Response, bit_rate: Option<u64>) -> Response {
        if !matches!(resp.status(), StatusCode::OK | StatusCode::PARTIAL_CONTENT) {
            return resp;
        }
        let c = &self.limiter.config;
        let playback = bit_rate
            .filter(|b| *b > 0)
            .map_or(c.fallback_rate, |b| b as f64 / 8.0);
        let own = Bucket::new(
            playback * c.stream_factor,
            playback * c.stream_burst.as_secs_f64(),
        );
        let slot = self.limiter.streams.open(self.client);
        let (ceiling, ticker) = (
            Arc::clone(&self.limiter.ceiling),
            Arc::clone(&self.limiter.ticker),
        );
        resp.map(|body| axum::body::Body::new(PacedBody::new(body, own, ceiling, ticker, slot)))
    }
}

/// Works out the client of a request (honouring `TRUSTED_PROXIES`) and
/// puts it in the extensions. Goes outside the auth layers.
pub async fn identify(
    State(limiter): State<Arc<Limiter>>,
    mut req: Request,
    next: Next,
) -> Response {
    let client = resolve(&limiter, &req);
    req.extensions_mut().insert(client);
    next.run(req).await
}

fn resolve(limiter: &Limiter, req: &Request) -> Client {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    Client::resolve(peer, req.headers(), &limiter.config.trusted_proxies)
}

/// The limits, as middleware. Goes inside the auth layers, so that it can
/// tell who is signed in, and outside everything that answers requests.
pub async fn guard(State(limiter): State<Arc<Limiter>>, mut req: Request, next: Next) -> Response {
    let client = match req.extensions().get::<Client>() {
        Some(c) => *c,
        None => {
            let c = resolve(&limiter, &req);
            req.extensions_mut().insert(c);
            c
        }
    };
    let local_exempt = client.local && limiter.config.local == LocalMode::Exempt;
    if local_exempt || (limiter.exempt)(&req) {
        return next.run(req).await;
    }
    if let Err(wait) = limiter.admit(client.key, !skips_global(req.uri().path())) {
        tracing::debug!(retry_after_ms = wait.as_millis(), "request limit reached");
        return too_many(wait);
    }
    req.extensions_mut().insert(Paced {
        client: client.key,
        limiter,
    });
    next.run(req).await
}

/// Whether a path skips the global limit (but not the per-client one): the
/// pages that let someone in (`/login`, `/pass…`, `/setup/…`) and the static
/// assets they load (`/static/…`, and `/pass.js`, which vaultauth serves), so strangers saturating the global quota can't keep
/// anyone from signing in (SEC-2, #196).
fn skips_global(path: &str) -> bool {
    path == "/login"
        || path == "/pass"
        || path == "/pass.js"
        || ["/pass/", "/setup/", "/static/"]
            .iter()
            .any(|prefix| path.starts_with(prefix))
}

/// `429` with `Retry-After` in whole seconds, rounded up (at least 1).
fn too_many(wait: Duration) -> Response {
    let secs = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
    (
        StatusCode::TOO_MANY_REQUESTS,
        [
            (header::RETRY_AFTER, HeaderValue::from(secs.max(1))),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        "Too many requests. Please slow down.",
    )
        .into_response()
}

#[cfg(test)]
mod tests;
