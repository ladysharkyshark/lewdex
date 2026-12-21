//! The trash bin (#214): what an admin deletes is moved here, never removed
//! straight away, and stays until an admin restores it or deletes it for
//! good.
//!
//! Moving a file in is one `rename(2)`, so `TRASH_DIR` (default
//! `MEDIA_ROOT/.trash`) must be on the same mount as `MEDIA_ROOT`. Comparing
//! device numbers can't tell: two bind mounts of one filesystem (Docker
//! volumes) share `st_dev`, yet a rename between them fails with `EXDEV`.
//! So [`Trash::open`] renames a probe file from the media root into the
//! trash at startup and refuses to start if that fails.
//!
//! Inside the media root the trash must be hidden (a folder whose name
//! starts with `.`): the scan and every URL skip those, so nothing in the
//! trash is listed or served.
//!
//! The disk is the only record. Each deletion gets a folder of its own,
//! named for when it happened and the file's content ID, holding the file
//! (and a video's same-name still) under its path relative to the media
//! root:
//!
//! ```text
//! TRASH_DIR/<deleted, Unix ns>-<content ID>/<section>/<folders>/<file>
//! ```
//!
//! so names never clash, and restoring is renaming each file back.
//!
//! Deleting for good also deletes every user's like or dislike and watch
//! history entry for the file, unless another copy (same content ID) is
//! still in the library or the trash. The orgasm log keeps its entries,
//! which show the file as deleted.

use std::{
    fs, io,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use axum::{
    Form, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use maud::{Html, html};
use serde::Deserialize;

use crate::{
    beer,
    clock::{Clock, from_unix_ns, unix_ns},
    http::{
        access::{Principal, Routes},
        reply::{AppError, blocking},
    },
    library::{Kind, Library},
    mediaid::{MediaId, worker::MediaIds},
    userdata::{self, http::UserData},
    views,
};

/// The default `TRASH_DIR`, inside `MEDIA_ROOT`.
pub const DEFAULT_DIR: &str = ".trash";

/// Name of the file [`Trash::open`] moves from the media root into the trash.
const PROBE: &str = ".lewdex-trash-probe";

#[derive(Debug)]
pub struct Trash {
    /// `MEDIA_ROOT`, canonical.
    root: PathBuf,
    /// `TRASH_DIR`, canonical.
    dir: PathBuf,
}

/// One deletion: a media file, and a video's still if it had one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// Its folder's name in the trash; what the page's forms send.
    pub key: String,
    pub id: MediaId,
    pub deleted: SystemTime,
    /// Where the media file was, relative to the media root.
    pub rel: String,
    /// Every file in it (the media file and any still), relative to the
    /// media root.
    pub files: Vec<String>,
    /// Of all its files.
    pub size: u64,
}

impl Item {
    pub fn kind(&self) -> Option<Kind> {
        Kind::from_path(Path::new(&self.rel))
    }
}

/// `<ns>-<id>` back to its parts; `None` for anything else, so a key from a
/// form can never name a path outside the trash.
fn parse_key(key: &str) -> Option<(i64, MediaId)> {
    let (ns, id) = key.split_once('-')?;
    if ns.is_empty() || !ns.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((ns.parse().ok()?, id.parse().ok()?))
}

/// Every file under `dir`, as `/`-separated paths relative to it, sorted.
fn files_under(dir: &Path) -> io::Result<Vec<(String, u64)>> {
    let mut out = Vec::new();
    let mut todo = vec![(dir.to_owned(), String::new())];
    while let Some((path, rel)) = todo.pop() {
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let child = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let meta = entry.metadata()?;
            if meta.is_dir() {
                todo.push((entry.path(), child));
            } else {
                out.push((child, meta.len()));
            }
        }
    }
    out.sort();
    Ok(out)
}

