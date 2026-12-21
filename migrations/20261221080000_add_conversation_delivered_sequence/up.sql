-- The highest sequence that reached one of the user's devices, beside the highest one they read. Senders see
-- the two as message status ticks. Like read progress, it never moves back.
ALTER TABLE conversation_read_states
    ADD COLUMN last_delivered_sequence BIGINT NOT NULL DEFAULT 0,
    ADD CONSTRAINT conversation_read_states_nonnegative_delivered_sequence CHECK (last_delivered_sequence >= 0);

-- Existing history predates delivery tracking, so count every message sent so far as delivered.
WITH participants AS (
    SELECT conversation_id, user_id FROM conversation_members
    UNION
    SELECT id, direct_user_low_id FROM conversations WHERE kind = 'direct' AND direct_user_low_id IS NOT NULL
    UNION
    SELECT id, direct_user_high_id FROM conversations WHERE kind = 'direct' AND direct_user_high_id IS NOT NULL
),
latest AS (
    SELECT conversation_id, MAX(sequence) AS sequence FROM conversation_messages GROUP BY conversation_id
)
INSERT INTO conversation_read_states (conversation_id, user_id, last_delivered_sequence)
SELECT participants.conversation_id, participants.user_id, latest.sequence
FROM participants
JOIN latest ON latest.conversation_id = participants.conversation_id
ON CONFLICT (conversation_id, user_id) DO UPDATE
SET last_delivered_sequence = EXCLUDED.last_delivered_sequence;
