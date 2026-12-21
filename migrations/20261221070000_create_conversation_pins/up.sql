-- A pinned conversation stays at the top of its user's conversations list, newest pin first. Only that user
-- sees the pin. The server allows each user a few pins; see the pin handler.
CREATE TABLE conversation_pins (
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    conversation_id UUID NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    pinned_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (user_id, conversation_id)
);

CREATE INDEX conversation_pins_conversation ON conversation_pins (conversation_id);