impl Trash {
    /// Opens (creating it if needed) the trash at `dir` for the media root
    /// `root`, and checks that files can be renamed from one into the
    /// other. Blocking.
    pub fn open(root: &Path, dir: &Path) -> io::Result<Trash> {
        let refuse = |why: String| {
            tracing::error!("{why}");
            io::Error::new(io::ErrorKind::InvalidInput, why)
        };
        let root = root.canonicalize()?;
        fs::create_dir_all(dir)?;
        let dir = dir.canonicalize()?;
        if root.starts_with(&dir) {
            return Err(refuse(format!(
                "TRASH_DIR {} contains MEDIA_ROOT {}; it must be a folder of its own",
                dir.display(),
                root.display()
            )));
        }
        if let Ok(inside) = dir.strip_prefix(&root)
            && !inside
                .components()
                .any(|c| matches!(c, Component::Normal(n) if n.to_string_lossy().starts_with('.')))
        {
            return Err(refuse(format!(
                "TRASH_DIR {} is inside MEDIA_ROOT but not hidden, so the library would list what's in it; give it (or a folder above it) a name starting with \".\"",
                dir.display()
            )));
        }
        let (from, to) = (root.join(PROBE), dir.join(PROBE));
        let moved = fs::write(&from, b"").and_then(|()| fs::rename(&from, &to));
        let _ = fs::remove_file(&from);
        let _ = fs::remove_file(&to);
        if let Err(error) = moved {
            return Err(refuse(format!(
                "cannot move a file from MEDIA_ROOT {} into TRASH_DIR {}: {error}. They must be on the same mount (in Docker, one volume, not two of the same disk); leave TRASH_DIR unset to use {}",
                root.display(),
                dir.display(),
                root.join(DEFAULT_DIR).display()
            )));
        }
        Ok(Trash { root, dir })
    }

    /// Moves the media file at `rel` (relative to the media root) and then
    /// `extra` (its still) into a new folder of the trash. A failure to move
    /// the media file moves nothing; a still that can't be moved is logged
    /// and left. Blocking.
    pub fn put(
        &self,
        rel: &str,
        extra: &[String],
        id: MediaId,
        now: SystemTime,
    ) -> io::Result<String> {
        let key = format!("{}-{id}", unix_ns(now));
        let folder = self.dir.join(&key);
        let move_in = |rel: &str| {
            let to = folder.join(rel);
            fs::create_dir_all(to.parent().unwrap_or(&folder))?;
            fs::rename(self.root.join(rel), to)
        };
        if let Err(error) = move_in(rel) {
            let _ = fs::remove_dir_all(&folder);
            return Err(error);
        }
        for rel in extra {
            if let Err(error) = move_in(rel) {
                tracing::warn!(path = %rel, %error, "cannot move a video's still into the trash; it stays in the library");
            }
        }
        Ok(key)
    }

    /// Everything in the trash, most recently deleted first. A folder that
    /// isn't a deletion is left out. Blocking.
    pub fn list(&self) -> io::Result<Vec<Item>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            if let Some(key) = entry.file_name().to_str()
                && let Some(item) = self.item(key)?
            {
                out.push(item);
            }
        }
        out.sort_by(|a, b| b.deleted.cmp(&a.deleted).then(a.key.cmp(&b.key)));
        Ok(out)
    }

    /// The deletion with this key, if there is one. Blocking.
    pub fn item(&self, key: &str) -> io::Result<Option<Item>> {
        let Some((ns, id)) = parse_key(key) else {
            return Ok(None);
        };
        let folder = self.dir.join(key);
        if !folder.is_dir() {
            return Ok(None);
        }
        let files = files_under(&folder)?;
        // A video's still is a photo too: the video is the media file.
        let Some(rel) = files
            .iter()
            .find(|(f, _)| Kind::from_path(Path::new(f)) == Some(Kind::Video))
            .or_else(|| files.first())
            .map(|(f, _)| f.clone())
        else {
            return Ok(None);
        };
        Ok(Some(Item {
            key: key.to_owned(),
            id,
            deleted: from_unix_ns(ns),
            rel,
            size: files.iter().map(|(_, n)| n).sum(),
            files: files.into_iter().map(|(f, _)| f).collect(),
        }))
    }

    /// Puts every file of `key` back where it was. Refuses with
    /// `AlreadyExists`, moving nothing, if something is there now. Blocking.
    pub fn restore(&self, key: &str) -> io::Result<Item> {
        let item = self.item(key)?.ok_or(io::ErrorKind::NotFound)?;
        for rel in &item.files {
            if fs::symlink_metadata(self.root.join(rel)).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{rel} exists"),
                ));
            }
        }
        let folder = self.dir.join(key);
        for rel in &item.files {
            let to = self.root.join(rel);
            fs::create_dir_all(to.parent().unwrap_or(&self.root))?;
            fs::rename(folder.join(rel), to)?;
        }
        // Only empty folders are left.
        fs::remove_dir_all(&folder)?;
        Ok(item)
    }

    /// Deletes `key` for good. Blocking.
    pub fn purge(&self, key: &str) -> io::Result<Item> {
        let item = self.item(key)?.ok_or(io::ErrorKind::NotFound)?;
        fs::remove_dir_all(self.dir.join(key))?;
        Ok(item)
    }
}

