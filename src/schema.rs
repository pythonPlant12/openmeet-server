// @generated automatically by Diesel CLI.

diesel::table! {
    call_session_members (call_session_id, user_id) {
        call_session_id -> Uuid,
        user_id -> Uuid,
        #[max_length = 10]
        status -> Varchar,
        responded_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    call_sessions (id) {
        id -> Uuid,
        conversation_id -> Uuid,
        initiator_id -> Uuid,
        #[max_length = 128]
        sfu_room_id -> Varchar,
        #[max_length = 10]
        status -> Varchar,
        expires_at -> Timestamptz,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    conversation_members (conversation_id, user_id) {
        conversation_id -> Uuid,
        user_id -> Uuid,
        #[max_length = 10]
        role -> Varchar,
        joined_at -> Timestamptz,
    }
}

diesel::table! {
    conversation_messages (sequence) {
        sequence -> Int8,
        conversation_id -> Uuid,
        sender_id -> Nullable<Uuid>,
        #[max_length = 255]
        sender_name -> Varchar,
        content -> Text,
        created_at -> Timestamptz,
        reply_to_sequence -> Nullable<Int8>,
        sender_guest_id -> Nullable<Uuid>,
        formatted -> Bool,
        edited_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    message_edit_unreads (message_sequence, user_id) {
        message_sequence -> Int8,
        user_id -> Uuid,
    }
}

diesel::table! {
    conversation_message_attachments (id) {
        id -> Uuid,
        message_sequence -> Int8,
        storage_key -> Text,
        #[max_length = 255]
        file_name -> Varchar,
        #[max_length = 255]
        content_type -> Varchar,
        byte_size -> Int8,
        created_at -> Timestamptz,
        voice_duration_ms -> Nullable<Int4>,
        voice_waveform -> Nullable<Bytea>,
    }
}

diesel::table! {
    meeting_participants (id) {
        id -> Uuid,
        meeting_session_id -> Uuid,
        #[max_length = 64]
        participant_id -> Varchar,
        user_id -> Nullable<Uuid>,
        #[max_length = 80]
        display_name -> Varchar,
        joined_at -> Timestamptz,
        left_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    meeting_room_invitations (room_id, user_id) {
        #[max_length = 128]
        room_id -> Varchar,
        user_id -> Uuid,
        invited_by -> Uuid,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    meeting_rooms (room_id) {
        #[max_length = 128]
        room_id -> Varchar,
        owner_id -> Uuid,
        #[max_length = 20]
        access_policy -> Varchar,
        password_hash -> Nullable<Text>,
        created_at -> Timestamptz,
        updated_at -> Timestamptz,
    }
}

diesel::table! {
    meeting_sessions (id) {
        id -> Uuid,
        #[max_length = 128]
        sfu_room_id -> Varchar,
        started_at -> Timestamptz,
        ended_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    message_reactions (message_sequence, user_id, emoji) {
        message_sequence -> Int8,
        user_id -> Uuid,
        #[max_length = 32]
        emoji -> Varchar,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    chat_segments (id) {
        id -> Uuid,
        user_id -> Uuid,
        #[max_length = 32]
        title -> Varchar,
        position -> Int4,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    chat_segment_conversations (segment_id, conversation_id) {
        segment_id -> Uuid,
        conversation_id -> Uuid,
        added_at -> Timestamptz,
    }
}

diesel::table! {
    conversation_guest_read_states (conversation_id, guest_id) {
        conversation_id -> Uuid,
        guest_id -> Uuid,
        last_delivered_sequence -> Int8,
        last_read_sequence -> Int8,
        updated_at -> Timestamptz,
    }
}

diesel::table! {
    conversation_hidden_states (conversation_id, user_id) {
        conversation_id -> Uuid,
        user_id -> Uuid,
        hidden_at -> Timestamptz,
    }
}

diesel::table! {
    conversation_pins (user_id, conversation_id) {
        user_id -> Uuid,
        conversation_id -> Uuid,
        pinned_at -> Timestamptz,
    }
}

diesel::table! {
    conversation_read_states (conversation_id, user_id) {
        conversation_id -> Uuid,
        user_id -> Uuid,
        last_read_sequence -> Int8,
        updated_at -> Timestamptz,
        marked_unread -> Bool,
        last_delivered_sequence -> Int8,
    }
}

diesel::table! {
    conversations (id) {
        id -> Uuid,
        #[max_length = 10]
        kind -> Varchar,
        creator_id -> Uuid,
        #[max_length = 128]
        title -> Nullable<Varchar>,
        #[max_length = 20]
        access_policy -> Nullable<Varchar>,
        #[max_length = 255]
        password_hash -> Nullable<Varchar>,
        direct_user_low_id -> Nullable<Uuid>,
        direct_user_high_id -> Nullable<Uuid>,
        #[max_length = 22]
        group_code -> Nullable<Varchar>,
        #[max_length = 80]
        legacy_group_code -> Nullable<Varchar>,
        #[max_length = 512]
        avatar_key -> Nullable<Varchar>,
        created_at -> Timestamptz,
        updated_at -> Timestamptz,
        #[max_length = 128]
        meeting_room_id -> Nullable<Varchar>,
    }
}

diesel::table! {
    direct_message_requests (id) {
        id -> Uuid,
        requester_id -> Uuid,
        recipient_id -> Uuid,
        #[max_length = 10]
        status -> Varchar,
        created_at -> Timestamptz,
        updated_at -> Timestamptz,
    }
}

diesel::table! {
    friendships (id) {
        id -> Uuid,
        requester_id -> Uuid,
        addressee_id -> Uuid,
        #[max_length = 20]
        status -> Varchar,
        created_at -> Timestamptz,
        updated_at -> Timestamptz,
    }
}

diesel::table! {
    group_invitations (id) {
        id -> Uuid,
        conversation_id -> Uuid,
        inviter_id -> Uuid,
        invitee_id -> Uuid,
        #[max_length = 10]
        status -> Varchar,
        created_at -> Timestamptz,
        responded_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    call_read_states (call_session_id, user_id) {
        call_session_id -> Uuid,
        user_id -> Uuid,
        read_at -> Timestamptz,
    }
}

diesel::table! {
    notifications (id) {
        id -> Uuid,
        recipient_id -> Uuid,
        actor_id -> Uuid,
        #[max_length = 64]
        kind -> Varchar,
        data -> Jsonb,
        created_at -> Timestamptz,
        read_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    users (id) {
        id -> Uuid,
        #[max_length = 255]
        email -> Varchar,
        #[max_length = 255]
        name -> Varchar,
        #[max_length = 50]
        nickname -> Varchar,
        #[max_length = 255]
        avatar_key -> Nullable<Varchar>,
        #[max_length = 255]
        password_hash -> Nullable<Varchar>,
        #[max_length = 50]
        role -> Varchar,
        #[max_length = 20]
        status -> Varchar,
        #[max_length = 255]
        status_message -> Varchar,
        created_at -> Timestamp,
        updated_at -> Timestamp,
        email_verified_at -> Nullable<Timestamp>,
    }
}

diesel::table! {
    permissions (key) {
        #[max_length = 64]
        key -> Varchar,
        #[max_length = 255]
        description -> Varchar,
    }
}

diesel::table! {
    role_permissions (role_name, permission_key) {
        #[max_length = 50]
        role_name -> Varchar,
        #[max_length = 64]
        permission_key -> Varchar,
    }
}

diesel::table! {
    roles (name) {
        #[max_length = 50]
        name -> Varchar,
        #[max_length = 255]
        description -> Varchar,
        is_system -> Bool,
        created_at -> Timestamptz,
        updated_at -> Timestamptz,
    }
}

diesel::table! {
    email_tokens (id) {
        id -> Uuid,
        user_id -> Uuid,
        #[max_length = 32]
        purpose -> Varchar,
        #[max_length = 64]
        token_hash -> Varchar,
        expires_at -> Timestamp,
        created_at -> Timestamp,
    }
}

diesel::table! {
    user_identities (id) {
        id -> Uuid,
        user_id -> Uuid,
        #[max_length = 32]
        provider -> Varchar,
        #[max_length = 255]
        provider_subject -> Varchar,
        created_at -> Timestamp,
    }
}

diesel::table! {
    refresh_tokens (id) {
        id -> Uuid,
        user_id -> Uuid,
        #[max_length = 255]
        token_hash -> Varchar,
        expires_at -> Timestamp,
        created_at -> Timestamp,
    }
}

diesel::table! {
    revoked_sfu_rooms (sfu_room_id) {
        #[max_length = 128]
        sfu_room_id -> Varchar,
        revoked_at -> Timestamptz,
    }
}

diesel::table! {
    user_presence (user_id) {
        user_id -> Uuid,
        last_seen_at -> Timestamptz,
    }
}

// Foreign key relationship: refresh_tokens.user_id -> users.id
diesel::joinable!(refresh_tokens -> users (user_id));
diesel::joinable!(email_tokens -> users (user_id));
diesel::joinable!(user_identities -> users (user_id));
diesel::joinable!(conversation_members -> conversations (conversation_id));
diesel::joinable!(conversation_messages -> conversations (conversation_id));
diesel::joinable!(conversation_messages -> users (sender_id));
diesel::joinable!(conversation_message_attachments -> conversation_messages (message_sequence));
diesel::joinable!(chat_segment_conversations -> chat_segments (segment_id));
diesel::joinable!(chat_segment_conversations -> conversations (conversation_id));
diesel::joinable!(chat_segments -> users (user_id));
diesel::joinable!(conversation_guest_read_states -> conversations (conversation_id));
diesel::joinable!(conversation_hidden_states -> conversations (conversation_id));
diesel::joinable!(conversation_hidden_states -> users (user_id));
diesel::joinable!(conversation_pins -> conversations (conversation_id));
diesel::joinable!(conversation_pins -> users (user_id));
diesel::joinable!(conversation_read_states -> conversations (conversation_id));
diesel::joinable!(conversation_read_states -> users (user_id));
diesel::joinable!(call_session_members -> call_sessions (call_session_id));
diesel::joinable!(call_sessions -> conversations (conversation_id));
diesel::joinable!(call_read_states -> call_sessions (call_session_id));
diesel::joinable!(call_read_states -> users (user_id));
diesel::joinable!(group_invitations -> conversations (conversation_id));
diesel::joinable!(message_edit_unreads -> conversation_messages (message_sequence));
diesel::joinable!(message_edit_unreads -> users (user_id));
diesel::joinable!(message_reactions -> conversation_messages (message_sequence));
diesel::joinable!(meeting_participants -> meeting_sessions (meeting_session_id));
diesel::joinable!(meeting_participants -> users (user_id));
diesel::joinable!(meeting_room_invitations -> meeting_rooms (room_id));
diesel::joinable!(meeting_rooms -> users (owner_id));
diesel::joinable!(role_permissions -> permissions (permission_key));
diesel::joinable!(role_permissions -> roles (role_name));
diesel::joinable!(users -> roles (role));

diesel::allow_tables_to_appear_in_same_query!(
    call_read_states,
    call_session_members,
    call_sessions,
    chat_segment_conversations,
    chat_segments,
    conversation_members,
    conversation_message_attachments,
    conversation_messages,
    conversation_guest_read_states,
    conversation_hidden_states,
    conversation_pins,
    conversation_read_states,
    conversations,
    direct_message_requests,
    email_tokens,
    friendships,
    group_invitations,
    meeting_participants,
    meeting_room_invitations,
    meeting_rooms,
    meeting_sessions,
    message_edit_unreads,
    message_reactions,
    notifications,
    permissions,
    refresh_tokens,
    revoked_sfu_rooms,
    role_permissions,
    roles,
    user_identities,
    user_presence,
    users,
);
