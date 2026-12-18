//! Bandwidth for guests: each file stream is paced, a client has a few
//! streams at most, and all of them together stay under a ceiling.

use std::{
    collections::{HashMap, VecDeque},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll, ready},
    time::Duration,
};

use axum::body::{Body, Bytes};
use http_body::{Frame, SizeHint};

use super::client::ClientKey;
use crate::clock::Ticker;

/// A token bucket, kept as a theoretical arrival time (GCRA): `rate` bytes a
/// second, of which `burst` may go at once. Sending reserves: the bytes are
/// counted at once and the caller waits for the returned delay, so many
/// senders on one bucket queue up fairly instead of racing.
#[derive(Debug)]
pub struct Bucket {
    rate: f64,
    /// How far ahead of now the bucket may be booked: the burst, in time.
    tolerance: Duration,
    /// When everything booked so far will have drained.
    tat: Duration,
}

impl Bucket {
    pub fn new(rate: f64, burst: f64) -> Bucket {
        Bucket {
            rate,
            tolerance: secs(burst / rate),
            tat: Duration::ZERO,
        }
    }

    /// Books `bytes` at `now`; they may go after the returned delay.
    pub fn reserve(&mut self, bytes: u64, now: Duration) -> Duration {
        self.tat = self.tat.max(now) + secs(bytes as f64 / self.rate);
        self.tat.saturating_sub(self.tolerance).saturating_sub(now)
    }
}

fn secs(s: f64) -> Duration {
    Duration::try_from_secs_f64(s).unwrap_or(Duration::MAX / 4)
}

/// The concurrent streams of every client. When a client opens one more than
/// it may, its oldest stream is ended. A player that seeks opens a new
/// request before the old one's connection is noticed as gone (a paced
/// stream sleeps more than it writes), so refusing the newest would break
/// seeking, while ending the oldest only cuts what the player has dropped.
/// A client's open streams, oldest first: each one's id and its "ended" flag.
type Open = VecDeque<(u64, Arc<AtomicBool>)>;

#[derive(Debug)]
pub struct Streams {
    max: usize,
    open: Mutex<HashMap<ClientKey, Open>>,
    next: AtomicU64,
}

impl Streams {
    pub fn new(max: usize) -> Arc<Streams> {
        Arc::new(Streams {
            max,
            open: Mutex::default(),
            next: AtomicU64::new(0),
        })
    }

    /// A slot for a new stream of `client`, ending its oldest if it has too many.
    pub fn open(self: &Arc<Self>, client: ClientKey) -> Slot {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let ended = Arc::new(AtomicBool::new(false));
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let mine = open.entry(client).or_default();
        mine.push_back((id, Arc::clone(&ended)));
        while mine.len() > self.max {
            if let Some((_, oldest)) = mine.pop_front() {
                oldest.store(true, Ordering::Relaxed);
            }
        }
        Slot {
            streams: Arc::clone(self),
            client,
            id,
            ended,
        }
    }

    /// Streams `client` has open.
    #[cfg(test)]
    pub fn count(&self, client: ClientKey) -> usize {
        let open = self.open.lock().unwrap();
        open.get(&client).map_or(0, Open::len)
    }

    /// Clients with a stream open.
    #[cfg(test)]
    pub fn clients(&self) -> usize {
        self.open.lock().unwrap().len()
    }
}

/// One open stream. Dropping it frees the slot.
#[derive(Debug)]
pub struct Slot {
    streams: Arc<Streams>,
    client: ClientKey,
    id: u64,
    ended: Arc<AtomicBool>,
}

impl Slot {
    /// A newer stream of the same client took this one's place.
    pub fn ended(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = self.streams.open.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mine) = open.get_mut(&self.client) {
            mine.retain(|(id, _)| *id != self.id);
            if mine.is_empty() {
                open.remove(&self.client);
            }
        }
    }
}

/// A response body sent no faster than its own bucket and the shared
/// ceiling allow. It ends with an error (which drops the connection) once a
/// newer stream of the same client has taken its slot.
pub struct PacedBody {
    inner: Body,
    own: Bucket,
    ceiling: Arc<Mutex<Bucket>>,
    ticker: Arc<dyn Ticker>,
    slot: Slot,
    /// A chunk waiting out its delay.
    held: Option<(Frame<Bytes>, Pin<Box<tokio::time::Sleep>>)>,
}

