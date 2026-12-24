DROP TABLE message_edit_unreads;
ALTER TABLE conversation_messages
    DROP COLUMN edited_at,
    DROP COLUMN formatted;
