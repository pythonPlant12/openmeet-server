-- Friend-call invitations were replaced by conversation calls (call_sessions), and the old meeting
-- history by meeting_sessions. Nothing reads or writes these tables anymore.
DROP TABLE call_invitations;
DROP FUNCTION enforce_active_call_limit();

DROP TABLE meeting_history;
