-- Performance indexes matching sqlite/0016_perf_indexes.sql.
-- Descending NULLS LAST matches the default library and review sort orders on
-- PostgreSQL without altering index names, column lists, or partiality.

CREATE INDEX works_active_created ON works (created_at DESC, id DESC)
  WHERE missing_at IS NULL;
CREATE INDEX works_active_release ON works (release_date DESC NULLS LAST, id DESC)
  WHERE missing_at IS NULL;
CREATE INDEX works_active_rating ON works (rate_average DESC NULLS LAST, id DESC)
  WHERE missing_at IS NULL;
CREATE INDEX works_active_circle ON works (circle_id, created_at DESC, id DESC)
  WHERE missing_at IS NULL;
CREATE INDEX works_missing_id ON works (id)
  WHERE missing_at IS NOT NULL;
CREATE INDEX works_needs_metadata ON works (id)
  WHERE metadata_src = 'none' AND missing_at IS NULL;
CREATE INDEX works_needs_cover ON works (id)
  WHERE cover_src = 'none' AND missing_at IS NULL;

CREATE INDEX work_locations_root_missing ON work_locations (root_id, missing_at, work_id);
CREATE INDEX work_tags_tag ON work_tags (tag_id, work_id);
CREATE INDEX work_vas_va ON work_vas (va_id, work_id);
CREATE INDEX tag_aliases_tag ON tag_aliases (tag_id);

CREATE INDEX tracks_work_sort ON tracks (work_id, sort_key, id)
  WHERE duplicate_of IS NULL;
CREATE INDEX tracks_duplicate_of ON tracks (duplicate_of)
  WHERE duplicate_of IS NOT NULL;

CREATE INDEX favorites_user_created ON favorites (user_id, created_at DESC, work_id DESC);
CREATE INDEX play_progress_user_updated ON play_progress (user_id, updated_at DESC, work_id DESC);
CREATE INDEX play_progress_track ON play_progress (track_id)
  WHERE track_id IS NOT NULL;
CREATE INDEX reviews_user_updated ON reviews (user_id, updated_at DESC NULLS LAST, work_id DESC);

CREATE INDEX import_pending_work_pending ON import_pending (work_id)
  WHERE state = 'pending';

CREATE INDEX tasks_state_kind ON tasks (state, kind);
CREATE INDEX tasks_created ON tasks (created_at DESC, id DESC);
CREATE INDEX tasks_state_created ON tasks (state, created_at DESC, id DESC);
CREATE INDEX tasks_state_updated ON tasks (state, updated_at, id);
