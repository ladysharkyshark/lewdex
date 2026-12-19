//! #68 over HTTP: the features store feeds the recommender, and
//! `REC_DEBUG` shows per-card scores to admins only.

use super::*;

use mediasig::{Family, SIGNATURE_LEN, Signature};
use vaultauth::{Identity, UserId};

use crate::{library::Kind, meta::model::Stamp, recommend::Config, sections::Visibility};

fn user() -> Identity {
    Identity::User {
        id: format!("{:032x}", 7).parse::<UserId>().unwrap(),
        admin: false,
    }
}

async fn get_as(app: &TestApp, who: &Identity, uri: &str) -> String {
    let mut req = Request::get(uri)
        .header(header::HOST, "localhost")
        .body(Body::empty())
        .unwrap();
    req.extensions_mut()
        .insert(vaultauth::AssumeIdentity(who.clone()));
    let resp = call(app, req).await;
    assert_eq!(resp.status(), StatusCode::OK, "{uri}");
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

/// A signature with only the visual family, its values following `look`.
fn visual(look: u8) -> Signature {
    let mut b = [0u8; SIGNATURE_LEN];
    for (i, v) in b.iter_mut().take(115).enumerate() {
        *v = ((i as u32 * (u32::from(look) * 37 + 11)) % 251) as u8;
    }
    b[SIGNATURE_LEN - 1] = Family::Visual.bit();
    Signature::from_bytes(b)
}

/// Waits for the content ID of `rel`, as the file is now.
async fn content_id(app: &TestApp, rel: &str) -> crate::mediaid::MediaId {
    let stamp = Stamp::of(&std::fs::metadata(app.media.join(rel)).unwrap());
    let ids = app.state.media_ids.store();
    let mut id = None;
    eventually("the content ID", || {
        id = ids.id_of(rel, stamp);
        id.is_some()
    })
    .await;
    id.unwrap()
}

fn debug_on() -> Config {
    Config {
        debug: true,
        ..Config::default()
    }
}

#[tokio::test]
async fn signatures_from_the_features_store_rank_more_like_this() {
    // Three folders: nothing in the metadata links them.
    let app = app(&[
        ("pro/A/q.mp4".to_owned(), 1),
        ("pro/B/twin.mp4".to_owned(), 2),
        ("pro/C/other.mp4".to_owned(), 3),
    ]);
    let rec = &app.state.recommend;
    eventually("the recommender to see the library", || {
        rec.more_like_this("pro/C/other.mp4", None).is_empty()
            && rec.explain_like("pro/A/q.mp4", &[]).is_empty()
    })
    .await;
    let ids = [
        content_id(&app, "pro/A/q.mp4").await,
        content_id(&app, "pro/B/twin.mp4").await,
        content_id(&app, "pro/C/other.mp4").await,
    ];
    // These aren't real videos: let the features pass give up on them
    // first, so only the hand-made signatures below are in the store.
    app.state.features.wait_idle().await;
    assert!(rec.more_like_this("pro/A/q.mp4", None).is_empty());

    let store = app.state.features.store();
    store.put(ids[0], Kind::Video, visual(1));
    store.put(ids[1], Kind::Video, visual(1));
    store.put(ids[2], Kind::Video, visual(4));
    assert!(store.publish());
    let picks = rec.more_like_this("pro/A/q.mp4", None);
    assert_eq!(
        picks.first().map(|r| &**r),
        Some("pro/B/twin.mp4"),
        "the file that looks the same comes first: {picks:?}"
    );
}

#[tokio::test]
async fn rec_debug_scores_are_for_admins_only() {
    let files = [
        ("pro/S/a.mp4".to_owned(), 1),
        ("pro/S/b.mp4".to_owned(), 2),
        ("pro/S/c.mp4".to_owned(), 3),
        // A feature every file has links nothing: give the studio a rival.
        ("pro/T/d.mp4".to_owned(), 4),
    ];
    for (config, shown) in [(debug_on(), true), (Config::default(), false)] {
        let app = app_with(&files, config);
        app.state.sections.set("pro", Visibility::Users).unwrap();
        eventually("the recommender to see the library", || {
            app.state
                .recommend
                .more_like_this("pro/S/a.mp4", None)
                .len()
                == 2
        })
        .await;
        let admin = crate::testutil::member(true);
        let html = get_as(&app, &admin, "/view/pro/S/a.mp4").await;
        assert_eq!(
            html.contains(r#"class="rec-why""#),
            shown,
            "admin, {config:?}"
        );
        if shown {
            // Every card: the blended score, each family, and the studio
            // they share.
            assert_eq!(html.matches(r#"class="rec-why""#).count(), 2);
            assert!(html.contains("metadata 1.00 · visual – · container – · audio –"));
            assert!(html.contains("studio &quot;s&quot;"), "{html}");
        }
        let html = get_as(&app, &user(), "/view/pro/S/a.mp4").await;
        assert!(!html.contains("rec-why"), "a user never sees them");
    }
}

#[tokio::test]
async fn rec_debug_explains_for_you_to_the_admin_it_is_for() {
    let files = [
        ("pro/S1/a.mp4".to_owned(), 1),
        ("pro/S1/b.mp4".to_owned(), 2),
        ("pro/S2/x.mp4".to_owned(), 3),
    ];
    let app = app_with(&files, debug_on());
    app.state.sections.set("pro", Visibility::Users).unwrap();
    eventually("the recommender to see the library", || {
        app.state
            .recommend
            .more_like_this("pro/S1/a.mp4", None)
            .len()
            == 1
    })
    .await;
    content_id(&app, "pro/S1/a.mp4").await;
    let admin = crate::testutil::member(true);
    // No signals yet: the newest list has nothing to explain.
    let html = get_as(&app, &admin, "/").await;
    assert!(!html.contains("rec-why"));

    let mut req = Request::post("/api/rating")
        .header(header::HOST, "localhost")
        .header(header::ORIGIN, "http://localhost")
        .header("X-PornVault-Request", "1")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::json!({ "path": "pro/S1/a.mp4", "vote": "like" }).to_string(),
        ))
        .unwrap();
    req.extensions_mut()
        .insert(vaultauth::AssumeIdentity(admin.clone()));
    assert_eq!(call(&app, req).await.status(), StatusCode::OK);

    for uri in ["/", "/for-you/videos"] {
        let html = get_as(&app, &admin, uri).await;
        assert_eq!(html.matches(r#"class="rec-why""#).count(), 3, "{uri}");
        // The liked file itself is pushed down, and says so.
        assert!(
            html.contains(" · ×0.5 · studio &quot;s1&quot;"),
            "{uri}: {html}"
        );
    }
}
