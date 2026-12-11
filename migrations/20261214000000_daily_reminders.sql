-- Daily reminders: a rule per reminder, turned into one ordinary 'reminder'
-- row in scheduled_pushes each day at next_fire_at (see scheduler).
--
-- Ids come from scheduled_pushes' sequence so a reminder number (#id) is
-- unique across one-off and daily reminders: 「取消提醒 #id」 takes one id.
CREATE TABLE daily_reminders (
    id           BIGINT PRIMARY KEY DEFAULT nextval('scheduled_pushes_id_seq'),
    local_time   TIME NOT NULL,
    text         TEXT NOT NULL,
    -- The next occurrence not yet queued.
    next_fire_at TIMESTAMPTZ NOT NULL
);
