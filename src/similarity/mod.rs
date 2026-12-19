//! Similarity features (#67): a mediasig [`Signature`](mediasig::Signature)
//! for every library file, keyed by its content [`MediaId`](crate::mediaid::MediaId),
//! for the recommender's visual, container and audio families.

pub mod extract;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the recommender reads it from #68 on")
)]
pub mod store;
pub mod worker;
