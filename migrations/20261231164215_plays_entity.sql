-- Song details look up an ID across kinds. History and Most Played group
-- by ID within a kind. Keep the separate date index for bounded periods.
CREATE INDEX IF NOT EXISTS idx_plays_entity ON plays(entity_id, entity_kind, played_at DESC);
