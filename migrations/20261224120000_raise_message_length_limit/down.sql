-- Longer messages sent meanwhile stay as they are; only new and changed ones are checked.
ALTER TABLE conversation_messages
    DROP CONSTRAINT conversation_messages_content_length;

ALTER TABLE conversation_messages
    ADD CONSTRAINT conversation_messages_content_length
        CHECK (char_length(content) BETWEEN 0 AND 2000) NOT VALID;
