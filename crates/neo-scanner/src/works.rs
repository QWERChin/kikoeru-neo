//! Turns the discovered directories into works and locations, and marks
//! the locations of this root that were not found as missing.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use neo_db::{
    Db, Tx,
    legacy_state::{self, Claimed},
    scan,
};
use neo_storage::RawPath;

use crate::{Summary, discover::Found};

/// Short write transactions, per book/src/scanning.md.
const BATCH: usize = 200;

/// A location of this root that exists on disk after the scan.
pub struct Present {
    pub work_id: i64,
    pub location_id: i64,
    pub rel_path: RawPath,
    pub display: String,
    /// True when this scan just created the work row, so `works.extra` is
    /// empty and needs no read during track sync.
    pub is_new_work: bool,
    /// True when this scan just created the location row, so it has no
    /// existing tracks yet.
    pub is_new_location: bool,
}

struct Existing {
    id: i64,
    work_id: i64,
    missing: bool,
}

pub async fn sync(
    db: &Db,
    root_id: &str,
    found: &[Found],
    now: i64,
    summary: &mut Summary,
) -> Result<(Vec<Present>, BTreeSet<i64>), sqlx::Error> {
    let rows = scan::root_locations(db, root_id).await?;
    let existing: HashMap<Vec<u8>, Existing> = rows
        .into_iter()
        .map(|r| {
            (
                r.rel_path,
                Existing {
                    id: r.id,
                    work_id: r.work_id,
                    missing: r.missing,
                },
            )
        })
        .collect();
    let has_legacy = legacy_state::has_any(db).await?;

    let mut present = Vec::with_capacity(found.len());
    for batch in found.chunks(BATCH) {
        let needs_write = batch.iter().any(|f| {
            existing
                .get(f.rel_path.as_bytes())
                .is_none_or(|e| e.missing)
        });
        if !needs_write {
            for f in batch {
                let e = &existing[f.rel_path.as_bytes()];
                present.push(Present {
                    work_id: e.work_id,
                    location_id: e.id,
                    rel_path: f.rel_path.clone(),
                    display: f.display.clone(),
                    is_new_work: false,
                    is_new_location: false,
                });
            }
            continue;
        }
        let mut tx = db.begin().await?;
        // Resolve all unseen work codes in this batch in one query, then
        // batch-insert genuinely new works and new locations.
        let mut unseen_codes: Vec<&str> = Vec::new();
        for f in batch {
            if !existing.contains_key(f.rel_path.as_bytes()) {
                unseen_codes.push(f.code.as_str());
            }
        }
        let mut code_to_id: HashMap<String, i64> = if unseen_codes.is_empty() {
            HashMap::new()
        } else {
            unseen_codes.sort_unstable();
            unseen_codes.dedup();
            scan::works_by_codes(&mut tx, &unseen_codes)
                .await?
                .into_iter()
                .collect()
        };

        // Plan new works (deduplicating repeated codes within the same batch).
        let mut new_work_specs: Vec<(&str, &str)> = Vec::new();
        let mut planned_new_codes: HashSet<&str> = HashSet::new();
        for f in batch {
            if existing.contains_key(f.rel_path.as_bytes()) {
                continue;
            }
            if !code_to_id.contains_key(&f.code) && planned_new_codes.insert(f.code.as_str()) {
                // Without metadata the title is the directory name until a
                // metadata fetch replaces it.
                let title = f.display.rsplit('/').next().unwrap_or(&f.display);
                new_work_specs.push((f.code.as_str(), title));
            }
        }
        let mut newly_created_codes: HashSet<String> = HashSet::new();
        if !new_work_specs.is_empty() {
            let new_ids = scan::insert_works_batch(&mut tx, &new_work_specs, now).await?;
            for ((code, _), id) in new_work_specs.iter().zip(new_ids) {
                summary.works_new += 1;
                if has_legacy {
                    let c = legacy_state::claim(&mut tx, id, code).await?;
                    if c != Claimed::default() {
                        summary.log(format!(
                            "{}: merged old data: {} favorites, {} reviews, {} positions",
                            code, c.favorites, c.reviews, c.progress
                        ));
                    }
                }
                code_to_id.insert((*code).to_owned(), id);
                newly_created_codes.insert((*code).to_owned());
            }
        }

        // Restore missing existing locations and prepare batch of new locations.
        let mut new_locs: Vec<scan::NewLocation<'_>> = Vec::new();
        let mut batch_slots: Vec<(usize, bool, i64, Option<i64>, bool)> =
            Vec::with_capacity(batch.len());
        let mut claimed_new_work: HashSet<i64> = HashSet::new();
        for (i, f) in batch.iter().enumerate() {
            let rel = f.rel_path.as_bytes();
            match existing.get(rel) {
                Some(e) => {
                    if e.missing {
                        scan::restore_location(&mut tx, e.id).await?;
                        summary.locations_restored += 1;
                    }
                    batch_slots.push((i, false, e.work_id, Some(e.id), false));
                }
                None => {
                    let work_id = code_to_id[&f.code];
                    // First location of a work just inserted in this batch
                    // owns `is_new_work`; any further location for the same
                    // code logs as another location of that work.
                    let is_first_of_new =
                        newly_created_codes.contains(&f.code) && claimed_new_work.insert(work_id);
                    if !is_first_of_new {
                        summary.locations_new += 1;
                        summary.log(format!("{} is another location of {}", f.display, f.code));
                    }
                    new_locs.push(scan::NewLocation {
                        work_id,
                        root_id,
                        rel_path: rel,
                        display: &f.display,
                    });
                    batch_slots.push((i, is_first_of_new, work_id, None, true));
                }
            }
        }
        let mut new_loc_ids = if new_locs.is_empty() {
            Vec::new()
        } else {
            scan::insert_locations_batch(&mut tx, &new_locs).await?
        }
        .into_iter();
        for (i, is_new_work, work_id, existing_loc_id, is_new_location) in batch_slots {
            let location_id = match existing_loc_id {
                Some(id) => id,
                None => new_loc_ids.next().expect("one id per inserted location"),
            };
            let f = &batch[i];
            present.push(Present {
                work_id,
                location_id,
                rel_path: f.rel_path.clone(),
                display: f.display.clone(),
                is_new_work,
                is_new_location,
            });
        }
        tx.commit().await?;
    }

    let seen: HashSet<i64> = present.iter().map(|p| p.location_id).collect();
    let mut affected: BTreeSet<i64> = present.iter().map(|p| p.work_id).collect();
    // Locations of this root that were not found, grouped by work so each
    // batch updates a work's locations and its own missing state together.
    let mut lost: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    let mut unseen_missing: HashSet<i64> = HashSet::new();
    for e in existing.values() {
        if seen.contains(&e.id) {
            continue;
        }
        affected.insert(e.work_id);
        if !e.missing {
            lost.entry(e.work_id).or_default().push(e.id);
        } else {
            unseen_missing.insert(e.work_id);
        }
    }
    // Only works that are currently missing, lost a location, or still have
    // an unseen missing location can change their missing state.
    let missing_works: HashSet<i64> = scan::missing_work_ids(db).await?.into_iter().collect();
    let works_to_update: Vec<i64> = affected
        .iter()
        .copied()
        .filter(|id| {
            lost.contains_key(id) || missing_works.contains(id) || unseen_missing.contains(id)
        })
        .collect();
    for batch in works_to_update.chunks(BATCH) {
        let mut tx = db.begin().await?;
        for &work_id in batch {
            for &location_id in lost.get(&work_id).map(Vec::as_slice).unwrap_or_default() {
                scan::mark_location_missing(&mut tx, location_id, now).await?;
                summary.locations_missing += 1;
            }
            update_work_state(&mut tx, work_id, now, summary).await?;
        }
        tx.commit().await?;
    }
    Ok((present, affected))
}

/// A work is missing only when every location, in any root, is.
async fn update_work_state(
    tx: &mut Tx<'_>,
    work_id: i64,
    now: i64,
    summary: &mut Summary,
) -> Result<(), sqlx::Error> {
    let state = scan::work_state(tx, work_id).await?;
    if state.missing && state.present {
        scan::set_work_missing(tx, work_id, None).await?;
        summary.works_restored += 1;
    } else if !state.missing && !state.present {
        scan::set_work_missing(tx, work_id, Some(now)).await?;
        summary.works_missing += 1;
    }
    Ok(())
}
