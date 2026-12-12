-- Weekly and monthly reminders. A rule in daily_reminders (the name predates
-- them) repeats daily when both columns are NULL, weekly on `weekdays`
-- (ISO: 1 = Monday ... 7 = Sunday), or monthly on `month_day` (the last day
-- of a month that is shorter).
--
-- rota_start_date now means: the date of person_ids[1]'s turn; the turn
-- passes to the next person at each following occurrence. For daily rules
-- that is each calendar day, as before.
ALTER TABLE daily_reminders
    ADD COLUMN weekdays  SMALLINT[],
    ADD COLUMN month_day SMALLINT,
    ADD CONSTRAINT daily_reminders_repeat CHECK (
        (weekdays IS NULL OR month_day IS NULL)
        AND (weekdays IS NULL OR (cardinality(weekdays) >= 1
                                  AND weekdays <@ '{1,2,3,4,5,6,7}'::smallint[]))
        AND (month_day IS NULL OR month_day BETWEEN 1 AND 31)
    );

-- Set on a bot message that asked a question: the LINE account expected to
-- answer. That account's next message is then for the bot even without
-- 「hearth」 (see conversation::take_awaited).
ALTER TABLE conversation ADD COLUMN awaiting_user_id TEXT;
CREATE INDEX conversation_awaiting ON conversation (awaiting_user_id)
    WHERE awaiting_user_id IS NOT NULL;
