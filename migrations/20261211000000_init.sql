-- Identity (PLAN §8): 4 LINE accounts map to 2 persons. Everything that
-- belongs to "someone" (assignee, done_by, created_by) references persons,
-- never a LINE userId, or the rota would have 4 slots.
CREATE TABLE persons (
    id                   BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    slug                 TEXT NOT NULL UNIQUE,   -- also the Mem0 user_id (Phase 2)
    display_name         TEXT NOT NULL,
    rota_order           INT  NOT NULL UNIQUE,
    -- Account to mention in pushes. Set to the first account bound; kept in
    -- sync by identity::apply_overrides when an override moves it away.
    primary_line_user_id TEXT
);

-- Every account we have seen in the group. person_id NULL = not yet bound.
CREATE TABLE line_accounts (
    line_user_id     TEXT PRIMARY KEY,
    person_id        BIGINT REFERENCES persons(id),
    bound_at         TIMESTAMPTZ,
    -- When we told this unbound account how to bind (at most once).
    bind_prompted_at TIMESTAMPTZ,
    CHECK ((person_id IS NULL) = (bound_at IS NULL))
);

CREATE TABLE chores (
    id               BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    key              TEXT NOT NULL UNIQUE,
    name             TEXT NOT NULL,
    due_local_time   TIME NOT NULL,          -- in TZ_NAME
    remind_if_undone BOOLEAN NOT NULL,
    rotation         TEXT NOT NULL CHECK (rotation IN ('alternate_daily', 'none'))
);

CREATE TABLE chore_instances (
    id                 BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    chore_id           BIGINT NOT NULL REFERENCES chores(id),
    date               DATE NOT NULL,        -- local date in TZ_NAME
    assignee_person_id BIGINT REFERENCES persons(id),
    done_by_person_id  BIGINT REFERENCES persons(id),
    done_at            TIMESTAMPTZ,
    reminded_at        TIMESTAMPTZ,
    UNIQUE (chore_id, date),
    CHECK ((done_by_person_id IS NULL) = (done_at IS NULL))
);

CREATE TABLE memos (
    id                BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    text              TEXT NOT NULL,
    created_by_person_id BIGINT NOT NULL REFERENCES persons(id),
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    done_at           TIMESTAMPTZ
);
CREATE INDEX memos_open ON memos (created_at) WHERE done_at IS NULL;

-- One-off reminders ("明天 8 點提醒疫苗").
CREATE TABLE scheduled_pushes (
    id      BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    kind    TEXT NOT NULL,
    fire_at TIMESTAMPTZ NOT NULL,
    payload JSONB NOT NULL,
    sent_at TIMESTAMPTZ
);
CREATE INDEX scheduled_pushes_due ON scheduled_pushes (fire_at) WHERE sent_at IS NULL;

-- Daily summary lock: the row for a date is claimed before pushing, so a
-- restart or a duplicate tick cannot send the summary twice.
CREATE TABLE daily_digests (
    date    DATE PRIMARY KEY,
    sent_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Our own count of messages consumed this month (free plan: 200).
CREATE TABLE push_log (
    id         BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    sent_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    kind       TEXT NOT NULL,
    recipients INT NOT NULL
);

-- Webhook dedupe: LINE may deliver the same event more than once; the
-- webhookEventId is stable across redeliveries.
CREATE TABLE processed_events (
    webhook_event_id TEXT PRIMARY KEY,
    received_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

INSERT INTO persons (slug, display_name, rota_order) VALUES
    ('jonathan', 'Jonathan', 0),
    ('vicky',    'Vicky',    1);

INSERT INTO chores (key, name, due_local_time, remind_if_undone, rotation) VALUES
    ('walk_am', '早上遛狗', '08:00', TRUE, 'none'),
    ('walk_pm', '晚上遛狗', '20:00', TRUE, 'none'),
    ('brush',   '維妮刷牙', '21:30', TRUE, 'alternate_daily');
