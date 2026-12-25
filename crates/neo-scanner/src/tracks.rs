//! Stage 2: sync one location's file tree into `tracks`, then decide which
//! copy of a file present in several locations is shown.

use std::collections::{HashMap, HashSet};

use neo_db::{
    Db, Tx,
    scan::{self, CopyRow, ListedFile, NewTrack},
};
use neo_storage::{Entry, EntryKind, PartialWalk, StorageError};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    Observer, Root, Summary,
    names::{self, Kind},
    works::Present,
};

struct Existing {
    id: i64,
    size: Option<i64>,
    mtime: Option<i64>,
    missing: bool,
    probed: bool,
}

/// What listing a location found, before anything is written.
pub enum Listing {
    /// The top level matches the digest of the last full walk.
    Unchanged,
    Tree {
        walk: PartialWalk,
        reprobe: bool,
    },
    Failed(StorageError),
}

/// Each location's last full digest or partial-walk marker. Read once
/// before listing starts, so listings never hold a database connection.
pub async fn stored_digests(db: &Db, root: &Root<'_>) -> Result<HashMap<i64, String>, sqlx::Error> {
    Ok(scan::stored_digests(db, root.id)
        .await?
        .into_iter()
        .collect())
}

/// Lists a location's whole tree, or only its top level when that matches
/// `stored`. It touches neither the database nor anything shared, so a
/// scan can list several locations at once and still write them one by
/// one in a fixed order.
pub async fn list_location(root: &Root<'_>, location: &Present, stored: Option<&str>) -> Listing {
    if root.skip_unchanged
        && let Some(stored) = stored
    {
        match root.storage.list(&location.rel_path).await {
            Ok(entries) if listing_digest(&entries) == stored => return Listing::Unchanged,
            Ok(_) => {}
            Err(e) => return Listing::Failed(e),
        }
    }
    match root.storage.walk_partial(&location.rel_path).await {
        Ok(walk) => Listing::Tree {
            walk,
            reprobe: stored.is_none(),
        },
        Err(e) => Listing::Failed(e),
    }
}

struct ChangedEntry {
    id: i64,
    display: String,
    sort_key: String,
    kind: &'static str,
    size: Option<i64>,
    mtime: Option<i64>,
}

struct NewEntry<'a> {
    rel: &'a [u8],
    display: String,
    sort_key: String,
    kind: &'static str,
    size: Option<i64>,
    mtime: Option<i64>,
}

enum ProbeSlot {
    Existing(i64),
    New(usize),
}

