use std::net::SocketAddr;

use axum::{Router, body::Body, http::Request as HttpRequest, middleware, routing::get};
use vaulttest::Req;

use super::*;
use crate::clock::ManualTicker;

const SEC: Duration = Duration::from_secs(1);

struct Harness {
    ticker: Arc<ManualTicker>,
    limiter: Arc<Limiter>,
}

fn harness(config: Config) -> Harness {
    harness_with(config, Arc::new(|_| false))
}

fn harness_with(config: Config, exempt: Exemption) -> Harness {
    let ticker = Arc::new(ManualTicker::default());
    let shared: Arc<dyn Ticker> = Arc::<ManualTicker>::clone(&ticker);
    let limiter = Arc::new(Limiter::new(config, shared).exempting(exempt));
    Harness { ticker, limiter }
}

fn small() -> Config {
    Config {
        guest_rps: 1.0,
        guest_burst: 3,
        global_rps: 100.0,
        global_burst: 100,
        ..Config::default()
    }
}

impl Harness {
    fn app(&self) -> Router {
        Router::new()
            .route(
                "/",
                get(|req: Request| async move {
                    let client = req.extensions().get::<Client>().copied();
                    let paced = Paced::of(&req).is_some();
                    format!("local={} paced={paced}", client.is_some_and(|c| c.local))
                }),
            )
            // Every other path (the sign-in pages, static assets) answers
            // too, by any method.
            .fallback(|| async { "ok" })
            .layer(middleware::from_fn_with_state(
                Arc::clone(&self.limiter),
                guard,
            ))
    }

    /// The status of a `GET` (or, with `post`, a `POST`) to `path` from `peer`.
    async fn at(&self, post: bool, path: &str, peer: &str) -> StatusCode {
        let req = if post {
            Req::post(self.app(), path).form("username=a&password=b")
        } else {
            Req::get(self.app(), path)
        };
        req.extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
            .send()
            .await
            .status
    }

    /// A request from `peer` with `headers`; returns the status and body.
    async fn from(
        &self,
        peer: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, Option<u64>, String) {
        let addr: SocketAddr = peer.parse().unwrap();
        let mut req = Req::get(self.app(), "/").extension(ConnectInfo(addr));
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let r = req.send().await;
        let retry = r.header(header::RETRY_AFTER).map(|v| v.parse().unwrap());
        (r.status, retry, r.body)
    }

    async fn status(&self, peer: &str) -> StatusCode {
        self.from(peer, &[]).await.0
    }
}

const GUEST: &str = "198.51.100.1:4000";
const OTHER: &str = "198.51.100.2:4000";
const LOCAL: &str = "127.0.0.1:4000";

#[tokio::test]
async fn a_client_gets_its_burst_then_429_with_retry_after() {
    let h = harness(small());
    for _ in 0..3 {
        assert_eq!(h.status(GUEST).await, StatusCode::OK);
    }
    let (status, retry, _) = h.from(GUEST, &[]).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(retry, Some(1));
    // Another client is untouched.
    assert_eq!(h.status(OTHER).await, StatusCode::OK);
}

