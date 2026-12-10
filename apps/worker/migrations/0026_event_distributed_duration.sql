-- App-owned, digest-derived event duration after fair overlap sharing.
--
-- Apply this migration BEFORE deploying the worker code that reads the new
-- column / table: the digest's `users_with_work` query and both dirty queues
-- read `dirty_days` on every tick.
--
-- `NULL` means "not computed yet": the cache upsert never writes this column,
-- so an INSERT leaves it NULL and ON CONFLICT preserves whatever the digest
-- stored (the column is deliberately absent from the upsert's SET list). The
-- digest owns every non-NULL value and re-derives it after a sync; readers
-- must fall back to the raw span while it is still NULL. The column matches
-- `CalendarEvent::distributed_duration_seconds` and is exposed on the HTTP
-- envelope as a nullable integer.
ALTER TABLE calendar_events ADD COLUMN distributed_duration_seconds INTEGER;

-- One dirty queue for both consumers. `consumer` is 'digest' (the `daily_*`
-- day rollups) or 'distribution' (per-event `distributed_duration_seconds`);
-- a row is stamped when an event span changes so that consumer can rebuild the
-- day. Never written by the cache upsert.
CREATE TABLE dirty_days (
  user_id TEXT NOT NULL,
  consumer TEXT NOT NULL, -- 'digest' | 'distribution'
  local_date TEXT NOT NULL,
  enqueued_at TEXT NOT NULL,
  PRIMARY KEY (user_id, consumer, local_date)
);

-- Carry the existing digest backlog over, then drop the legacy table: after
-- this migration `dirty_days` is the only dirty queue.
--
-- Deploy order: CI applies migrations before deploying the worker. During the
-- brief gap the old worker's dirty-mark writes target the table this migration
-- drops; those marks are best-effort (the event write itself succeeds) and the
-- next event edit or `mark_today_dirty` re-marks the day. A rollback would need
-- to recreate `dirty_local_days` and copy the `'digest'` rows back.
INSERT OR IGNORE INTO dirty_days (user_id, consumer, local_date, enqueued_at)
SELECT user_id, 'digest', local_date, enqueued_at FROM dirty_local_days;
DROP TABLE dirty_local_days;

-- Seed distribution work for existing users with living events so the one-time
-- `distribute` job starts on the next tick after deploy. The job itself walks
-- the user's full history (it goes back to the earliest event and forward to
-- the latest end date), so the date chosen here only has to put the user in the
-- work queue — it is not a restriction on the walk. New and changed events are
-- kept fresh afterwards by the event-write dirty marks writing this table;
-- this is a one-off backfill trigger, not a recurring recompute.
INSERT OR IGNORE INTO dirty_days (user_id, consumer, local_date, enqueued_at)
SELECT c.user_id, 'distribution', MIN(substr(e.start_time, 1, 10)),
       strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
FROM calendar_events e
JOIN google_calendars c ON c.id = e.calendar_id
WHERE e.deleted_at IS NULL AND c.deleted_at IS NULL
GROUP BY c.user_id;