/// Writes readable subtrees in one transaction, leaving failed paths and
/// their descendants untouched. Completely unchanged complete locations
/// defer their `listed_at` refresh into `pending_touches` so rescans avoid
/// opening one write transaction per unchanged work.
#[allow(clippy::too_many_arguments)]
pub async fn apply_listing(
    db: &Db,
    root: &Root<'_>,
    location: &Present,
    listing: Listing,
    prefetched_tracks: Option<Vec<scan::TrackRow>>,
    stored_digest: Option<&str>,
    was_listed: bool,
    pending_touches: &mut Vec<i64>,
    now: i64,
    observer: &dyn Observer,
    summary: &mut Summary,
) -> Result<bool, sqlx::Error> {
    let (walk, reprobe) = match listing {
        Listing::Unchanged => {
            summary.works_unchanged += 1;
            return Ok(true);
        }
        Listing::Tree { walk, reprobe } => (walk, reprobe),
        Listing::Failed(e) => return not_listed(location, &e, summary),
    };
    let complete = walk.failed.is_empty();
    if !complete {
        summary.works_failed += 1;
        for (path, error) in &walk.failed {
            summary.log(format!(
                "{}/{}: not listed, subtree tracks unchanged: {error}",
                location.display,
                names::display_text(path.as_bytes())
            ));
        }
    }
    let protected = |path: &[u8]| {
        !walk.failed.is_empty()
            && walk.failed.iter().any(|(failed, _)| {
                path.strip_prefix(failed.as_bytes())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
            })
    };
    let top: Vec<&Entry> = walk
        .entries
        .iter()
        .filter(|item| !item.path.as_bytes().contains(&b'/'))
        .map(|item| &item.entry)
        .collect();
    let digest = listing_digest_refs(&top);
    let existing_rows = match prefetched_tracks {
        Some(rows) => rows,
        None if location.is_new_location => Vec::new(),
        None => scan::location_tracks(db, location.location_id).await?,
    };
    let existing: HashMap<Vec<u8>, Existing> = existing_rows
        .into_iter()
        .map(|r| {
            (
                r.rel_path,
                Existing {
                    id: r.id,
                    size: r.size,
                    mtime: r.mtime,
                    missing: r.missing,
                    probed: r.probed,
                },
            )
        })
        .collect();

    let mut seen: HashSet<&[u8]> = HashSet::with_capacity(walk.entries.len());
    let mut probe_slots: Vec<ProbeSlot> = Vec::new();
    let mut changed: Vec<ChangedEntry> = Vec::new();
    let mut restored: Vec<i64> = Vec::new();
    let mut new_entries: Vec<NewEntry<'_>> = Vec::new();
    for item in &walk.entries {
        let rel = item.path.as_bytes();
        if protected(rel) {
            continue;
        }
        match item.entry.kind {
            EntryKind::File => {}
            EntryKind::Dir => continue,
            EntryKind::Symlink | EntryKind::Other => {
                summary.log(format!(
                    "skipped {}: {}/{}",
                    if item.entry.kind == EntryKind::Symlink {
                        "symlink"
                    } else {
                        "special file"
                    },
                    location.display,
                    names::display_text(rel)
                ));
                continue;
            }
        }
        // OpenList can list one name twice. The first entry wins; a second
        // insert would break the location's unique path and fail the scan.
        if !seen.insert(rel) {
            summary.log(format!(
                "listed twice, kept the first: {}/{}",
                location.display,
                names::display_text(rel)
            ));
            continue;
        }
        let size = item.entry.size.and_then(|s| i64::try_from(s).ok());
        let mtime = item.entry.mtime_ms;
        match existing.get(rel) {
            Some(old) if old.size == size && old.mtime == mtime => {
                if old.missing {
                    restored.push(old.id);
                    summary.tracks_restored += 1;
                }
                // Relocation clears the listing digest. A NULL probe alone
                // can also mean ffprobe failed on an unchanged file.
                if root.probe_after_scan
                    && reprobe
                    && !old.probed
                    && matches!(Kind::of_bytes(rel), Kind::Audio | Kind::Video)
                {
                    probe_slots.push(ProbeSlot::Existing(old.id));
                }
            }
            Some(old) => {
                let display = names::display_text(rel);
                let sort_key = names::sort_key(&display);
                let kind = Kind::of(&display);
                let probe = root.probe_after_scan && matches!(kind, Kind::Audio | Kind::Video);
                changed.push(ChangedEntry {
                    id: old.id,
                    display,
                    sort_key,
                    kind: kind.as_str(),
                    size,
                    mtime,
                });
                summary.tracks_changed += 1;
                if probe {
                    probe_slots.push(ProbeSlot::Existing(old.id));
                }
            }
            None => {
                let display = names::display_text(rel);
                let sort_key = names::sort_key(&display);
                let kind = Kind::of(&display);
                let probe = root.probe_after_scan && matches!(kind, Kind::Audio | Kind::Video);
                let idx = new_entries.len();
                new_entries.push(NewEntry {
                    rel,
                    display,
                    sort_key,
                    kind: kind.as_str(),
                    size,
                    mtime,
                });
                summary.tracks_new += 1;
                if probe {
                    probe_slots.push(ProbeSlot::New(idx));
                }
            }
        }
    }
    let mut missing_ids: Vec<i64> = Vec::new();
    for (rel, old) in &existing {
        if !old.missing && !seen.contains(rel.as_slice()) && !protected(rel) {
            missing_ids.push(old.id);
            summary.tracks_missing += 1;
        }
    }

    let no_track_changes = changed.is_empty()
        && restored.is_empty()
        && new_entries.is_empty()
        && missing_ids.is_empty();
    if no_track_changes
        && probe_slots.is_empty()
        && complete
        && was_listed
        && stored_digest == Some(digest.as_str())
    {
        pending_touches.push(location.location_id);
        return Ok(true);
    }

    let durations = if !new_entries.is_empty() && !location.is_new_work {
        legacy_durations(db, location.work_id).await?
    } else {
        HashMap::new()
    };

    let mut tx = db.begin().await?;
    for c in &changed {
        let file = ListedFile {
            display: &c.display,
            sort_key: &c.sort_key,
            kind: c.kind,
            size: c.size,
            mtime: c.mtime,
        };
        scan::update_changed_track(&mut tx, c.id, file).await?;
    }
    for &id in &restored {
        scan::restore_track(&mut tx, id).await?;
    }
    let new_ids = if new_entries.is_empty() {
        Vec::new()
    } else {
        let batch: Vec<NewTrack<'_>> = new_entries
            .iter()
            .map(|e| NewTrack {
                rel_path: e.rel,
                file: ListedFile {
                    display: &e.display,
                    sort_key: &e.sort_key,
                    kind: e.kind,
                    size: e.size,
                    mtime: e.mtime,
                },
                imported_duration_ms: durations.get(&e.display).copied(),
            })
            .collect();
        scan::insert_tracks_batch(&mut tx, location.work_id, location.location_id, &batch).await?
    };
    for &id in &missing_ids {
        scan::mark_track_missing(&mut tx, id, now).await?;
    }
    // Keep pending re-probes until a complete walk, even if readable siblings
    // with failed probes are requeued meanwhile. An empty marker only forces
    // another walk when no re-probe is pending.
    let listing_hash = if complete {
        Some(digest.as_str())
    } else if reprobe {
        None
    } else {
        Some("")
    };
    scan::set_listed(
        &mut tx,
        location.location_id,
        complete.then_some(now),
        listing_hash,
    )
    .await?;
    tx.commit().await?;
    if !probe_slots.is_empty() {
        let probe_ids: Vec<i64> = probe_slots
            .into_iter()
            .map(|slot| match slot {
                ProbeSlot::Existing(id) => id,
                ProbeSlot::New(idx) => new_ids[idx],
            })
            .collect();
        observer.probe(&probe_ids);
        summary.probe.extend(probe_ids);
    }
    Ok(complete)
}

