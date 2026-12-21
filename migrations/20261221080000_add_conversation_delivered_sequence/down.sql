ALTER TABLE conversation_read_states
    DROP CONSTRAINT conversation_read_states_nonnegative_delivered_sequence,
    DROP COLUMN last_delivered_sequence;