/// After `gone` were deleted for good: deletes the votes and watch history
/// of each ID that no file in the library or the trash still has.
/// Blocking.
fn forget_purged(s: &TrashState, gone: &[Item]) -> io::Result<()> {
    let left = s.trash.list()?;
    let store = s.ids.pass().store();
    for item in gone {
        if store.contains_id(item.id) || left.iter().any(|l| l.id == item.id) {
            continue;
        }
        userdata::forget_media(&s.data, item.id)?;
    }
    Ok(())
}

// ------------------------------------------------------------------ routes

#[derive(Clone)]
pub struct TrashState {
    pub trash: Arc<Trash>,
    pub lib: Arc<Library>,
    pub ids: Arc<MediaIds>,
    pub data: Arc<UserData>,
    pub clock: Arc<dyn Clock>,
}

pub fn routes(state: TrashState) -> Routes {
    Routes {
        admin_pages: Router::new()
            .route("/admin/delete", post(delete))
            .route("/admin/trash", get(page))
            .route("/admin/trash/restore", post(restore))
            .route("/admin/trash/purge", post(purge))
            .route("/admin/trash/empty", post(empty))
            .with_state(state),
        ..Routes::default()
    }
}

/// While `EDITING` is off: the trash page says why there is nothing to do.
pub fn routes_off() -> Routes {
    Routes {
        admin_pages: Router::new().route(
            "/admin/trash",
            get(|| async {
                views::page(
                    "Trash",
                    html! {
                        section.auth-page {
                            h1 { "Trash" }
                            p { "Deleting is off, because editing is (" code { "EDITING=off" } "): Lewdex doesn't change the media folder." }
                        }
                    },
                )
            }),
        ),
        ..Routes::default()
    }
}

#[derive(Deserialize)]
struct DeleteForm {
    path: String,
}

/// Moves a media file (and its still) to the trash, then goes to its folder.
async fn delete(
    State(s): State<TrashState>,
    who: Principal,
    Form(form): Form<DeleteForm>,
) -> Result<Response, AppError> {
    let rel = form.path.trim_matches('/').to_owned();
    if !who.can_view(&rel) {
        return Err(AppError::not_found());
    }
    let r = rel.clone();
    let moved = blocking(move || {
        let Some((path, kind, _)) = s.lib.media_file(&r) else {
            return Ok(None);
        };
        let id = s.ids.pass().ensure(&r, &path)?;
        let still: Vec<String> = match kind {
            Kind::Video => s
                .lib
                .video_still(&r)
                .into_iter()
                .filter_map(|(p, _)| {
                    let name = p.file_name()?.to_str()?;
                    Some(match r.rsplit_once('/') {
                        Some((folder, _)) => format!("{folder}/{name}"),
                        None => name.to_owned(),
                    })
                })
                .collect(),
            Kind::Photo => Vec::new(),
        };
        s.trash.put(&r, &still, id, s.clock.now()).map(Some)
    })
    .await?;
    match moved {
        Ok(Some(_)) => {
            tracing::info!(path = %rel, "moved to the trash");
            let folder = rel.rsplit_once('/').map_or("", |(f, _)| f);
            Ok(Redirect::to(&views::url("", folder)).into_response())
        }
        Ok(None) => Err(AppError::not_found()),
        Err(error) => {
            tracing::error!(path = %rel, %error, "cannot move to the trash");
            Err(AppError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The file couldn't be moved to the trash.",
            ))
        }
    }
}

#[derive(Deserialize)]
struct ItemForm {
    item: String,
}

