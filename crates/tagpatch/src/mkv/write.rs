//! Matroska rewrite: plans an edited copy of a file without re-muxing anything.
//!
//! Layout of the output Segment (original order is kept, only these change):
//!
//! ```text
//! [SeekHead (new, fixed-width positions)]   at the slot of the first old SeekHead
//! [every other element, byte for byte]      Info, Tracks, Chapters, Void, unknown...
//! [Attachments]  [Tags]                     edited in place (or created before the
//!                                           first Cluster when missing)
//! [Clusters, streamed from the source]
//! [Cues (CueClusterPosition re-pointed)]
//! ```
//!
//! Everything is planned as a list of `Item`s made of `Piece`s (literal bytes or
//! ranges of the source), so sizes and positions are known before one byte is
//! written, and Cluster data is copied in 1 MiB chunks, never held in memory.
//! Cue positions and SeekHead positions are written with a fixed width, which
//! makes the layout a single pass (no size/position feedback loop) and a second
//! edit of an already edited file a byte-identical no-op.
//!
//! **Keeping the layout still.** Each rebuilt element (SeekHead, Tags,
//! Attachments) is followed by a Void element that absorbs the difference in size
//! (the old element plus any Voids right behind it make up its "footprint"). When
//! the new element fits the footprint nothing after it moves, so every unchanged
//! piece keeps its offset and the plan is in place: the caller only has to
//! overwrite the rebuilt elements in a copy of the file.
//! When it does not fit, the element grows by [`Options::padding`] bytes of fresh
//! Void, which shifts the Clusters: the file is written out whole once, and the
//! next edits fit.

use std::collections::HashSet;
use std::io::{BufReader, Read, Seek, SeekFrom};

use super::attach::{self, encode_attached_file};
use super::ebml::{
    self, Elem, assemble_master, bad, body_of, id, read_body, scan_slice, void_bytes, whole,
};
use super::tags;
use super::{Edit, Options};
use crate::plan::{Piece, Plan, pieces_len};
use crate::{Error, Result as Res};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    SeekHead,
    Info,
    Tracks,
    Chapters,
    Attachments,
    Tags,
    Cues,
    Cluster,
    Other(u32),
}

struct Item {
    kind: Kind,
    /// The source element this item came from (`None` for new elements).
    src: Option<Elem>,
    pieces: Vec<Piece>,
}

impl Item {
    fn len(&self) -> u64 {
        pieces_len(&self.pieces)
    }
    fn bytes(kind: Kind, b: Vec<u8>) -> Item {
        Item {
            kind,
            src: None,
            pieces: vec![Piece::Bytes(b)],
        }
    }
    /// Position in the source, relative to the Segment data start.
    fn old_rel(&self, data_start: u64) -> Option<u64> {
        self.src.map(|e| e.start - data_start)
    }
}

fn is_void(it: &Item) -> bool {
    it.kind == Kind::Other(id::VOID)
}

/// Gives item `idx` its new `pieces`, padded with a Void so that it ends where
/// its old footprint ended whenever it can: the old element plus the unchanged
/// Voids directly behind it. Those Voids are folded in (their pieces cleared;
/// the caller drops empty items). If the new content does not fit, `slack`
/// bytes of padding are added instead, which moves what follows.
fn fit(items: &mut [Item], idx: usize, mut pieces: Vec<Piece>, slack: u64) {
    let mut foot = items[idx].src.map_or(0, |e| e.total());
    let mut n = idx + 1;
    while n < items.len()
        && is_void(&items[n])
        && items[n].src.is_some()
        && !items[n].pieces.is_empty()
    {
        foot += items[n].len();
        n += 1;
    }
    let pad = match foot.checked_sub(pieces_len(&pieces)) {
        Some(0) => 0,
        Some(r) if r >= 2 => r,
        _ => slack,
    };
    if pad > 0 {
        pieces.push(Piece::Bytes(void_bytes(pad)));
    }
    for it in &mut items[idx + 1..n] {
        it.pieces.clear();
    }
    items[idx].pieces = pieces;
}

/// Whether the element belongs in the new SeekHead without having been there before.
fn always_indexed(k: Kind) -> bool {
    matches!(
        k,
        Kind::Info | Kind::Tracks | Kind::Chapters | Kind::Attachments | Kind::Tags | Kind::Cues
    )
}

