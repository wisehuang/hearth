-- A pushed reminder's 完成 button: who tapped it first, and when.
-- One row per occurrence, so each day of a recurring reminder is done
-- on its own.
ALTER TABLE scheduled_pushes
    ADD COLUMN done_at TIMESTAMPTZ,
    ADD COLUMN done_by BIGINT REFERENCES persons (id);
