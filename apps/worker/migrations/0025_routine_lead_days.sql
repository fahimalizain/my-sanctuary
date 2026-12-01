-- Per-routine materialization cap: an occurrence on rule date D is created
-- only for today <= D <= today + lead_days (creation rule — existing rows
-- outside the window are not deleted by the fill). No occurrence or agenda row
-- is touched here.
ALTER TABLE routines ADD COLUMN lead_days INTEGER NOT NULL DEFAULT 0;
