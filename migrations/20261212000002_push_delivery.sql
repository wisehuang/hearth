-- Delivery state for scheduled_pushes, the single outbound queue (one-off
-- reminders and overdue-chore reminders both go through it).
--
-- A row is claimed with a short lease before calling LINE. The retry_key is
-- generated once and reused on every attempt, so LINE executes the push at
-- most once even if we crash after sending or two deploys overlap.
ALTER TABLE scheduled_pushes
    ADD COLUMN claimed_at  TIMESTAMPTZ,
    ADD COLUMN retry_key   UUID,
    -- Held back by the quota guard; to be folded into the next daily summary.
    ADD COLUMN deferred_at TIMESTAMPTZ,
    -- Permanently not sent (non-retryable error or too old to send).
    ADD COLUMN failed_at   TIMESTAMPTZ,
    ADD COLUMN last_error  TEXT;

DROP INDEX scheduled_pushes_due;
CREATE INDEX scheduled_pushes_pending ON scheduled_pushes (fire_at)
    WHERE sent_at IS NULL AND deferred_at IS NULL AND failed_at IS NULL;