/// The trash page, with `error` above the list. Answers 500 if the trash
/// can't be read.
async fn view(s: &TrashState, status: StatusCode, error: Option<&str>) -> Response {
    let trash = Arc::clone(&s.trash);
    let items = match blocking(move || trash.list()).await {
        Ok(Ok(items)) => items,
        Ok(Err(error)) => {
            tracing::error!(%error, "cannot read the trash");
            return AppError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The trash couldn't be read.",
            )
            .into_response();
        }
        Err(error) => return error.into_response(),
    };
    let total: u64 = items.iter().map(|i| i.size).sum();
    let body = html! {
        section.auth-page {
            div.row.auth-head {
                h1.max { "Trash" }
                @if !items.is_empty() {
                    (confirm(
                        "empty-trash",
                        "Empty the trash",
                        "Empty the trash?",
                        &format!(
                            "{} {} ({}) will be deleted for good. Likes, dislikes and watch history for them are deleted too; orgasm log entries stay.",
                            items.len(),
                            if items.len() == 1 { "file" } else { "files" },
                            views::fmt::bytes(total)
                        ),
                        "/admin/trash/empty",
                        None,
                    ))
                }
            }
            p { "Deleted files wait here until you restore them or delete them for good." }
            @if let Some(e) = error {
                div.auth-alert.error-container role="alert" { (beer::icon("error")) span { (e) } }
            }
            @if items.is_empty() {
                p.empty { "The trash is empty." }
            } @else {
                ul.list.border.auth-list.trash-list {
                    @for (n, item) in items.iter().enumerate() {
                        @let name = item.rel.rsplit('/').next().unwrap_or(&item.rel);
                        li {
                            (beer::icon(match item.kind() { Some(Kind::Photo) => "image", _ => "movie" }))
                            div.max {
                                strong.trash-name { (name) }
                                div.auth-sub {
                                    code { (item.rel) }
                                    " · " (views::fmt::bytes(item.size))
                                    @let at = userdata::http::when(item.deleted);
                                    // `YYYY-MM-DD HH:MM UTC`: no script turns it into local time here.
                                    " · deleted " time datetime=(at) { (at.get(..10).unwrap_or_default()) " " (at.get(11..16).unwrap_or_default()) " UTC" }
                                }
                            }
                            div.auth-actions {
                                form method="post" action="/admin/trash/restore" {
                                    input type="hidden" name="item" value=(item.key);
                                    button.border.small type="submit" { (beer::icon("restore_from_trash")) span { "Restore" } }
                                }
                                (confirm(
                                    &format!("purge-{n}"),
                                    "Delete for good",
                                    "Delete this file for good?",
                                    &format!("{name} ({}) can't be restored afterwards. Likes, dislikes and watch history for it are deleted too; orgasm log entries stay.", views::fmt::bytes(item.size)),
                                    "/admin/trash/purge",
                                    Some(&item.key),
                                ))
                            }
                        }
                    }
                }
            }
        }
    };
    (status, views::page("Trash", body)).into_response()
}

/// A button that asks in a dialog before it posts `action` (with `item`),
/// as the account pages' confirmations do.
fn confirm(
    id: &str,
    label: &str,
    question: &str,
    detail: &str,
    action: &str,
    item: Option<&str>,
) -> Html {
    html! {
        button.border.small.error-text type="button" popovertarget=(id) { (beer::icon("delete_forever")) span { (label) } }
        dialog #(id) popover {
            h2.auth-dialog-title { (question) }
            p { (detail) }
            div.row.right-align {
                button.transparent type="button" popovertarget=(id) popovertargetaction="hide" { "Cancel" }
                form method="post" action=(action) {
                    @if let Some(item) = item { input type="hidden" name="item" value=(item); }
                    button.error type="submit" { (label) }
                }
            }
        }
    }
}

async fn page(State(s): State<TrashState>) -> Response {
    view(&s, StatusCode::OK, None).await
}

async fn restore(State(s): State<TrashState>, Form(form): Form<ItemForm>) -> Response {
    let trash = Arc::clone(&s.trash);
    match blocking(move || trash.restore(&form.item)).await {
        Ok(Ok(item)) => {
            tracing::info!(path = %item.rel, "restored from the trash");
            Redirect::to("/admin/trash").into_response()
        }
        Ok(Err(e)) if e.kind() == io::ErrorKind::NotFound => {
            view(
                &s,
                StatusCode::NOT_FOUND,
                Some("That isn't in the trash any more."),
            )
            .await
        }
        Ok(Err(e)) if e.kind() == io::ErrorKind::AlreadyExists => {
            view(
                &s,
                StatusCode::CONFLICT,
                Some("Something else is where that file was. Move it away, then restore again."),
            )
            .await
        }
        Ok(Err(error)) => {
            tracing::error!(%error, "cannot restore from the trash");
            view(
                &s,
                StatusCode::INTERNAL_SERVER_ERROR,
                Some("The file couldn't be restored."),
            )
            .await
        }
        Err(error) => error.into_response(),
    }
}

