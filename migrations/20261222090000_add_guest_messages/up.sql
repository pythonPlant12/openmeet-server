-- A guest in a meeting has no account, so a guest's message in the meeting chat has no `sender_id`. It keeps
-- the guest's display name in `sender_name` and their in-room identity, the SFU participant ID of the
-- connection that sent it, in `sender_guest_id`. Every message has exactly one of the two.
ALTER TABLE conversation_messages ALTER COLUMN sender_id DROP NOT NULL;
ALTER TABLE conversation_messages ADD COLUMN sender_guest_id UUID;
ALTER TABLE conversation_messages
    ADD CONSTRAINT conversation_messages_one_sender
        CHECK ((sender_id IS NULL) <> (sender_guest_id IS NULL));