#[tokio::test]
async fn the_limit_refills_at_its_rate() {
    let h = harness(small());
    for _ in 0..3 {
        h.status(GUEST).await;
    }
    assert_eq!(h.status(GUEST).await, StatusCode::TOO_MANY_REQUESTS);
    h.ticker.advance(SEC / 2);
    assert_eq!(h.status(GUEST).await, StatusCode::TOO_MANY_REQUESTS);
    h.ticker.advance(SEC / 2);
    assert_eq!(h.status(GUEST).await, StatusCode::OK, "one more after 1 s");
    assert_eq!(h.status(GUEST).await, StatusCode::TOO_MANY_REQUESTS);
    h.ticker.advance(SEC * 10);
    for _ in 0..3 {
        assert_eq!(h.status(GUEST).await, StatusCode::OK, "full burst again");
    }
    assert_eq!(h.status(GUEST).await, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn retry_after_rounds_up_the_wait() {
    let h = harness(Config {
        guest_rps: 0.1,
        guest_burst: 1,
        ..small()
    });
    assert_eq!(h.status(GUEST).await, StatusCode::OK);
    h.ticker.advance(Duration::from_millis(2500));
    let (status, retry, _) = h.from(GUEST, &[]).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(retry, Some(8), "7.5 s left");
}

#[tokio::test]
async fn the_global_limit_covers_every_client() {
    let h = harness(Config {
        guest_rps: 100.0,
        guest_burst: 100,
        global_rps: 1.0,
        global_burst: 4,
        ..Config::default()
    });
    for peer in [
        "198.51.100.1:1",
        "198.51.100.2:1",
        "198.51.100.3:1",
        "198.51.100.4:1",
    ] {
        assert_eq!(h.status(peer).await, StatusCode::OK);
    }
    let (status, retry, _) = h.from("198.51.100.5:1", &[]).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(retry, Some(1));
    h.ticker.advance(SEC);
    assert_eq!(h.status("198.51.100.6:1").await, StatusCode::OK);
}

#[tokio::test]
async fn a_client_over_its_own_limit_spends_none_of_the_global_one() {
    let h = harness(Config {
        guest_rps: 1.0,
        guest_burst: 1,
        global_rps: 1.0,
        global_burst: 3,
        ..Config::default()
    });
    assert_eq!(h.status(GUEST).await, StatusCode::OK);
    for _ in 0..50 {
        assert_eq!(h.status(GUEST).await, StatusCode::TOO_MANY_REQUESTS);
    }
    assert_eq!(h.status(OTHER).await, StatusCode::OK);
    assert_eq!(h.status("198.51.100.3:1").await, StatusCode::OK);
}

/// Strangers spend the whole global quota on `/`, from many addresses.
async fn saturate_global(h: &Harness) {
    for i in 1..=4 {
        assert_eq!(h.status(&format!("192.0.2.{i}:1")).await, StatusCode::OK);
    }
    assert_eq!(h.status("192.0.2.5:1").await, StatusCode::TOO_MANY_REQUESTS);
}

fn tight_global() -> Config {
    Config {
        guest_rps: 1.0,
        guest_burst: 3,
        global_rps: 1.0,
        global_burst: 4,
        ..Config::default()
    }
}

#[tokio::test]
async fn a_saturated_global_quota_still_lets_a_fresh_client_sign_in() {
    let h = harness(tight_global());
    saturate_global(&h).await;
    assert_eq!(h.at(false, "/login", OTHER).await, StatusCode::OK);
    assert_eq!(h.at(true, "/login", OTHER).await, StatusCode::OK);
    assert_eq!(
        h.at(false, "/static/style.css", OTHER).await,
        StatusCode::OK,
        "the login page's assets load too"
    );
    // Everything else is still behind the global quota.
    assert_eq!(
        h.status("198.51.100.9:1").await,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn guest_passes_and_setup_links_skip_the_global_quota() {
    let h = harness(tight_global());
    saturate_global(&h).await;
    for (i, path) in [
        "/pass",
        "/pass.js",
        "/pass/id/secret",
        "/setup/token",
        "/static/logo.svg",
    ]
    .into_iter()
    .enumerate()
    {
        let peer = format!("203.0.113.{}:1", i + 1);
        assert_eq!(h.at(false, path, &peer).await, StatusCode::OK, "{path}");
    }
    // A path that only starts like one of them is not exempt.
    assert_eq!(
        h.at(false, "/loginx", OTHER).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        h.at(false, "/passes", OTHER).await,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn sign_in_pages_keep_the_per_client_limit() {
    let h = harness(tight_global());
    for _ in 0..3 {
        assert_eq!(h.at(true, "/login", GUEST).await, StatusCode::OK);
    }
    assert_eq!(
        h.at(true, "/login", GUEST).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        h.at(false, "/static/style.css", GUEST).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    // ...and spend none of the global quota.
    saturate_global(&h).await;
}

#[tokio::test]
async fn identify_hands_vaultauth_the_real_client() {
    let h = harness(Config {
        trusted_proxies: vec!["127.0.0.1/32".parse().unwrap()],
        ..small()
    });
    let app = Router::new()
        .route(
            "/",
            get(|req: Request| async move {
                let c = req
                    .extensions()
                    .get::<vaultauth::Client>()
                    .copied()
                    .unwrap();
                format!("{:?} {}", c.ip, c.local)
            }),
        )
        .layer(middleware::from_fn_with_state(
            Arc::clone(&h.limiter),
            identify,
        ));
    let ask = async |peer: &str, xff: Option<&str>| {
        let req =
            Req::get(app.clone(), "/").extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
        match xff {
            Some(v) => req.header("x-forwarded-for", v),
            None => req,
        }
        .send()
        .await
        .body
    };
    assert_eq!(ask(LOCAL, None).await, "Some(127.0.0.1) true");
    assert_eq!(
        ask(LOCAL, Some("198.51.100.9")).await,
        "Some(198.51.100.9) false",
        "through the local proxy: the forwarded client, never local"
    );
    assert_eq!(
        ask(GUEST, Some("10.0.0.1")).await,
        "Some(198.51.100.1) false",
        "an untrusted peer's header is ignored"
    );
}

#[tokio::test]
async fn signed_in_accounts_are_exempt_and_nobody_else() {
    let user = |admin| {
        let mut req = HttpRequest::get("/").body(Body::empty()).unwrap();
        req.extensions_mut().insert(if admin {
            vaultauth::fixtures::admin()
        } else {
            vaultauth::fixtures::user(1)
        });
        req
    };
    assert!(signed_in(&user(false)));
    assert!(signed_in(&user(true)));
    let mut stranger = HttpRequest::get("/").body(Body::empty()).unwrap();
    assert!(!signed_in(&stranger));
    stranger
        .extensions_mut()
        .insert(vaultauth::Identity::Stranger);
    assert!(!signed_in(&stranger));
}

#[tokio::test]
async fn local_requests_are_exempt_by_default() {
    let h = harness(small());
    for _ in 0..20 {
        let (status, _, body) = h.from(LOCAL, &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "local=true paced=false");
    }
}

#[tokio::test]
async fn local_requests_can_be_limited() {
    let h = harness(Config {
        local: LocalMode::Limit,
        ..small()
    });
    for _ in 0..3 {
        let (status, _, body) = h.from(LOCAL, &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "local=true paced=true");
    }
    assert_eq!(h.status(LOCAL).await, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn requests_through_a_local_proxy_are_limited_per_client() {
    let h = harness(Config {
        trusted_proxies: vec!["127.0.0.1/32".parse().unwrap()],
        ..small()
    });
    let via = |ip: &'static str| [("x-forwarded-for", ip)];
    for _ in 0..3 {
        let (status, _, body) = h.from(LOCAL, &via("198.51.100.1")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "local=false paced=true", "never local");
    }
    assert_eq!(
        h.from(LOCAL, &via("198.51.100.1")).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(h.from(LOCAL, &via("198.51.100.2")).await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_spoofed_forwarded_for_from_a_stranger_changes_nothing() {
    let h = harness(small());
    for n in 0..3 {
        let ip = format!("203.0.113.{n}");
        assert_eq!(
            h.from(GUEST, &[("x-forwarded-for", &ip)]).await.0,
            StatusCode::OK
        );
    }
    assert_eq!(
        h.from(GUEST, &[("x-forwarded-for", "203.0.113.99")])
            .await
            .0,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn an_ipv6_client_cannot_hop_addresses_within_its_64() {
    let h = harness(small());
    for n in 1..=3 {
        let peer = format!("[2001:db8:0:1::{n}]:4000");
        assert_eq!(h.status(&peer).await, StatusCode::OK);
    }
    assert_eq!(
        h.status("[2001:db8:0:1::ffff]:4000").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(h.status("[2001:db8:0:2::1]:4000").await, StatusCode::OK);
}

#[tokio::test]
async fn exempt_identities_skip_the_limits() {
    let h = harness_with(
        small(),
        Arc::new(|req: &Request| req.headers().contains_key("x-test-user")),
    );
    for _ in 0..20 {
        let (status, _, body) = h.from(GUEST, &[("x-test-user", "1")]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "local=false paced=false");
    }
    for _ in 0..3 {
        assert_eq!(h.status(GUEST).await, StatusCode::OK);
    }
    assert_eq!(h.status(GUEST).await, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn idle_clients_are_forgotten() {
    let h = harness(small());
    h.status(GUEST).await;
    h.status(OTHER).await;
    assert_eq!(h.limiter.remembered(), 2);
    h.limiter.prune();
    assert_eq!(h.limiter.remembered(), 2, "still refilling");
    h.ticker.advance(SEC * 3);
    h.limiter.prune();
    assert_eq!(h.limiter.remembered(), 0);
}

#[tokio::test]
async fn the_default_burst_covers_fast_infinite_scroll() {
    // A browse page: 60 cards, each a still and, on hover, an animated
    // preview, plus the page itself, its CSS and scripts.
    let page = 60 * 2 + 6;
    let h = harness(Config::default());
    for _ in 0..page {
        assert_eq!(h.status(GUEST).await, StatusCode::OK);
    }
    // The next page, 1.5 s later: the rest of the burst plus what refilled.
    h.ticker.advance(Duration::from_millis(1500));
    for _ in 0..page {
        assert_eq!(h.status(GUEST).await, StatusCode::OK);
    }
    // Scrolling on at one page every 13 s (10 a second) never runs out.
    for _ in 0..10 {
        h.ticker.advance(Duration::from_millis(12_600));
        for _ in 0..page {
            assert_eq!(h.status(GUEST).await, StatusCode::OK);
        }
    }
}

/// A file response through [`Paced::file`].
fn file_response(len: usize) -> Response {
    let chunks: Vec<Result<axum::body::Bytes, std::io::Error>> = (0..len / 1000)
        .map(|_| Ok(axum::body::Bytes::from(vec![0u8; 1000])))
        .collect();
    Response::new(Body::from_stream(futures_util::stream::iter(chunks)))
}

fn paced_for(h: &Harness, peer: &str) -> Paced {
    Paced {
        limiter: Arc::clone(&h.limiter),
        client: ClientKey::of(peer.parse::<SocketAddr>().unwrap().ip()),
    }
}

#[tokio::test]
async fn error_responses_are_not_paced_and_take_no_stream() {
    let h = harness(Config {
        streams: 1,
        ..small()
    });
    let paced = paced_for(&h, GUEST);
    let held = paced.file(file_response(1000), None);
    let mut not_found = file_response(1000);
    *not_found.status_mut() = StatusCode::NOT_FOUND;
    let _ = paced.file(not_found, None);
    assert_eq!(h.limiter.streams.count(paced.client), 1);
    drop(held);
    assert_eq!(h.limiter.streams.count(paced.client), 0);
}

/// When each 1000-byte chunk of a paced file response arrives, in ms of
/// (paused) tokio time.
async fn arrivals(resp: Response) -> Vec<u128> {
    use http_body_util::BodyExt;
    let start = tokio::time::Instant::now();
    let mut body = resp.into_body();
    let mut at = Vec::new();
    while let Some(frame) = body.frame().await {
        frame.unwrap();
        at.push(start.elapsed().as_millis());
    }
    at
}

fn tokio_harness(config: Config) -> Arc<Limiter> {
    Arc::new(Limiter::new(
        config,
        Arc::new(crate::clock::TokioTicker::new()),
    ))
}

#[tokio::test(start_paused = true)]
async fn a_stream_is_paced_from_its_bit_rate() {
    let limiter = tokio_harness(Config {
        stream_factor: 2.0,
        stream_burst: Duration::from_secs(2),
        ..Config::default()
    });
    let paced = Paced {
        limiter,
        client: ClientKey::of("198.51.100.1".parse().unwrap()),
    };
    // 8000 bit/s = 1000 B/s of playback: 2000 B at once, then 2000 B/s.
    let at = arrivals(paced.file(file_response(6000), Some(8000))).await;
    assert_eq!(at, [0, 0, 500, 1000, 1500, 2000]);
}

#[tokio::test(start_paused = true)]
async fn an_unknown_bit_rate_uses_the_fallback() {
    let limiter = tokio_harness(Config {
        stream_factor: 1.0,
        stream_burst: Duration::from_secs(1),
        fallback_rate: 1000.0,
        ..Config::default()
    });
    let paced = Paced {
        limiter,
        client: ClientKey::of("198.51.100.1".parse().unwrap()),
    };
    let at = arrivals(paced.file(file_response(3000), None)).await;
    assert_eq!(at, [0, 1000, 2000]);
    let at = arrivals(paced.file(file_response(3000), Some(0))).await;
    assert_eq!(at, [0, 1000, 2000], "a zero bit rate is unknown too");
}

#[tokio::test(start_paused = true)]
async fn the_ceiling_caps_streams_together() {
    let limiter = tokio_harness(Config {
        ceiling: 1000.0,
        ..Config::default()
    });
    let paced = |n: u8| Paced {
        limiter: Arc::clone(&limiter),
        client: ClientKey::of(std::net::IpAddr::from([198, 51, 100, n])),
    };
    // Each stream alone could go at full speed: 20 s of 8 Mbit/s.
    let (a, b) = tokio::join!(
        arrivals(paced(1).file(file_response(3000), Some(8_000_000))),
        arrivals(paced(2).file(file_response(3000), Some(8_000_000))),
    );
    // 6000 bytes at 1000 B/s, one second of it up front.
    let last = *a.last().unwrap().max(b.last().unwrap());
    assert_eq!(last, 5000, "{a:?} {b:?}");
}
