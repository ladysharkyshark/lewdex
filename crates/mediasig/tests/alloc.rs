//! Proves that, once set up, extracting and ranking allocate nothing.
//!
//! This test binary installs a global allocator that counts calls, so it
//! must stay a single test: other tests running in parallel would be
//! counted too.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use mediasig::{AudioExtractor, ContainerStats, FRAME_BYTES, Index, Signature, VisualExtractor};

#[path = "../fixtures/mod.rs"]
mod fx;

struct Counting;

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is forwarded unchanged to the system allocator; the
// counter has no effect on the memory handed out.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Runs `f` and returns how many allocations it made.
fn allocations(f: impl FnOnce()) -> usize {
    let before = ALLOCATIONS.load(Ordering::Relaxed);
    f();
    ALLOCATIONS.load(Ordering::Relaxed) - before
}

#[test]
fn no_allocations_after_set_up() {
    // The counter itself works.
    assert_eq!(allocations(|| drop(std::hint::black_box(vec![1u8; 10]))), 1);

    // Inputs and extractors are made first; making them may allocate.
    let first_clip = fx::speechlike(3.0, 1);
    let second_clip = fx::musiclike(3.0, 2);
    let second_bytes = fx::f32le(&second_clip);
    let first_frames: Vec<[u8; FRAME_BYTES]> = fx::video(16, 1)
        .into_iter()
        .map(|f| f.try_into().unwrap())
        .collect();
    let second_frames: Vec<[u8; FRAME_BYTES]> = fx::video(16, 2)
        .into_iter()
        .map(|f| f.try_into().unwrap())
        .collect();
    let mut audio = AudioExtractor::new();
    let mut visual = VisualExtractor::new();
    let mut container = ContainerStats::new();

    // Warm-up: one whole file.
    audio.push(&first_clip);
    visual.extend(&first_frames);
    let mut sig = Signature::EMPTY;
    sig.set_audio(&audio);
    sig.set_visual(&visual);

    let n = allocations(|| {
        audio.reset();
        visual.reset();
        container.reset();
        audio.push(&second_clip);
        for frame in &second_frames {
            visual.push_frame(frame).unwrap();
        }
        container.geometry(1920, 1080, 30.0, 3.0);
        for i in 0..90u32 {
            container.packet(1000 + i, i % 30 == 0, f64::from(i) / 30.0);
        }
        let mut s = Signature::EMPTY;
        s.set_audio(&audio);
        s.set_visual(&visual);
        s.set_container(&container);
        sig = s;
    });
    assert_eq!(n, 0, "extracting a second file allocated {n} times");

    let n = allocations(|| {
        audio.reset();
        for chunk in second_bytes.chunks(4093) {
            audio.push_le_bytes(chunk);
        }
        sig.set_audio(&audio);
    });
    assert_eq!(n, 0, "extracting from bytes allocated {n} times");

    // Ranking: building the index allocates; querying must not.
    let mut rng = fx::Rng::new(5);
    let rows: Vec<Signature> = (0..500)
        .map(|_| {
            let mut b = *sig.as_bytes();
            for x in b.iter_mut().take(mediasig::SIGNATURE_LEN - 1) {
                *x = x.wrapping_add(rng.below(40) as u8);
            }
            Signature::from_bytes(b)
        })
        .collect();
    let index = Index::new(rows, Default::default());
    let n = allocations(|| {
        let q = index.query(&sig);
        let top = index.rank::<24>(&q, |r| r == 3);
        assert_eq!(top.len(), 24);
        let p = index.profile(index.signatures().iter().take(10).map(|s| (s, 1.0)));
        let best = index
            .scores(&p)
            .filter_map(|s| s.visual)
            .fold(f32::MIN, f32::max);
        assert!(best > 0.0);
        for (score, row) in top.into_sorted() {
            assert!(score <= 1.0 && row < 500);
        }
    });
    assert_eq!(n, 0, "querying allocated {n} times");
}
