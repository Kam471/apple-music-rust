-- The plays of one song, and the history grouped by song, without reading it
-- all. The id comes first: an index that starts with the kind is preferred to
-- `idx_plays_at` for one month of history, and reads every play to find it.
CREATE INDEX IF NOT EXISTS idx_plays_entity ON plays(entity_id, entity_kind);
