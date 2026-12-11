-- Decision 2026-12-11: dog walks are not tracked at all.
DELETE FROM chore_instances
WHERE chore_id IN (SELECT id FROM chores WHERE key IN ('walk_am', 'walk_pm'));
DELETE FROM chores WHERE key IN ('walk_am', 'walk_pm');

-- Rota anchor: on rota_start_date the rota_start_person is on duty, then
-- persons alternate daily in rota_order. Date-difference based, so month
-- ends (31st -> 1st) don't break the alternation like day-parity would.
ALTER TABLE chores
    ADD COLUMN rota_start_date      DATE,
    ADD COLUMN rota_start_person_id BIGINT REFERENCES persons(id);

UPDATE chores
SET rota_start_date = '2026-12-12',
    rota_start_person_id = (SELECT id FROM persons WHERE slug = 'vicky')
WHERE key = 'brush';

ALTER TABLE chores ADD CONSTRAINT chores_rota_anchor CHECK (
    rotation = 'none'
    OR (rota_start_date IS NOT NULL AND rota_start_person_id IS NOT NULL)
);
