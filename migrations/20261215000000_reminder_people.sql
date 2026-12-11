-- Who a daily reminder @-mentions (decision 2026-12-11). person_ids lists
-- persons (no FK on array elements; persons come from the seed and are never
-- deleted). Empty = mention no one.
--
-- rota_start_date set = rotate: person_ids[1] is on duty on that local date,
-- then the next person each calendar day, wrapping (same math as the brush
-- rota, chores::rota_assignee). NULL = mention everyone listed.
-- One-off reminders keep their persons in scheduled_pushes.payload.
ALTER TABLE daily_reminders
    ADD COLUMN person_ids      BIGINT[] NOT NULL DEFAULT '{}',
    ADD COLUMN rota_start_date DATE,
    ADD CONSTRAINT daily_reminders_rota CHECK (
        rota_start_date IS NULL OR cardinality(person_ids) >= 2
    );
