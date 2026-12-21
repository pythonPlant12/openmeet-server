-- A meeting chat is a conversation of its own kind, linked to one meeting room by the room ID in its link.
-- Rooms without an owner have no `meeting_rooms` row, so the link is the room ID, not a foreign key. Each
-- room has at most one meeting chat, which every live session of the room reuses. It has no members:
-- the people in the room may use it, which the server checks for each request.
ALTER TABLE conversations ADD COLUMN meeting_room_id VARCHAR(128);

CREATE UNIQUE INDEX conversations_meeting_room_id_idx ON conversations (meeting_room_id);

ALTER TABLE conversations DROP CONSTRAINT conversations_valid_kind;
ALTER TABLE conversations
    ADD CONSTRAINT conversations_valid_kind CHECK (kind IN ('group', 'direct', 'meeting'));

ALTER TABLE conversations DROP CONSTRAINT conversations_valid_group;
ALTER TABLE conversations ADD CONSTRAINT conversations_valid_group CHECK ((
    (kind = 'group'
        AND title IS NOT NULL
        AND access_policy IN ('open', 'password', 'friends_only', 'friends_of_friends')
        AND direct_user_low_id IS NULL
        AND direct_user_high_id IS NULL
        AND meeting_room_id IS NULL
        AND ((access_policy = 'password' AND password_hash IS NOT NULL)
            OR (access_policy <> 'password' AND password_hash IS NULL)))
    OR
    (kind = 'direct'
        AND title IS NULL
        AND access_policy IS NULL
        AND password_hash IS NULL
        AND direct_user_low_id IS NOT NULL
        AND direct_user_high_id IS NOT NULL
        AND direct_user_low_id < direct_user_high_id
        AND meeting_room_id IS NULL)
    OR
    (kind = 'meeting'
        AND title IS NULL
        AND access_policy IS NULL
        AND password_hash IS NULL
        AND direct_user_low_id IS NULL
        AND direct_user_high_id IS NULL
        AND meeting_room_id IS NOT NULL)
) IS TRUE);

ALTER TABLE conversations DROP CONSTRAINT conversations_valid_group_metadata;
ALTER TABLE conversations
    ADD CONSTRAINT conversations_valid_group_metadata CHECK ((
        (kind = 'group'
            AND group_code IS NOT NULL
            AND group_code ~ '^[0-9A-Za-z]{22}$'
            AND (legacy_group_code IS NULL
                OR legacy_group_code ~ '^[a-z0-9]+(-[a-z0-9]+)*$')
            AND (avatar_key IS NULL
                OR avatar_key LIKE 'group-avatars/' || id::text || '/%'))
        OR
        (kind IN ('direct', 'meeting')
            AND group_code IS NULL
            AND legacy_group_code IS NULL
            AND avatar_key IS NULL)
    ) IS TRUE);