async fn purge(State(s): State<TrashState>, Form(form): Form<ItemForm>) -> Response {
    let st = s.clone();
    let done = blocking(move || {
        let item = st.trash.purge(&form.item)?;
        forget_purged(&st, std::slice::from_ref(&item))?;
        Ok::<_, io::Error>(item)
    });
    match done.await {
        Ok(Ok(item)) => {
            tracing::info!(path = %item.rel, "deleted for good");
            Redirect::to("/admin/trash").into_response()
        }
        Ok(Err(e)) if e.kind() == io::ErrorKind::NotFound => {
            view(
                &s,
                StatusCode::NOT_FOUND,
                Some("That isn't in the trash any more."),
            )
            .await
        }
        Ok(Err(error)) => {
            tracing::error!(%error, "cannot delete from the trash");
            view(
                &s,
                StatusCode::INTERNAL_SERVER_ERROR,
                Some("The file couldn't be deleted."),
            )
            .await
        }
        Err(error) => error.into_response(),
    }
}

async fn empty(State(s): State<TrashState>) -> Response {
    let st = s.clone();
    let done = blocking(move || {
        let mut gone = Vec::new();
        for item in st.trash.list()? {
            gone.push(st.trash.purge(&item.key)?);
        }
        forget_purged(&st, &gone)?;
        Ok::<_, io::Error>(gone.len())
    });
    match done.await {
        Ok(Ok(files)) => {
            tracing::info!(files, "emptied the trash");
            Redirect::to("/admin/trash").into_response()
        }
        Ok(Err(error)) => {
            tracing::error!(%error, "cannot empty the trash");
            view(
                &s,
                StatusCode::INTERNAL_SERVER_ERROR,
                Some("The trash couldn't be emptied completely."),
            )
            .await
        }
        Err(error) => error.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::scratch;

    fn id(n: u8) -> MediaId {
        MediaId([n; 16])
    }

    fn setup() -> (tempfile::TempDir, PathBuf, Trash) {
        let tmp = scratch();
        let root = tmp.path().join("media");
        fs::create_dir_all(root.join("pro/S")).unwrap();
        let trash = Trash::open(&root, &root.join(DEFAULT_DIR)).unwrap();
        let root = root.canonicalize().unwrap();
        (tmp, root, trash)
    }

    #[test]
    fn keys_only_name_deletions() {
        let key = format!("123-{}", id(7));
        assert_eq!(parse_key(&key), Some((123, id(7))));
        for bad in [
            "",
            "123",
            "-x",
            "../1-x",
            &format!("+1-{}", id(7)),
            &format!("1-{}/..", id(7)),
        ] {
            assert_eq!(parse_key(bad), None, "{bad}");
        }
    }

    #[test]
    fn put_list_restore_and_purge() {
        let (_tmp, root, trash) = setup();
        fs::write(root.join("pro/S/a.mp4"), b"video").unwrap();
        fs::write(root.join("pro/S/a.jpg"), b"still").unwrap();
        fs::write(root.join("pro/S/b.jpg"), b"photo").unwrap();
        let at = from_unix_ns(1_000);
        let a = trash
            .put("pro/S/a.mp4", &["pro/S/a.jpg".into()], id(1), at)
            .unwrap();
        let b = trash
            .put("pro/S/b.jpg", &[], id(2), from_unix_ns(2_000))
            .unwrap();
        assert!(!root.join("pro/S/a.mp4").exists() && !root.join("pro/S/a.jpg").exists());

        let items = trash.list().unwrap();
        assert_eq!(
            items.iter().map(|i| i.key.as_str()).collect::<Vec<_>>(),
            [b.as_str(), a.as_str()],
            "newest first"
        );
        let item = &items[1];
        assert_eq!(
            (item.rel.as_str(), item.id, item.deleted, item.size),
            ("pro/S/a.mp4", id(1), at, 10)
        );
        assert_eq!(item.files, ["pro/S/a.jpg", "pro/S/a.mp4"]);
        assert_eq!(items[0].kind(), Some(Kind::Photo));

        trash.restore(&a).unwrap();
        assert_eq!(fs::read(root.join("pro/S/a.mp4")).unwrap(), b"video");
        assert_eq!(fs::read(root.join("pro/S/a.jpg")).unwrap(), b"still");
        assert!(trash.item(&a).unwrap().is_none());

        trash.purge(&b).unwrap();
        assert!(trash.list().unwrap().is_empty());
        assert!(!root.join(DEFAULT_DIR).join(&b).exists());
    }

    #[test]
    fn the_same_path_deleted_twice_keeps_both() {
        let (_tmp, root, trash) = setup();
        fs::write(root.join("pro/S/a.mp4"), b"one").unwrap();
        trash
            .put("pro/S/a.mp4", &[], id(1), from_unix_ns(1))
            .unwrap();
        fs::write(root.join("pro/S/a.mp4"), b"two").unwrap();
        trash
            .put("pro/S/a.mp4", &[], id(2), from_unix_ns(2))
            .unwrap();
        assert_eq!(trash.list().unwrap().len(), 2);
    }

    #[test]
    fn restore_never_overwrites() {
        let (_tmp, root, trash) = setup();
        fs::write(root.join("pro/S/a.mp4"), b"old").unwrap();
        let key = trash
            .put("pro/S/a.mp4", &[], id(1), from_unix_ns(1))
            .unwrap();
        fs::write(root.join("pro/S/a.mp4"), b"new").unwrap();
        let err = trash.restore(&key).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(root.join("pro/S/a.mp4")).unwrap(), b"new");
        assert!(trash.item(&key).unwrap().is_some());
    }

    #[test]
    fn restore_recreates_missing_folders() {
        let (_tmp, root, trash) = setup();
        fs::write(root.join("pro/S/a.mp4"), b"v").unwrap();
        let key = trash
            .put("pro/S/a.mp4", &[], id(1), from_unix_ns(1))
            .unwrap();
        fs::remove_dir(root.join("pro/S")).unwrap();
        trash.restore(&key).unwrap();
        assert!(root.join("pro/S/a.mp4").is_file());
    }

    #[test]
    fn a_missing_file_moves_nothing() {
        let (_tmp, _root, trash) = setup();
        assert!(
            trash
                .put("pro/S/none.mp4", &[], id(1), from_unix_ns(1))
                .is_err()
        );
        assert!(trash.list().unwrap().is_empty());
    }

    #[test]
    fn unknown_keys_are_not_found() {
        let (_tmp, _root, trash) = setup();
        for key in ["../media", "x", &format!("1-{}", id(1))] {
            assert_eq!(
                trash.restore(key).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
            assert_eq!(
                trash.purge(key).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
        }
    }

    #[test]
    fn where_the_trash_may_be() {
        let tmp = scratch();
        let root = tmp.path().join("media");
        fs::create_dir_all(&root).unwrap();
        // Inside the media root only when hidden.
        assert!(Trash::open(&root, &root.join("trash")).is_err());
        assert!(Trash::open(&root, &root.join(".bin/trash")).is_ok());
        // Not the root itself, nor above it.
        assert!(Trash::open(&root, &root).is_err());
        assert!(Trash::open(&root, tmp.path()).is_err());
        // Beside it, on the same mount, is fine; the probe leaves nothing.
        let beside = tmp.path().join("trash");
        Trash::open(&root, &beside).unwrap();
        assert!(fs::read_dir(&beside).unwrap().next().is_none());
        assert!(!root.join(PROBE).exists());
    }

    #[test]
    fn a_trash_on_another_mount_is_refused() {
        // /dev/shm is a tmpfs of its own on Linux; skip where it isn't there.
        let Ok(other) = tempfile::tempdir_in("/dev/shm") else {
            return;
        };
        let tmp = scratch();
        let dev = |p: &Path| std::os::unix::fs::MetadataExt::dev(&fs::metadata(p).unwrap());
        if dev(tmp.path()) == dev(other.path()) {
            return;
        }
        let err = Trash::open(tmp.path(), other.path()).unwrap_err();
        assert!(err.to_string().contains("same mount"), "{err}");
    }
}
