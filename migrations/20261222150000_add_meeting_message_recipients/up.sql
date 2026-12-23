-- A meeting chat has no members, so each of its messages keeps who it went to: everyone else in the room when
-- it was sent. A signed-in recipient is their account; a guest is their in-room identity, the SFU participant
-- ID of their connection, as in `conversation_messages.sender_guest_id`. People who join later are not
-- recipients, so they never change the message's status.
CREATE TABLE meeting_message_recipients (
    message_sequence BIGINT NOT NULL REFERENCES conversation_messages(sequence) ON DELETE CASCADE,
    user_id UUID REFERENCES users(id) ON DELETE CASCADE,
    guest_id UUID,
    CONSTRAINT meeting_message_recipients_one_recipient CHECK ((user_id IS NULL) <> (guest_id IS NULL))
);

CREATE UNIQUE INDEX meeting_message_recipients_user_idx
    ON meeting_message_recipients (message_sequence, user_id) WHERE user_id IS NOT NULL;
CREATE UNIQUE INDEX meeting_message_recipients_guest_idx
    ON meeting_message_recipients (message_sequence, guest_id) WHERE guest_id IS NOT NULL;
-- Finds the meeting chats a user received messages in, for delivery reports.
CREATE INDEX meeting_message_recipients_user_id_idx
    ON meeting_message_recipients (user_id, message_sequence) WHERE user_id IS NOT NULL;

-- A guest's progress in a meeting chat, as `conversation_read_states` keeps a signed-in user's. It outlives
-- the guest's pass, so a guest's delivery and read still count after they leave.
CREATE TABLE conversation_guest_read_states (
    conversation_id UUID NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    guest_id UUID NOT NULL,
    last_delivered_sequence BIGINT NOT NULL DEFAULT 0,
    last_read_sequence BIGINT NOT NULL DEFAULT 0,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (conversation_id, guest_id),
    CONSTRAINT conversation_guest_read_states_nonnegative_sequences
        CHECK (last_delivered_sequence >= 0 AND last_read_sequence >= 0)
);
