//! Content IDs follow the catalogue: new files are hashed, and a moved file
//! keeps its ID.

use super::*;
use crate::mediaid::MediaId;

fn zeros(len: usize) -> MediaId {
    // These test files aren't real MP4s, so they are hashed whole.
    MediaId::from_u128(xxhash_rust::xxh3::xxh3_128(&vec![0; len]))
}

#[tokio::test]
async fn ids_follow_the_library_through_moves() {
    let app = app(&[
        ("pro/S/a.mp4".to_owned(), 10),
        ("pro/S/b.mp4".to_owned(), 20),
    ]);
    let ids = Arc::clone(app.state.media_ids.pass().store());
    eventually("both files to be hashed", || ids.len() == 2).await;
    assert_eq!(ids.get("pro/S/a.mp4").map(|r| r.1), Some(zeros(10)));
    assert_eq!(ids.get("pro/S/b.mp4").map(|r| r.1), Some(zeros(20)));

    std::fs::create_dir_all(app.media.join("pro/T")).unwrap();
    std::fs::rename(
        app.media.join("pro/S/a.mp4"),
        app.media.join("pro/T/moved.mp4"),
    )
    .unwrap();
    write(&app.media, "pro/S/new.mp4", 30);
    app.state.lib.tasks().rescan.trigger().unwrap();
    eventually("the move and the new file to arrive", || {
        ids.get("pro/T/moved.mp4").is_some() && ids.get("pro/S/new.mp4").is_some()
    })
    .await;
    assert_eq!(ids.get("pro/S/a.mp4"), None);
    assert_eq!(ids.rels_of(zeros(10)), ["pro/T/moved.mp4"]);
    assert_eq!(ids.get("pro/S/new.mp4").map(|r| r.1), Some(zeros(30)));

    // The catalogue's records carry them too.
    let content = |rel: &str| {
        app.state
            .lib
            .index()
            .with_files(|t| t.get(t.id_of(rel)?)?.content_id())
    };
    eventually("the catalogue to have every ID", || {
        content("pro/T/moved.mp4").is_some() && content("pro/S/new.mp4").is_some()
    })
    .await;
    assert_eq!(content("pro/T/moved.mp4"), Some(zeros(10)));
    assert_eq!(content("pro/S/b.mp4"), Some(zeros(20)));
    assert_eq!(content("pro/S/new.mp4"), Some(zeros(30)));
}
