DELETE FROM conversation_messages WHERE sender_id IS NULL;
ALTER TABLE conversation_messages DROP CONSTRAINT conversation_messages_one_sender;
ALTER TABLE conversation_messages DROP COLUMN sender_guest_id;
ALTER TABLE conversation_messages ALTER COLUMN sender_id SET NOT NULL;
