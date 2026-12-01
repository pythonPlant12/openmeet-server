-- Recreates the empty tables as the earlier migrations left them. Their rows are not restored.
CREATE TABLE meeting_history (
    id UUID PRIMARY KEY DEFAULT uuid_generate_v4(),
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    room_id VARCHAR(128) NOT NULL,
    last_joined_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CONSTRAINT meeting_history_user_room_unique UNIQUE (user_id, room_id),
    CONSTRAINT meeting_history_valid_room_id CHECK (room_id ~ '^[A-Za-z0-9_-]{1,128}$')
);

CREATE INDEX meeting_history_user_last_joined_idx ON meeting_history(user_id, last_joined_at DESC);

CREATE TABLE call_invitations (
    id UUID PRIMARY KEY DEFAULT uuid_generate_v4(),
    caller_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    callee_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    room_id VARCHAR(128) NOT NULL,
    status VARCHAR(20) NOT NULL DEFAULT 'pending',
    expires_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    responded_at TIMESTAMPTZ,
    CONSTRAINT call_invitations_different_users CHECK (caller_id <> callee_id),
    CONSTRAINT call_invitations_valid_status
        CHECK (status IN ('pending', 'accepted', 'declined', 'expired')),
    CONSTRAINT call_invitations_valid_room_id CHECK (room_id ~ '^[A-Za-z0-9_-]{1,128}$'),
    CONSTRAINT call_invitations_valid_expiration CHECK (expires_at > created_at)
);

CREATE INDEX call_invitations_callee_status_idx ON call_invitations(callee_id, status);
CREATE INDEX call_invitations_expires_at_idx ON call_invitations(expires_at);
CREATE INDEX call_invitations_caller_id_idx ON call_invitations(caller_id);
CREATE UNIQUE INDEX call_invitations_one_pending_pair_idx
    ON call_invitations(LEAST(caller_id, callee_id), GREATEST(caller_id, callee_id))
    WHERE status = 'pending';

CREATE FUNCTION enforce_active_call_limit() RETURNS TRIGGER AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(hashtextextended(NEW.caller_id::text, 2));

    IF (SELECT COUNT(*) FROM call_invitations WHERE caller_id = NEW.caller_id AND status = 'pending' AND expires_at > NOW()) >= 10 THEN
        RAISE EXCEPTION 'too many active calls' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER call_invitations_active_limit
    BEFORE INSERT ON call_invitations
    FOR EACH ROW
    EXECUTE FUNCTION enforce_active_call_limit();
