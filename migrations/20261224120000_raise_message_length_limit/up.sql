-- A message holds up to 2000 lines, which the server checks. This only bounds its size.
ALTER TABLE conversation_messages
    DROP CONSTRAINT conversation_messages_content_length;

ALTER TABLE conversation_messages
    ADD CONSTRAINT conversation_messages_content_length
        CHECK (char_length(content) BETWEEN 0 AND 200000);
