-- Chores are added, changed and removed by talking to the bot, not only
-- seeded here. A removed chore is archived, not deleted: its history stays
-- for get_chores, and buttons on old cards still find their instance.
ALTER TABLE chores ADD COLUMN archived_at TIMESTAMPTZ;

-- Two active chores with one name could not be told apart by the model.
-- An archived name may be used again.
CREATE UNIQUE INDEX chores_active_name ON chores (name) WHERE archived_at IS NULL;
