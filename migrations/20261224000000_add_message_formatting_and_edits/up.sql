-- Messages written in the formatting editor keep their text as Markdown. Older messages stay literal, so a `*`
-- someone typed before never turns into formatting.
ALTER TABLE conversation_messages
    ADD COLUMN formatted BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN edited_at TIMESTAMPTZ;

-- Read progress is one sequence per conversation, so it cannot say that an earlier message is unread again. Each
-- row is a signed-in reader who had read a message before it was edited and has not seen the new text yet.
CREATE TABLE message_edit_unreads (
    message_sequence BIGINT NOT NULL REFERENCES conversation_messages(sequence) ON DELETE CASCADE,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    PRIMARY KEY (message_sequence, user_id)
);

CREATE INDEX message_edit_unreads_user_idx ON message_edit_unreads (user_id, message_sequence);
