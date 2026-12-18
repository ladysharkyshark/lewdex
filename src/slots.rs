//! A counting semaphore with two queues. Freed slots go to the oldest
//! [`Priority::Viewing`] waiter first, and to [`Priority::Background`]
//! waiters only when nobody is viewing. Each queue is first come, first
//! served.

use std::{
    collections::VecDeque,
    sync::{Mutex, MutexGuard},
};

use tokio::sync::oneshot;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    /// Work nobody is looking at yet, such as the full-library backfill.
    Background,
    /// Someone is waiting for it on screen.
    Viewing,
}

pub struct Slots {
    state: Mutex<State>,
}

struct State {
    free: usize,
    viewing: VecDeque<oneshot::Sender<()>>,
    background: VecDeque<oneshot::Sender<()>>,
}

/// Holds one slot until dropped.
#[must_use = "the slot is freed when the permit is dropped"]
pub struct Permit<'a> {
    slots: &'a Slots,
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.slots.release();
    }
}

/// A queued request. If it is dropped after a slot was handed to it but
/// before it was taken, the slot is passed on.
struct Waiter<'a> {
    rx: oneshot::Receiver<()>,
    slots: &'a Slots,
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        self.rx.close();
        if self.rx.try_recv().is_ok() {
            self.slots.release();
        }
    }
}

impl Slots {
    pub fn new(n: usize) -> Self {
        Self {
            state: Mutex::new(State {
                free: n,
                viewing: VecDeque::new(),
                background: VecDeque::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits for a slot. Cancel-safe: dropping the future gives up its place
    /// (or the slot it was just handed).
    pub async fn acquire(&self, priority: Priority) -> Permit<'_> {
        let mut waiter = {
            let mut s = self.lock();
            // A free slot means both queues are empty: a freed slot is
            // handed straight to a waiter when there is one.
            if s.free > 0 {
                s.free -= 1;
                return Permit { slots: self };
            }
            let (tx, rx) = oneshot::channel();
            match priority {
                Priority::Viewing => s.viewing.push_back(tx),
                Priority::Background => s.background.push_back(tx),
            }
            Waiter { rx, slots: self }
        };
        // The sender is only dropped after a successful send or by `release`
        // skipping a closed receiver, which this is not.
        let _ = (&mut waiter.rx).await;
        // Taken: the waiter must not hand it on again.
        std::mem::forget(waiter);
        Permit { slots: self }
    }

    /// Hands a slot to the next waiter, or frees it.
    fn release(&self) {
        let mut s = self.lock();
        loop {
            let next = match s.viewing.pop_front() {
                Some(tx) => tx,
                None => match s.background.pop_front() {
                    Some(tx) => tx,
                    None => {
                        s.free += 1;
                        return;
                    }
                },
            };
            if next.send(()).is_ok() {
                return;
            }
            // That waiter went away; try the next one.
        }
    }

    /// Live waiters: viewing, background.
    #[cfg(test)]
    pub fn queued(&self) -> (usize, usize) {
        // Waiters that went away stay queued until a release skips them.
        let s = self.lock();
        let live = |q: &VecDeque<oneshot::Sender<()>>| q.iter().filter(|t| !t.is_closed()).count();
        (live(&s.viewing), live(&s.background))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        pin::pin,
        sync::{Arc, Mutex},
        task::{Context, Poll, Waker},
    };

    use super::*;

    fn poll<F: Future>(f: std::pin::Pin<&mut F>) -> Poll<F::Output> {
        f.poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn viewing_waiters_go_before_background_ones() {
        let slots = Slots::new(1);
        let held = pin!(slots.acquire(Priority::Background));
        let Poll::Ready(held) = poll(held) else {
            panic!("a free slot is taken at once")
        };

        let order = Arc::new(Mutex::new(Vec::new()));
        let mut bg = pin!(async {
            let _p = slots.acquire(Priority::Background).await;
            order.lock().unwrap().push("background");
        });
        let mut view1 = pin!(async {
            let _p = slots.acquire(Priority::Viewing).await;
            order.lock().unwrap().push("view 1");
        });
        let mut view2 = pin!(async {
            let _p = slots.acquire(Priority::Viewing).await;
            order.lock().unwrap().push("view 2");
        });
        assert!(poll(bg.as_mut()).is_pending());
        assert!(poll(view1.as_mut()).is_pending());
        assert!(poll(view2.as_mut()).is_pending());
        assert_eq!(slots.queued(), (2, 1));

        drop(held);
        // Each finishes (and frees its slot) when polled after being handed one.
        assert!(poll(bg.as_mut()).is_pending(), "behind the viewers");
        assert!(poll(view2.as_mut()).is_pending(), "behind view 1");
        assert!(poll(view1.as_mut()).is_ready());
        assert!(poll(bg.as_mut()).is_pending());
        assert!(poll(view2.as_mut()).is_ready());
        assert!(poll(bg.as_mut()).is_ready());
        assert_eq!(*order.lock().unwrap(), ["view 1", "view 2", "background"]);
        assert_eq!(slots.lock().free, 1);
    }

    #[test]
    fn a_waiter_that_goes_away_passes_its_slot_on() {
        let slots = Slots::new(1);
        let Poll::Ready(held) = poll(pin!(slots.acquire(Priority::Viewing))) else {
            panic!()
        };
        {
            // Queued, then dropped before a slot came free.
            let gone = pin!(slots.acquire(Priority::Viewing));
            assert!(poll(gone).is_pending());
        }
        let mut handed = Box::pin(slots.acquire(Priority::Viewing));
        assert!(poll(handed.as_mut()).is_pending());
        let mut last = pin!(slots.acquire(Priority::Background));
        assert!(poll(last.as_mut()).is_pending());

        drop(held); // skips the dropped waiter, hands it to `handed`
        drop(handed); // handed a slot but never took it: goes to `last`
        let Poll::Ready(last) = poll(last.as_mut()) else {
            panic!("the slot was not passed on")
        };
        assert_eq!(slots.lock().free, 0);
        drop(last);
        assert_eq!(slots.lock().free, 1);
    }
}
