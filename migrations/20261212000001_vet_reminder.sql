-- One-off reminder requested 2026-12-11, entered as data until a reminder
-- command exists. Payload format for kind 'reminder': {"text": "..."};
-- the scheduler (Phase 1 step 9) pushes `text` to the group at fire_at.
INSERT INTO scheduled_pushes (kind, fire_at, payload)
VALUES ('reminder', '2026-12-18 18:00:00+08', '{"text": "記得帶維妮去看醫生"}');