impl PacedBody {
    pub fn new(
        inner: Body,
        own: Bucket,
        ceiling: Arc<Mutex<Bucket>>,
        ticker: Arc<dyn Ticker>,
        slot: Slot,
    ) -> PacedBody {
        PacedBody {
            inner,
            own,
            ceiling,
            ticker,
            slot,
            held: None,
        }
    }
}

/// Why a paced stream stopped early.
#[derive(Debug)]
struct Replaced;

impl std::fmt::Display for Replaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a newer stream from the same client replaced this one")
    }
}

impl std::error::Error for Replaced {}

impl http_body::Body for PacedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let this = &mut *self;
        if this.slot.ended() {
            this.held = None;
            return Poll::Ready(Some(Err(axum::Error::new(Replaced))));
        }
        if let Some((_, sleep)) = &mut this.held {
            ready!(sleep.as_mut().poll(cx));
            let (frame, _) = this.held.take().expect("held above");
            return Poll::Ready(Some(Ok(frame)));
        }
        let frame = match ready!(Pin::new(&mut this.inner).poll_frame(cx)) {
            Some(Ok(frame)) => frame,
            other => return Poll::Ready(other),
        };
        let bytes = frame.data_ref().map_or(0, |d| d.len() as u64);
        if bytes == 0 {
            return Poll::Ready(Some(Ok(frame)));
        }
        let now = this.ticker.elapsed();
        let own = this.own.reserve(bytes, now);
        let shared = this
            .ceiling
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reserve(bytes, now);
        let delay = own.max(shared);
        if delay.is_zero() {
            return Poll::Ready(Some(Ok(frame)));
        }
        let mut sleep = Box::pin(tokio::time::sleep(delay));
        match sleep.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Some(Ok(frame))),
            Poll::Pending => {
                this.held = Some((frame, sleep));
                Poll::Pending
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.held.is_none() && self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use std::{future::Future, net::IpAddr};

    use http_body_util::BodyExt;

    use super::*;
    use crate::clock::{ManualTicker, TokioTicker};

    const MS: Duration = Duration::from_millis(1);

    fn client(n: u8) -> ClientKey {
        ClientKey::of(IpAddr::from([198, 51, 100, n]))
    }

    #[test]
    fn a_bucket_lets_its_burst_through_then_paces() {
        let t = ManualTicker::default();
        // 1000 B/s with a 2000 B burst.
        let mut b = Bucket::new(1000.0, 2000.0);
        assert_eq!(b.reserve(1000, t.elapsed()), Duration::ZERO);
        assert_eq!(b.reserve(1000, t.elapsed()), Duration::ZERO);
        assert_eq!(b.reserve(500, t.elapsed()), 500 * MS);
        assert_eq!(b.reserve(500, t.elapsed()), 1000 * MS, "queued behind");
        t.advance(Duration::from_secs(1));
        assert_eq!(b.reserve(100, t.elapsed()), 100 * MS);
    }

    #[test]
    fn an_idle_bucket_refills_only_up_to_its_burst() {
        let t = ManualTicker::default();
        let mut b = Bucket::new(1000.0, 2000.0);
        t.advance(Duration::from_secs(3600));
        assert_eq!(b.reserve(2000, t.elapsed()), Duration::ZERO);
        assert_eq!(b.reserve(1000, t.elapsed()), Duration::from_secs(1));
    }

    #[test]
    fn a_chunk_bigger_than_the_burst_waits_for_the_excess() {
        let mut b = Bucket::new(1000.0, 500.0);
        assert_eq!(b.reserve(1500, Duration::ZERO), Duration::from_secs(1));
    }

    #[test]
    fn the_oldest_stream_gives_way() {
        let streams = Streams::new(2);
        let a = streams.open(client(1));
        let b = streams.open(client(1));
        let other = streams.open(client(2));
        assert!(!a.ended() && !b.ended());
        assert_eq!(streams.count(client(1)), 2);
        let c = streams.open(client(1));
        assert!(a.ended(), "oldest ended");
        assert!(!b.ended() && !c.ended() && !other.ended());
        assert_eq!(streams.count(client(1)), 2);
        drop(a);
        assert_eq!(streams.count(client(1)), 2, "already counted out");
        drop(b);
        assert_eq!(streams.count(client(1)), 1);
        drop((c, other));
        assert_eq!(streams.clients(), 0, "no address is kept once idle");
    }

    /// A body of `chunks` chunks of `size` bytes.
    fn body(chunks: usize, size: usize) -> Body {
        let parts: Vec<Result<Bytes, std::io::Error>> = (0..chunks)
            .map(|_| Ok(Bytes::from(vec![0; size])))
            .collect();
        Body::from_stream(futures_util::stream::iter(parts))
    }

    /// Reads the whole body, returning when (on the ticker) each chunk came.
    async fn arrivals(mut b: PacedBody, ticker: &TokioTicker) -> Vec<Duration> {
        let mut at = Vec::new();
        while let Some(frame) = b.frame().await {
            frame.unwrap();
            at.push(ticker.elapsed());
        }
        at
    }

    fn paced(
        inner: Body,
        own: Bucket,
        ceiling: &Arc<Mutex<Bucket>>,
        ticker: &TokioTicker,
        slot: Slot,
    ) -> PacedBody {
        PacedBody::new(inner, own, Arc::clone(ceiling), Arc::new(*ticker), slot)
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_goes_at_full_speed_for_its_burst_then_at_its_rate() {
        let ticker = TokioTicker::new();
        let ceiling = Arc::new(Mutex::new(Bucket::new(1e12, 1e12)));
        let streams = Streams::new(2);
        // 1000 B/s after 2000 B; ten 500 B chunks.
        let b = paced(
            body(10, 500),
            Bucket::new(1000.0, 2000.0),
            &ceiling,
            &ticker,
            streams.open(client(1)),
        );
        let at = arrivals(b, &ticker).await;
        let ms: Vec<u128> = at.iter().map(Duration::as_millis).collect();
        assert_eq!(ms, [0, 0, 0, 0, 500, 1000, 1500, 2000, 2500, 3000]);
        assert_eq!(streams.clients(), 0, "the slot is freed with the body");
    }

    #[tokio::test(start_paused = true)]
    async fn streams_share_the_ceiling() {
        let ticker = TokioTicker::new();
        // 1000 B/s for everyone together, no burst to speak of.
        let ceiling = Arc::new(Mutex::new(Bucket::new(1000.0, 1.0)));
        let streams = Streams::new(2);
        let own = || Bucket::new(1e12, 1e12);
        let one = paced(
            body(4, 500),
            own(),
            &ceiling,
            &ticker,
            streams.open(client(1)),
        );
        let two = paced(
            body(4, 500),
            own(),
            &ceiling,
            &ticker,
            streams.open(client(2)),
        );
        let (a, b) = tokio::join!(arrivals(one, &ticker), arrivals(two, &ticker));
        // 4000 bytes at 1000 B/s: the last chunk lands at about 4 s.
        let last = a.last().unwrap().max(b.last().unwrap());
        assert!((3990 * MS..=4010 * MS).contains(last), "{a:?} {b:?}");
        // Interleaved: neither finished before the other was half done.
        assert!(a[1] < b[3] && b[1] < a[3], "{a:?} {b:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_replaced_stream_ends_with_an_error() {
        let ticker = TokioTicker::new();
        let ceiling = Arc::new(Mutex::new(Bucket::new(1e12, 1e12)));
        let streams = Streams::new(1);
        let mut first = paced(
            body(10, 500),
            Bucket::new(1000.0, 500.0),
            &ceiling,
            &ticker,
            streams.open(client(1)),
        );
        assert!(first.frame().await.unwrap().is_ok());
        let second = streams.open(client(1));
        let err = first.frame().await.unwrap().unwrap_err();
        assert!(err.to_string().contains("newer stream"), "{err}");
        drop(first);
        assert_eq!(streams.count(client(1)), 1, "the new stream keeps its slot");
        drop(second);
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_chunk_is_ended_too() {
        let ticker = TokioTicker::new();
        let ceiling = Arc::new(Mutex::new(Bucket::new(1e12, 1e12)));
        let streams = Streams::new(1);
        let mut first = paced(
            body(3, 1000),
            Bucket::new(1000.0, 1000.0),
            &ceiling,
            &ticker,
            streams.open(client(1)),
        );
        assert!(first.frame().await.unwrap().is_ok());
        // The second chunk waits a second.
        let waiting = std::pin::pin!(first.frame());
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let mut waiting = waiting;
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        let _second = streams.open(client(1));
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(waiting.await.unwrap().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn trailers_and_empty_frames_pass_untouched() {
        let ticker = TokioTicker::new();
        let ceiling = Arc::new(Mutex::new(Bucket::new(1.0, 1.0)));
        let streams = Streams::new(1);
        let b = paced(
            Body::from(Bytes::new()),
            Bucket::new(1.0, 1.0),
            &ceiling,
            &ticker,
            streams.open(client(1)),
        );
        let at = arrivals(b, &ticker).await;
        assert!(at.iter().all(Duration::is_zero), "{at:?}");
    }
}