fn not_listed(
    location: &Present,
    error: &StorageError,
    summary: &mut Summary,
) -> Result<bool, sqlx::Error> {
    summary.works_failed += 1;
    summary.log(format!(
        "{}: not listed, tracks unchanged: {error}",
        location.display
    ));
    Ok(false)
}

/// A digest of one directory level: every entry's name, type, size,
/// modification time and ETag when there is one, independent of listing
/// order. A subdirectory's time
/// stands in for its contents, so a change deep inside a work is seen only
/// when the backend updates the times of the directories above it.
pub(crate) fn listing_digest(entries: &[Entry]) -> String {
    let refs: Vec<&Entry> = entries.iter().collect();
    listing_digest_refs(&refs)
}

fn listing_digest_refs(entries: &[&Entry]) -> String {
    let mut sorted: Vec<&Entry> = entries.to_vec();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    let mut hasher = Sha256::new();
    for entry in sorted {
        hasher.update((entry.name.len() as u64).to_le_bytes());
        hasher.update(&entry.name);
        hasher.update([entry.kind as u8]);
        // A leading flag keeps "unknown" apart from every real value.
        match entry.size {
            Some(size) => {
                hasher.update([1u8]);
                hasher.update(size.to_le_bytes());
            }
            None => hasher.update([0u8]),
        }
        match entry.mtime_ms {
            Some(mtime) => {
                hasher.update([1u8]);
                hasher.update(mtime.to_le_bytes());
            }
            None => hasher.update([0u8]),
        }
        // Only WebDAV entries carry an ETag. Without one nothing is added,
        // so local and OpenList digests stay the same as before.
        if let Some(etag) = &entry.etag {
            hasher.update((etag.len() as u64).to_le_bytes());
            hasher.update(etag.as_bytes());
        }
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = hasher.finalize();
    let mut out = [0u8; 64];
    for (i, &b) in digest.iter().enumerate() {
        out[i * 2] = HEX[(b >> 4) as usize];
        out[i * 2 + 1] = HEX[(b & 0x0f) as usize];
    }
    std::str::from_utf8(&out).expect("hex is ASCII").to_owned()
}

/// The import keeps the old server's durations in `extra.legacy_durations`,
/// keyed by the path relative to the work directory, in seconds.
async fn legacy_durations(db: &Db, work_id: i64) -> Result<HashMap<String, i64>, sqlx::Error> {
    let extra = scan::work_extra(db, work_id).await?;
    let Ok(Value::Object(mut extra)) = serde_json::from_str::<Value>(&extra) else {
        return Ok(HashMap::new());
    };
    let Some(Value::Object(map)) = extra.remove("legacy_durations") else {
        return Ok(HashMap::new());
    };
    Ok(map
        .into_iter()
        .filter_map(|(path, secs)| {
            let secs = secs.as_f64().filter(|s| s.is_finite() && *s >= 0.0)?;
            let ms = (secs * 1000.0).round();
            if !ms.is_finite() || ms > neo_core::dto::MAX_SAFE_INTEGER as f64 {
                return None;
            }
            Some((names::display_text(path.as_bytes()), ms as i64))
        })
        .collect())
}

/// Files with the same relative path and size in several locations of one
/// work are one file. The copy in the most preferred root is kept, and the
/// others point at it with `duplicate_of`. When the kept copy goes missing,
/// another copy takes over and play progress follows it.
pub async fn dedupe_work(
    tx: &mut Tx<'_>,
    work_id: i64,
    root_order: &[String],
) -> Result<(), sqlx::Error> {
    let copies = scan::work_copies(tx, work_id).await?;
    let rank = |c: &CopyRow| {
        let root = root_order
            .iter()
            .position(|r| *r == c.root_id)
            .unwrap_or(usize::MAX);
        (c.missing, root, c.location_id, c.id)
    };
    // Present copies always beat missing ones. When every copy is missing, the
    // preferred root still wins deterministically so identical files never show
    // up duplicated in work detail.
    let mut keep: HashMap<(&[u8], i64), &CopyRow> = HashMap::new();
    for c in &copies {
        let Some(size) = c.size else { continue };
        let slot = keep.entry((c.rel_path.as_slice(), size)).or_insert(c);
        if rank(c) < rank(slot) {
            *slot = c;
        }
    }
    for c in &copies {
        let kept = c
            .size
            .and_then(|size| keep.get(&(c.rel_path.as_slice(), size)))
            .map(|k| k.id)
            .filter(|&k| k != c.id);
        if kept != c.duplicate_of {
            scan::set_duplicate_of(tx, c.id, kept).await?;
        }
        // Even when the link did not change: a player may have reported
        // the hidden copy's ID since the last scan.
        if let Some(kept) = kept {
            scan::move_progress(tx, c.id, kept).await?;
        }
    }
    Ok(())
}
