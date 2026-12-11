-- Conversation context for the AI: only messages addressed to the bot
-- ("hearth …", @bot, or a reply quoting a bot message) and the bot's own
-- messages (replies and pushes). Plain chat is never stored. Rows older
-- than 7 days are deleted by the scheduler.
CREATE TABLE conversation (
    id              BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    at              TIMESTAMPTZ NOT NULL,
    role            TEXT NOT NULL CHECK (role IN ('user', 'assistant')),
    -- Display name of the person (or a placeholder) for user turns.
    speaker         TEXT,
    text            TEXT NOT NULL,
    -- LINE message id of a bot message; a user quoting it is talking to us.
    line_message_id TEXT UNIQUE
);
CREATE INDEX conversation_at ON conversation (at);
