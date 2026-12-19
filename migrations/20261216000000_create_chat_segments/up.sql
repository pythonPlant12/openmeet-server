-- A segment is a user's own named set of conversations, shown as a chip above the chat list. Only its owner
-- sees it. A conversation can be in several segments.
CREATE TABLE chat_segments (
    id UUID PRIMARY KEY,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    title VARCHAR(32) NOT NULL CHECK (char_length(btrim(title)) BETWEEN 1 AND 32),
    position INTEGER NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (user_id, title)
);

CREATE INDEX chat_segments_user_position ON chat_segments (user_id, position);

CREATE TABLE chat_segment_conversations (
    segment_id UUID NOT NULL REFERENCES chat_segments(id) ON DELETE CASCADE,
    conversation_id UUID NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    added_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (segment_id, conversation_id)
);

CREATE INDEX chat_segment_conversations_conversation ON chat_segment_conversations (conversation_id);