fn seek_id(item: &Item) -> u32 {
    match item.kind {
        Kind::Info => id::INFO,
        Kind::Tracks => id::TRACKS,
        Kind::Chapters => id::CHAPTERS,
        Kind::Attachments => id::ATTACHMENTS,
        Kind::Tags => id::TAGS,
        Kind::Cues => id::CUES,
        Kind::Cluster => id::CLUSTER,
        Kind::SeekHead => id::SEEKHEAD,
        Kind::Other(i) => i,
    }
}

/// `SeekHead` with 8-byte positions.
fn seekhead_bytes(entries: &[(u32, u64)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (eid, pos) in entries {
        let idb = ebml::id_bytes(*eid);
        let mut seek = ebml::element_bytes(id::SEEK_ID, &idb);
        seek.extend(ebml::uint8_element(id::SEEK_POSITION, *pos));
        body.extend(ebml::element_bytes(id::SEEK, &seek));
    }
    ebml::element_bytes(id::SEEKHEAD, &body)
}

/// The master elements followed on the way from `Cues` to the positions that
/// need re-pointing: `CuePoint`, then `CueTrackPositions`, then `CueReference`.
const CUE_PATH: [u32; 3] = [id::CUE_POINT, id::CUE_TRACK_POSITIONS, id::CUE_REFERENCE];

/// `CueClusterPosition`-style fields are re-pointed through `map`; widths are fixed.
/// `depth` is the number of [`CUE_PATH`] levels above `body`; a master element
/// is only entered where the format puts it, so a file cannot nest CuePoints a
/// million deep and overflow the stack, and anything elsewhere is copied as is.
fn remap_children(body: &[u8], depth: usize, map: &dyn Fn(u64) -> u64) -> Res<(bool, Vec<u8>)> {
    let (crc, inner) = ebml::strip_crc(body);
    let mut out = Vec::with_capacity(inner.len() + inner.len() / 4);
    for e in scan_slice(inner)? {
        let b = body_of(inner, &e);
        let raw = &inner[e.start as usize..e.end() as usize];
        match e.id {
            _ if CUE_PATH.get(depth) == Some(&e.id) => {
                let (c, kids) = remap_children(b, depth + 1, map)?;
                out.extend(ebml::master_bytes(e.id, &kids, c));
            }
            id::CUE_CLUSTER_POSITION | id::CUE_REF_CLUSTER if depth >= 2 => {
                out.extend(ebml::uint8_element(e.id, map(ebml::read_uint(b))));
            }
            id::CUE_CODEC_STATE | id::CUE_REF_CODEC_STATE
                if depth >= 2 && ebml::read_uint(b) != 0 =>
            {
                out.extend(ebml::uint8_element(e.id, map(ebml::read_uint(b))));
            }
            _ => out.extend_from_slice(raw),
        }
    }
    Ok((crc, out))
}

fn remap_cues(body: &[u8], map: &dyn Fn(u64) -> u64) -> Res<Vec<u8>> {
    let (crc, kids) = remap_children(body, 0, map)?;
    Ok(ebml::master_bytes(id::CUES, &kids, crc))
}

/// Maps old Segment-relative positions inside Clusters to their new place.
struct ClusterMap {
    /// `(old_start, old_len, new_start)`, ascending.
    spans: Vec<(u64, u64, u64)>,
}

impl ClusterMap {
    fn map(&self, v: u64) -> u64 {
        let i = self.spans.partition_point(|s| s.0 <= v);
        match i.checked_sub(1).map(|i| self.spans[i]) {
            Some((old, len, new)) if v < old + len => new + (v - old),
            _ => v,
        }
    }
}

fn parse_seek_positions(body: &[u8]) -> Vec<u64> {
    let Ok(kids) = scan_slice(body) else {
        return Vec::new();
    };
    kids.iter()
        .filter(|k| k.id == id::SEEK)
        .filter_map(|k| {
            let sb = body_of(body, k);
            ebml::find_child(sb, id::SEEK_POSITION).map(ebml::read_uint)
        })
        .collect()
}

/// What is left of [`Options::mem_limit`]: every element body read into memory
/// counts against it, so a file cannot add up many elements just under the
/// limit.
struct Budget(u64);

impl Budget {
    fn read<R: Read + Seek>(&mut self, r: &mut R, e: &Elem) -> Res<Vec<u8>> {
        let body = read_body(r, e, self.0)?;
        self.0 -= body.len() as u64;
        Ok(body)
    }
}

/// Plans the edited copy of `src`. See the module documentation.
pub(crate) fn plan<R: Read + Seek>(src: &mut R, edit: &Edit, opts: &Options) -> Res<Plan> {
    if opts.padding < 2 {
        return Err(Error::InvalidEdit(
            "padding must be at least 2 bytes".into(),
        ));
    }
    if opts.padding > crate::MAX_PADDING {
        return Err(Error::InvalidEdit(format!(
            "padding must be at most {} bytes",
            crate::MAX_PADDING
        )));
    }
    let slack = opts.padding;
    let mut budget = Budget(opts.mem_limit);
    let mut rd = BufReader::new(src);
    let file_len = rd.seek(SeekFrom::End(0))?;
    let lay = ebml::scan_file(&mut rd, file_len)?;
    if let Some(why) = &lay.damaged {
        return Err(bad(format!("refusing to rewrite a damaged file ({why})")));
    }
    let first_cluster = lay.children.iter().position(|e| e.id == id::CLUSTER);
    let clear_title = edit.clear_segment_title;

    // ---- 1. classify every Segment child
    let mut items: Vec<Item> = Vec::new();
    let mut old_refs: HashSet<u64> = HashSet::new();
    if !lay.children.iter().any(|e| e.id == id::SEEKHEAD) {
        items.push(Item {
            kind: Kind::SeekHead,
            src: None,
            pieces: Vec::new(),
        });
    }
    let mut have_seekhead = false;
    let mut tags_items: Vec<(usize, Elem, bool)> = Vec::new(); // (item index, element, before first cluster)
    let mut att_item: Option<(usize, Elem)> = None;
    for (n, e) in lay.children.iter().enumerate() {
        let mut item = Item {
            kind: Kind::Other(e.id),
            src: Some(*e),
            pieces: vec![whole(e)],
        };
        match e.id {
            id::SEEKHEAD => {
                old_refs.extend(parse_seek_positions(&budget.read(&mut rd, e)?));
                if have_seekhead {
                    continue;
                }
                have_seekhead = true;
                item = Item {
                    kind: Kind::SeekHead,
                    src: Some(*e),
                    pieces: Vec::new(),
                };
            }
            id::CRC32 if n == 0 => continue, // a whole-Segment CRC cannot survive an edit
            id::INFO => {
                item.kind = Kind::Info;
                if clear_title {
                    let body = budget.read(&mut rd, e)?;
                    let (crc, inner) = ebml::strip_crc(&body);
                    let kids = scan_slice(inner)?;
                    if kids.iter().any(|k| k.id == id::TITLE) {
                        let mut kept = Vec::new();
                        for k in kids.iter().filter(|k| k.id != id::TITLE) {
                            kept.extend_from_slice(&inner[k.start as usize..k.end() as usize]);
                        }
                        item.pieces = vec![Piece::Bytes(ebml::master_bytes(id::INFO, &kept, crc))];
                    }
                }
            }
            id::TRACKS => item.kind = Kind::Tracks,
            id::CHAPTERS => item.kind = Kind::Chapters,
            id::CUES => item.kind = Kind::Cues,
            id::CLUSTER => {
                item.kind = Kind::Cluster;
                if e.unknown_size {
                    let mut head = ebml::id_bytes(id::CLUSTER);
                    ebml::put_size(&mut head, e.size, 8);
                    item.pieces = vec![
                        Piece::Bytes(head),
                        Piece::Src {
                            start: e.body(),
                            len: e.size,
                        },
                    ];
                }
            }
            id::TAGS => {
                item.kind = Kind::Tags;
                tags_items.push((items.len(), *e, first_cluster.is_none_or(|c| n < c)));
            }
            id::ATTACHMENTS => {
                item.kind = Kind::Attachments;
                if att_item.is_none() {
                    att_item = Some((items.len(), *e));
                }
            }
            _ => {}
        }
        items.push(item);
    }

    // ---- 2. Tags
    let mut new_elements: Vec<Item> = Vec::new(); // inserted before the first Cluster
    if !edit.tags.is_empty() {
        let mut bodies = Vec::new();
        for (_, e, _) in &tags_items {
            bodies.push(budget.read(&mut rd, e)?);
        }
        let target = bodies
            .iter()
            .enumerate()
            .find_map(|(i, b)| tags::find_target_tag(b).map(|j| (i, j)));
        let mut append_to: Option<(usize, Vec<u8>)> = None;
        if target.is_none() && edit.tags.needs_target_tag() {
            let new_tag = edit.tags.new_target_tag()?;
            match tags_items.iter().position(|t| t.2) {
                Some(home) => append_to = Some((home, new_tag)),
                None => new_elements.push(Item::bytes(
                    Kind::Tags,
                    ebml::element_bytes(id::TAGS, &new_tag),
                )),
            }
        }
        for (i, body) in bodies.iter().enumerate() {
            let tgt = target.filter(|t| t.0 == i).map(|t| t.1);
            let app = append_to.as_ref().filter(|a| a.0 == i).map(|a| a.1.clone());
            if let Some(new) = tags::edit_tags_body(body, &edit.tags, tgt, app)? {
                fit(&mut items, tags_items[i].0, vec![Piece::Bytes(new)], slack);
            }
        }
    }

    // ---- 3. Attachments
    if edit.touches_attachments() {
        let atts = match att_item {
            Some((_, e)) => Some(attach::read_attachments(&mut rd, e)?),
            None => None,
        };
        let taken: HashSet<u64> = atts
            .iter()
            .flat_map(|a| a.files.iter().flatten())
            .filter_map(|f| f.uid)
            .collect();
        let removed = |f: &attach::AttFile| edit.removes_attachment(f);
        let removes_any = atts
            .iter()
            .flat_map(|a| a.files.iter().flatten())
            .any(removed);
        let mut new_files = Vec::with_capacity(edit.add_attachments.len());
        let mut taken = taken;
        for a in &edit.add_attachments {
            let bytes = encode_attached_file(a, &taken)?;
            // The new UID is the last FileUID in the element; keep it out of
            // later picks so two new attachments never share one.
            if let Some(uid) = new_uid(&bytes) {
                taken.insert(uid);
            }
            new_files.push(bytes);
        }
        if !new_files.is_empty() || removes_any {
            let mut children: Vec<Piece> = new_files.into_iter().map(Piece::Bytes).collect();
            let mut has_crc = false;
            if let Some(a) = &atts {
                has_crc = a.has_crc;
                for (c, f) in a.children.iter().zip(&a.files) {
                    if !f.as_ref().is_some_and(removed) {
                        children.push(whole(c));
                    }
                }
            }
            match att_item {
                Some((idx, e)) if children.is_empty() => {
                    // Nothing left: keep the layout by turning the element into a Void.
                    items[idx].kind = Kind::Other(id::VOID);
                    items[idx].pieces = vec![Piece::Bytes(void_bytes(e.total()))];
                }
                Some((idx, _)) => {
                    let pieces = assemble_master(&mut rd, id::ATTACHMENTS, children, has_crc)?;
                    fit(&mut items, idx, pieces, slack);
                }
                None => {
                    let mut pieces = assemble_master(&mut rd, id::ATTACHMENTS, children, false)?;
                    pieces.push(Piece::Bytes(void_bytes(slack)));
                    new_elements.insert(
                        0,
                        Item {
                            kind: Kind::Attachments,
                            src: None,
                            pieces,
                        },
                    );
                }
            }
        }
    }
    items.retain(|i| !i.pieces.is_empty() || i.kind == Kind::SeekHead);
    for it in &mut new_elements {
        if it.kind == Kind::Tags {
            it.pieces.push(Piece::Bytes(void_bytes(slack)));
        }
    }
    if !new_elements.is_empty() {
        let at = items
            .iter()
            .position(|i| i.kind == Kind::Cluster)
            .unwrap_or(items.len());
        for (k, it) in new_elements.into_iter().enumerate() {
            items.insert(at + k, it);
        }
    }

    // ---- 4. Cues: sizes do not depend on positions, so build once to size the layout
    let mut cue_bodies: Vec<(usize, Vec<u8>)> = Vec::new();
    for (i, it) in items.iter_mut().enumerate() {
        if it.kind != Kind::Cues {
            continue;
        }
        let e = it
            .src
            .ok_or_else(|| bad("internal: Cues without a source"))?;
        let body = budget.read(&mut rd, &e)?;
        it.pieces = vec![Piece::Bytes(remap_cues(&body, &|v| v)?)];
        cue_bodies.push((i, body));
    }

    // ---- 5. SeekHead shape, then positions
    // The size of the SeekHead depends only on how many elements it lists, so fit it
    // (and fold the Voids behind it into its padding) before any position is known.
    let indexed_of = |items: &[Item]| -> Vec<usize> {
        (0..items.len())
            .filter(|&i| {
                let it = &items[i];
                it.kind != Kind::SeekHead
                    && !is_void(it)
                    && (always_indexed(it.kind)
                        || it
                            .old_rel(lay.data_start)
                            .is_some_and(|r| old_refs.contains(&r)))
            })
            .collect()
    };
    let slot = items
        .iter()
        .position(|i| i.kind == Kind::SeekHead)
        .ok_or_else(|| bad("internal: no SeekHead slot"))?;
    let shape: Vec<(u32, u64)> = indexed_of(&items)
        .iter()
        .map(|&i| (seek_id(&items[i]), 0))
        .collect();
    fit(
        &mut items,
        slot,
        vec![Piece::Bytes(seekhead_bytes(&shape))],
        slack,
    );
    items.retain(|i| !i.pieces.is_empty());
    let slot = items
        .iter()
        .position(|i| i.kind == Kind::SeekHead)
        .ok_or_else(|| bad("internal: no SeekHead slot"))?;
    let indexed = indexed_of(&items);
    debug_assert_eq!(indexed.len(), shape.len());

    let starts: Vec<u64> = items
        .iter()
        .scan(0u64, |pos, it| {
            let s = *pos;
            *pos += it.len();
            Some(s)
        })
        .collect();
    let total: u64 = items.iter().map(Item::len).sum();
    if total >= (1u64 << 56) - 1 {
        return Err(bad("Segment too large"));
    }
    let cmap = ClusterMap {
        spans: items
            .iter()
            .zip(&starts)
            .filter(|(it, _)| it.kind == Kind::Cluster)
            .filter_map(|(it, new)| it.src.map(|e| (e.start - lay.data_start, e.total(), *new)))
            .collect(),
    };
    let cue_slots: Vec<usize> = (0..items.len())
        .filter(|&i| items[i].kind == Kind::Cues)
        .collect();
    if cue_slots.len() != cue_bodies.len() {
        return Err(bad("internal: lost a Cues element"));
    }
    for (&i, (_, body)) in cue_slots.iter().zip(&cue_bodies) {
        let bytes = remap_cues(body, &|v| cmap.map(v))?;
        debug_assert_eq!(bytes.len() as u64, items[i].len());
        items[i].pieces = vec![Piece::Bytes(bytes)];
    }
    let entries: Vec<(u32, u64)> = indexed
        .iter()
        .map(|&i| (seek_id(&items[i]), starts[i]))
        .collect();
    let sk = seekhead_bytes(&entries);
    debug_assert_eq!(sk.len() as u64, shape_len(&shape));
    items[slot].pieces[0] = Piece::Bytes(sk);
    debug_assert_eq!(items.iter().map(Item::len).sum::<u64>(), total);

    // ---- 6. the output as one run of pieces; does every unchanged piece stay where it was?
    let mut seg_head = ebml::id_bytes(id::SEGMENT);
    ebml::put_size(&mut seg_head, total, 8);
    let mut flat: Vec<Piece> = vec![
        Piece::Src {
            start: 0,
            len: lay.seg_start,
        },
        Piece::Bytes(seg_head),
    ];
    for it in items {
        flat.extend(it.pieces);
    }
    if lay.data_end < lay.file_len {
        flat.push(Piece::Src {
            start: lay.data_end,
            len: lay.file_len - lay.data_end,
        });
    }
    Plan::new(flat, lay.file_len)
}

/// The `FileUID` of an encoded `AttachedFile` element.
fn new_uid(element: &[u8]) -> Option<u64> {
    let e = scan_slice(element).ok()?.into_iter().next()?;
    ebml::find_child(body_of(element, &e), id::FILE_UID).map(ebml::read_uint)
}

fn shape_len(shape: &[(u32, u64)]) -> u64 {
    seekhead_bytes(shape).len() as u64
}
