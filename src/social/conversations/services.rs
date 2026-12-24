//! What other features use from conversations: the conversation JSON, which groups and group invitations
//! answer with too, group avatar URLs, the access check for a conversation's messages and media, read
//! progress, meeting chats, and every write that groups, messages, meetings, and account deletion make to
//! the conversation tables.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use chrono::{DateTime, Utc};
use diesel::{
    deserialize::QueryableByName,
    dsl::{exists, not},
    prelude::*,
    sql_query,
    sql_types::{Array, BigInt, Bool, Uuid as SqlUuid},
};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use serde::Serialize;
use uuid::Uuid;

use super::models::{Conversation, ConversationMember, NewConversation, NewConversationMember};
use crate::{
    AppState,
    auth::{ChatActor, guest_passes::MeetingChatGuest, models::DELETED_USER_ID},
    common::{ApiError, ApiResult},
    rooms::{
        calls::services::{LiveCallResponse, live_calls_for_conversations},
        meetings::services::{
            LiveRoom, authorize_meeting_chat, authorize_meeting_chat_guest,
            notify_meeting_chat_guests,
        },
    },
    schema::{
        conversation_guest_read_states, conversation_hidden_states, conversation_members,
        conversation_messages, conversation_pins, conversations, message_edit_unreads,
    },
    sfu::repository::RoomRepository,
    social::{
        events::services::SocialResource,
        groups::services::GroupAccessPolicy,
        messages::services::{excerpt, plain_text},
    },
};

/// A conversation is a group, a direct conversation, or a meeting chat, stored in `conversations.kind`. A
/// meeting chat belongs to one meeting room and never appears in the conversations list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ConversationKind {
    Group,
    Direct,
    Meeting,
}

impl ConversationKind {
    fn from_db_value(value: &str) -> Option<Self> {
        match value {
            "group" => Some(Self::Group),
            "direct" => Some(Self::Direct),
            "meeting" => Some(Self::Meeting),
            _ => None,
        }
    }

    /// The kind of a stored conversation, or `None` for an unknown `conversations.kind` value.
    pub(crate) fn of(conversation: &Conversation) -> Option<Self> {
        Self::from_db_value(&conversation.kind)
    }
}

/// One conversation as the signed-in user sees it. Groups and group invitations answer with this shape
/// too, so it lives here rather than in the feature's private serializers: one type keeps the three
/// responses from drifting apart.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConversationResponse {
    pub(crate) id: Uuid,
    pub(crate) kind: ConversationKind,
    pub(crate) title: Option<String>,
    pub(crate) access_policy: Option<GroupAccessPolicy>,
    pub(crate) group_code: Option<String>,
    pub(crate) avatar_url: Option<String>,
    pub(crate) role: Option<String>,
    pub(crate) other_user_id: Option<Uuid>,
    pub(crate) message_count: i64,
    pub(crate) unread_count: i64,
    pub(crate) marked_unread: bool,
    /// The start of the last edited message the user has not seen yet, for the conversations list.
    pub(crate) unread_edit_preview: Option<String>,
    /// When the signed-in user pinned the conversation, or `None` when they have not. Only they see it.
    pub(crate) pinned_at: Option<DateTime<Utc>>,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) updated_at: DateTime<Utc>,
    /// The conversation's live call, if any. Only members receive a conversation, so a person's calls with
    /// others are never visible through it.
    pub(crate) live_call: Option<LiveCallResponse>,
}

/// The conversation as `current_user_id` sees it, with `role` as their group role. Counts, the pin, and the
/// live call start empty; [`user_conversations`] fills them in. Fails with 403 when the user is not one of a
/// direct conversation's two users.
pub(crate) fn conversation_response(
    conversation: &Conversation,
    current_user_id: Uuid,
    role: Option<String>,
) -> ApiResult<ConversationResponse> {
    let kind = ConversationKind::from_db_value(&conversation.kind)
        .ok_or_else(|| ApiError::internal("invalid conversation kind"))?;
    let access_policy = match conversation.access_policy.as_deref() {
        Some(value) => Some(
            GroupAccessPolicy::from_db_value(value)
                .ok_or_else(|| ApiError::internal("invalid group access policy"))?,
        ),
        None => None,
    };
    let other_user_id = match kind {
        ConversationKind::Group | ConversationKind::Meeting => None,
        ConversationKind::Direct => match (
            conversation.direct_user_low_id,
            conversation.direct_user_high_id,
        ) {
            (Some(low_id), Some(high_id)) if low_id == current_user_id => Some(high_id),
            (Some(low_id), Some(high_id)) if high_id == current_user_id => Some(low_id),
            _ => return Err(ApiError::forbidden("Conversation access denied")),
        },
    };
    Ok(ConversationResponse {
        id: conversation.id,
        kind,
        title: conversation.title.clone(),
        access_policy,
        group_code: conversation.group_code.clone(),
        avatar_url: group_avatar_url(conversation),
        role,
        other_user_id,
        message_count: 0,
        unread_count: 0,
        marked_unread: false,
        unread_edit_preview: None,
        pinned_at: None,
        created_at: conversation.created_at,
        updated_at: conversation.updated_at,
        live_call: None,
    })
}

/// The URL of a group's avatar, or `None` without one. The revision changes whenever the group does, so
/// clients refetch a replaced avatar from the same route.
pub(crate) fn group_avatar_url(conversation: &Conversation) -> Option<String> {
    conversation
        .avatar_key
        .as_ref()
        .map(|_| group_avatar_url_with_revision(conversation.id, conversation.updated_at))
}

/// The avatar URL of a group read without its whole row, such as a search result. Call it only for a group
/// that has an avatar.
pub(crate) fn group_avatar_url_with_revision(group_id: Uuid, updated_at: DateTime<Utc>) -> String {
    format!(
        "/social/conversations/groups/{group_id}/avatar?v={}",
        updated_at.timestamp_micros()
    )
}

/// The user's groups and the direct conversations they have not hidden, with message counts, their pins,
/// and live calls: pinned conversations first, newest pin first, then the most recently active.
pub(crate) async fn user_conversations(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> ApiResult<Vec<ConversationResponse>> {
    let memberships: Vec<ConversationMember> = conversation_members::table
        .filter(conversation_members::user_id.eq(user_id))
        .select(ConversationMember::as_select())
        .load(conn)
        .await?;
    let member_roles = memberships
        .iter()
        .map(|member| (member.conversation_id, member.role.clone()))
        .collect::<HashMap<_, _>>();
    let group_ids = memberships
        .iter()
        .map(|member| member.conversation_id)
        .collect::<Vec<_>>();

    let mut groups: Vec<Conversation> = conversations::table
        .filter(conversations::kind.eq("group"))
        .filter(conversations::id.eq_any(group_ids))
        .select(Conversation::as_select())
        .load(conn)
        .await?;
    let mut direct: Vec<Conversation> = conversations::table
        .filter(conversations::kind.eq("direct"))
        .filter(not(exists(
            conversation_hidden_states::table
                .filter(conversation_hidden_states::conversation_id.eq(conversations::id))
                .filter(conversation_hidden_states::user_id.eq(user_id)),
        )))
        .filter(
            conversations::direct_user_low_id
                .eq(user_id)
                .or(conversations::direct_user_high_id.eq(user_id)),
        )
        .select(Conversation::as_select())
        .load(conn)
        .await?;

    groups.append(&mut direct);
    let mut response = groups
        .iter()
        .map(|conversation| {
            conversation_response(
                conversation,
                user_id,
                member_roles.get(&conversation.id).cloned(),
            )
        })
        .collect::<ApiResult<Vec<_>>>()?;
    fill_user_state(conn, user_id, &mut response).await?;
    // `None` orders before `Some`, so descending puts pinned conversations first.
    response.sort_by(|left, right| {
        right
            .pinned_at
            .cmp(&left.pinned_at)
            .then(right.updated_at.cmp(&left.updated_at))
    });
    Ok(response)
}

/// One conversation as [`user_conversations`] shows it, also a meeting chat, which is never listed. Fails
/// with 404 for an unknown conversation and 403 when the user may not read it.
pub(crate) async fn user_conversation(
    conn: &mut AsyncPgConnection,
    live: &LiveRoom,
    conversation_id: Uuid,
    user_id: Uuid,
) -> ApiResult<ConversationResponse> {
    authorize_conversation_read(conn, live, conversation_id, user_id).await?;
    let conversation: Conversation = conversations::table
        .find(conversation_id)
        .select(Conversation::as_select())
        .first(conn)
        .await?;
    let role = conversation_members::table
        .filter(conversation_members::conversation_id.eq(conversation_id))
        .filter(conversation_members::user_id.eq(user_id))
        .select(conversation_members::role)
        .first::<String>(conn)
        .await
        .optional()?;
    let mut response = [conversation_response(&conversation, user_id, role)?];
    fill_user_state(conn, user_id, &mut response).await?;
    let [response] = response;
    Ok(response)
}

/// Fills in the user's message counts, pins, and the live calls of the conversations.
async fn fill_user_state(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    response: &mut [ConversationResponse],
) -> ApiResult<()> {
    let conversation_ids = response
        .iter()
        .map(|conversation| conversation.id)
        .collect::<Vec<_>>();
    let message_counts = message_counts_for_conversations(conn, user_id, &conversation_ids).await?;
    let mut edit_previews = unread_edit_previews(conn, user_id, &conversation_ids).await?;
    let mut live_calls = live_calls_for_conversations(conn, &conversation_ids, Utc::now()).await?;
    let pins: HashMap<Uuid, DateTime<Utc>> = conversation_pins::table
        .filter(conversation_pins::user_id.eq(user_id))
        .select((
            conversation_pins::conversation_id,
            conversation_pins::pinned_at,
        ))
        .load::<(Uuid, DateTime<Utc>)>(conn)
        .await?
        .into_iter()
        .collect();
    for conversation in response.iter_mut() {
        let counts = message_counts.get(&conversation.id);
        conversation.message_count = counts.map(|counts| counts.message_count).unwrap_or(0);
        conversation.unread_count = counts.map(|counts| counts.unread_count).unwrap_or(0);
        conversation.marked_unread = counts.is_some_and(|counts| counts.marked_unread);
        conversation.unread_edit_preview = edit_previews.remove(&conversation.id);
        conversation.live_call = live_calls.remove(&conversation.id);
        conversation.pinned_at = pins.get(&conversation.id).copied();
    }
    Ok(())
}

#[derive(QueryableByName)]
struct ConversationMessageCounts {
    #[diesel(sql_type = SqlUuid)]
    conversation_id: Uuid,
    #[diesel(sql_type = BigInt)]
    message_count: i64,
    #[diesel(sql_type = BigInt)]
    unread_count: i64,
    #[diesel(sql_type = Bool)]
    marked_unread: bool,
}

async fn message_counts_for_conversations(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    conversation_ids: &[Uuid],
) -> QueryResult<HashMap<Uuid, ConversationMessageCounts>> {
    if conversation_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let counts: Vec<ConversationMessageCounts> = sql_query(
        "SELECT messages.conversation_id,
                COUNT(*)::BIGINT AS message_count,
                COUNT(*) FILTER (
                    WHERE messages.sender_id IS DISTINCT FROM $1
                      AND (messages.sequence > COALESCE(reads.last_read_sequence, 0)
                           OR edits.user_id IS NOT NULL)
                )::BIGINT AS unread_count,
                BOOL_OR(COALESCE(reads.marked_unread, FALSE)) AS marked_unread
         FROM conversation_messages AS messages
         LEFT JOIN conversation_read_states AS reads
           ON reads.conversation_id = messages.conversation_id AND reads.user_id = $1
         LEFT JOIN message_edit_unreads AS edits
           ON edits.message_sequence = messages.sequence AND edits.user_id = $1
         WHERE messages.conversation_id = ANY($2)
         GROUP BY messages.conversation_id",
    )
    .bind::<SqlUuid, _>(user_id)
    .bind::<Array<SqlUuid>, _>(conversation_ids.to_vec())
    .load(conn)
    .await?;

    Ok(counts
        .into_iter()
        .map(|count| (count.conversation_id, count))
        .collect())
}

/// The start of each conversation's last edited message that the user has not seen yet.
async fn unread_edit_previews(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    conversation_ids: &[Uuid],
) -> QueryResult<HashMap<Uuid, String>> {
    let edits: Vec<(Uuid, String, bool)> = message_edit_unreads::table
        .inner_join(conversation_messages::table)
        .filter(message_edit_unreads::user_id.eq(user_id))
        .filter(conversation_messages::conversation_id.eq_any(conversation_ids))
        .order(conversation_messages::edited_at.asc())
        .select((
            conversation_messages::conversation_id,
            conversation_messages::content,
            conversation_messages::formatted,
        ))
        .load(conn)
        .await?;
    // Collecting keeps the last one of each conversation.
    Ok(edits
        .into_iter()
        .map(|(id, content, formatted)| (id, excerpt(&plain_text(&content, formatted))))
        .collect())
}

/// What a person wants to do in a conversation. Groups and direct conversations allow both to the same
/// people; a meeting chat decides each separately (see `authorize_meeting_chat`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConversationAccess {
    /// Reading messages, attachments, and shared media, and marking them read.
    Read,
    /// Everything else: sending, reacting, uploading, and the user's own list settings.
    Write,
}

/// Who is in the live room of the conversation now when it is a meeting chat, empty otherwise. The meeting chat
/// rules need it: read it before opening a transaction, since reading it waits for the room lock.
pub(crate) async fn conversation_live_room(
    conn: &mut AsyncPgConnection,
    room_repo: &Arc<dyn RoomRepository>,
    conversation_id: Uuid,
) -> QueryResult<LiveRoom> {
    let room_id = conversations::table
        .find(conversation_id)
        .select(conversations::meeting_room_id)
        .first::<Option<String>>(conn)
        .await
        .optional()?
        .flatten();
    Ok(match room_id {
        Some(room_id) => LiveRoom::read(room_repo, &room_id).await,
        None => LiveRoom::default(),
    })
}

/// Checks that the user may read and write the conversation: a member of a group, one of the two users of
/// a direct conversation, or someone the meeting chat rules allow, given who is in its room (`live`, from
/// [`conversation_live_room`]). Returns the conversation's kind. Fails with 404 for an unknown conversation
/// and 403 otherwise.
pub(crate) async fn authorize_conversation_access(
    conn: &mut AsyncPgConnection,
    live: &LiveRoom,
    conversation_id: Uuid,
    user_id: Uuid,
) -> ApiResult<ConversationKind> {
    authorize_conversation(
        conn,
        live,
        conversation_id,
        user_id,
        ConversationAccess::Write,
    )
    .await
}

/// Like [`authorize_conversation_access`], for reading only.
pub(crate) async fn authorize_conversation_read(
    conn: &mut AsyncPgConnection,
    live: &LiveRoom,
    conversation_id: Uuid,
    user_id: Uuid,
) -> ApiResult<ConversationKind> {
    authorize_conversation(
        conn,
        live,
        conversation_id,
        user_id,
        ConversationAccess::Read,
    )
    .await
}

/// Like [`authorize_conversation_access`], for the user's own settings of a conversation in their list, such
/// as pins and segments. A meeting chat is never in the list, so it fails with 400 for a person who may read
/// it. It needs no live room, so it may run inside a transaction.
pub(crate) async fn authorize_listed_conversation(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    user_id: Uuid,
) -> ApiResult<()> {
    // Groups and direct conversations allow reading and writing to the same people.
    let live = LiveRoom::default();
    match authorize_conversation_read(conn, &live, conversation_id, user_id).await? {
        ConversationKind::Meeting => Err(ApiError::bad_request(
            "A meeting chat is not in the conversations list",
        )),
        ConversationKind::Group | ConversationKind::Direct => Ok(()),
    }
}

/// Checks that whoever uses a meeting chat route may read or write the conversation: a signed-in user by the
/// rules of [`authorize_conversation_access`], or a guest only in the meeting chat of the room their pass is
/// for, while their connection is in it. Returns the conversation's kind. Fails with 404 for an unknown
/// conversation and 403 otherwise.
pub(crate) async fn authorize_chat_actor(
    conn: &mut AsyncPgConnection,
    live: &LiveRoom,
    conversation_id: Uuid,
    actor: &ChatActor,
    access: ConversationAccess,
) -> ApiResult<ConversationKind> {
    match actor {
        ChatActor::User(user) => {
            authorize_conversation(conn, live, conversation_id, user.id(), access).await
        }
        ChatActor::Guest(guest) => {
            authorize_guest_conversation(conn, conversation_id, guest).await?;
            Ok(ConversationKind::Meeting)
        }
    }
}

/// A guest may use one conversation: the meeting chat of the room their pass is for. Returns it.
async fn authorize_guest_conversation(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    guest: &MeetingChatGuest,
) -> ApiResult<Conversation> {
    let conversation: Conversation = conversations::table
        .find(conversation_id)
        .select(Conversation::as_select())
        .first(conn)
        .await
        .map_err(ApiError::when_not_found("Conversation not found"))?;
    match (
        ConversationKind::of(&conversation),
        conversation.meeting_room_id.as_deref(),
    ) {
        (Some(ConversationKind::Meeting), Some(room_id)) => {
            authorize_meeting_chat_guest(room_id, guest)?;
            Ok(conversation)
        }
        _ => Err(ApiError::forbidden("Conversation access denied")),
    }
}

/// The meeting chat as a guest sees it, with the messages from others after their read progress as unread.
/// Fails like [`authorize_chat_actor`].
pub(crate) async fn guest_conversation(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    guest: &MeetingChatGuest,
) -> ApiResult<ConversationResponse> {
    let conversation = authorize_guest_conversation(conn, conversation_id, guest).await?;
    let last_read_sequence =
        guest_last_read_sequence(conn, conversation_id, guest.guest_id()).await?;
    // Only a direct conversation reads the viewer's ID, and a guest's is always a meeting chat.
    let mut response = conversation_response(&conversation, guest.guest_id(), None)?;
    let messages = conversation_messages::table
        .filter(conversation_messages::conversation_id.eq(conversation_id));
    response.message_count = messages.count().get_result(conn).await?;
    response.unread_count = messages
        .filter(conversation_messages::sequence.gt(last_read_sequence))
        .filter(conversation_messages::sender_guest_id.is_distinct_from(guest.guest_id()))
        .count()
        .get_result(conn)
        .await?;
    Ok(response)
}

async fn authorize_conversation(
    conn: &mut AsyncPgConnection,
    live: &LiveRoom,
    conversation_id: Uuid,
    user_id: Uuid,
    access: ConversationAccess,
) -> ApiResult<ConversationKind> {
    let conversation: Conversation = conversations::table
        .find(conversation_id)
        .select(Conversation::as_select())
        .first(conn)
        .await
        .map_err(ApiError::when_not_found("Conversation not found"))?;

    match ConversationKind::of(&conversation) {
        Some(ConversationKind::Group) => {
            let is_member = conversation_members::table
                .filter(conversation_members::conversation_id.eq(conversation_id))
                .filter(conversation_members::user_id.eq(user_id))
                .select(conversation_members::user_id)
                .first::<Uuid>(conn)
                .await
                .optional()?
                .is_some();
            if is_member {
                Ok(ConversationKind::Group)
            } else {
                Err(ApiError::forbidden("Conversation access denied"))
            }
        }
        Some(ConversationKind::Direct)
            if conversation.direct_user_low_id == Some(user_id)
                || conversation.direct_user_high_id == Some(user_id) =>
        {
            Ok(ConversationKind::Direct)
        }
        Some(ConversationKind::Direct) => Err(ApiError::forbidden("Conversation access denied")),
        Some(ConversationKind::Meeting) => {
            let room_id = conversation
                .meeting_room_id
                .as_deref()
                .ok_or_else(|| ApiError::internal("meeting chat without a room"))?;
            authorize_meeting_chat(conn, live, room_id, user_id, access).await?;
            Ok(ConversationKind::Meeting)
        }
        None => Err(ApiError::internal("invalid conversation kind")),
    }
}

/// The meeting chat of the room, created by `creator` if the room has none yet and a creator is given (see
/// `meeting_chat_creator`). Every session of the room reuses it. `None` when the room has no meeting chat and
/// nobody creates it; otherwise also whether this call created it. The caller has authorized the opener and
/// checked that the room is a meeting, not a call.
pub(crate) async fn meeting_chat(
    conn: &mut AsyncPgConnection,
    room_id: &str,
    creator: Option<Uuid>,
) -> QueryResult<Option<(Conversation, bool)>> {
    let mut created = false;
    if let Some(creator_id) = creator {
        created = diesel::insert_into(conversations::table)
            .values((
                conversations::kind.eq("meeting"),
                conversations::creator_id.eq(creator_id),
                conversations::meeting_room_id.eq(room_id),
            ))
            .on_conflict(conversations::meeting_room_id)
            .do_nothing()
            .execute(conn)
            .await?
            > 0;
    }
    Ok(conversations::table
        .filter(conversations::meeting_room_id.eq(room_id))
        .select(Conversation::as_select())
        .first(conn)
        .await
        .optional()?
        .map(|chat| (chat, created)))
}

/// Advances the user's read progress to `latest_sequence` and clears their unread flag. A read message has also
/// reached the user's device, so delivery progress rises with it. Neither ever moves back. Returns whether
/// either rose, so the caller can tell the other participants. The caller has authorized access to the
/// conversation.
pub(crate) async fn mark_read(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    user_id: Uuid,
    latest_sequence: i64,
) -> QueryResult<bool> {
    // Both CTEs read the same snapshot, so `previous` holds the progress from before the upsert.
    let progress: ProgressChange = sql_query(
        "WITH previous AS (
             SELECT last_read_sequence, last_delivered_sequence
             FROM conversation_read_states
             WHERE conversation_id = $1 AND user_id = $2
         ),
         saved AS (
             INSERT INTO conversation_read_states
                 (conversation_id, user_id, last_read_sequence, last_delivered_sequence)
             VALUES ($1, $2, $3, $3)
             ON CONFLICT (conversation_id, user_id) DO UPDATE
             SET last_read_sequence = GREATEST(
                     conversation_read_states.last_read_sequence,
                     EXCLUDED.last_read_sequence
                 ),
                 last_delivered_sequence = GREATEST(
                     conversation_read_states.last_delivered_sequence,
                     EXCLUDED.last_read_sequence
                 ),
                 marked_unread = FALSE,
                 updated_at = NOW()
             RETURNING last_read_sequence, last_delivered_sequence
         )
         SELECT (saved.last_read_sequence > COALESCE((SELECT last_read_sequence FROM previous), 0)
                 OR saved.last_delivered_sequence
                     > COALESCE((SELECT last_delivered_sequence FROM previous), 0)) AS advanced
         FROM saved",
    )
    .bind::<SqlUuid, _>(conversation_id)
    .bind::<SqlUuid, _>(user_id)
    .bind::<BigInt, _>(latest_sequence)
    .get_result(conn)
    .await?;
    Ok(progress.advanced)
}

/// Raises the user's delivery progress to `sequence`, such as for a message they sent themselves. It never moves
/// back. The caller has authorized access to the conversation.
pub(crate) async fn mark_delivered(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    user_id: Uuid,
    sequence: i64,
) -> QueryResult<()> {
    sql_query(
        "INSERT INTO conversation_read_states (conversation_id, user_id, last_delivered_sequence)
         VALUES ($1, $2, $3)
         ON CONFLICT (conversation_id, user_id) DO UPDATE
         SET last_delivered_sequence = GREATEST(
                 conversation_read_states.last_delivered_sequence,
                 EXCLUDED.last_delivered_sequence
             )",
    )
    .bind::<SqlUuid, _>(conversation_id)
    .bind::<SqlUuid, _>(user_id)
    .bind::<BigInt, _>(sequence)
    .execute(conn)
    .await?;
    Ok(())
}

/// How far the guest has read the meeting chat. Guests have no account, so their progress is kept by their
/// in-room identity, apart from signed-in users' read states.
pub(crate) async fn guest_last_read_sequence(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    guest_id: Uuid,
) -> QueryResult<i64> {
    Ok(conversation_guest_read_states::table
        .find((conversation_id, guest_id))
        .select(conversation_guest_read_states::last_read_sequence)
        .first::<i64>(conn)
        .await
        .optional()?
        .unwrap_or(0))
}

/// [`mark_read`] for a guest in a meeting chat. The progress outlives the guest's pass, so the senders' message
/// status keeps the guest's read after they leave. The caller has authorized the guest.
pub(crate) async fn mark_guest_read(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    guest_id: Uuid,
    latest_sequence: i64,
) -> QueryResult<bool> {
    raise_guest_progress(
        conn,
        conversation_id,
        guest_id,
        latest_sequence,
        latest_sequence,
    )
    .await
}

/// Raises a guest's delivery progress in a meeting chat to `sequence`. Returns whether it rose. The caller has
/// authorized the guest.
pub(crate) async fn mark_guest_delivered(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    guest_id: Uuid,
    sequence: i64,
) -> QueryResult<bool> {
    raise_guest_progress(conn, conversation_id, guest_id, sequence, 0).await
}

/// Neither sequence ever moves back, and a read message has also been delivered.
async fn raise_guest_progress(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    guest_id: Uuid,
    delivered: i64,
    read: i64,
) -> QueryResult<bool> {
    // Both CTEs read the same snapshot, so `previous` holds the progress from before the upsert.
    let progress: ProgressChange = sql_query(
        "WITH previous AS (
             SELECT last_read_sequence, last_delivered_sequence
             FROM conversation_guest_read_states
             WHERE conversation_id = $1 AND guest_id = $2
         ),
         saved AS (
             INSERT INTO conversation_guest_read_states
                 (conversation_id, guest_id, last_delivered_sequence, last_read_sequence)
             VALUES ($1, $2, GREATEST($3, $4), $4)
             ON CONFLICT (conversation_id, guest_id) DO UPDATE
             SET last_read_sequence = GREATEST(
                     conversation_guest_read_states.last_read_sequence,
                     EXCLUDED.last_read_sequence
                 ),
                 last_delivered_sequence = GREATEST(
                     conversation_guest_read_states.last_delivered_sequence,
                     EXCLUDED.last_delivered_sequence
                 ),
                 updated_at = NOW()
             RETURNING last_read_sequence, last_delivered_sequence
         )
         SELECT (saved.last_read_sequence > COALESCE((SELECT last_read_sequence FROM previous), 0)
                 OR saved.last_delivered_sequence
                     > COALESCE((SELECT last_delivered_sequence FROM previous), 0)) AS advanced
         FROM saved",
    )
    .bind::<SqlUuid, _>(conversation_id)
    .bind::<SqlUuid, _>(guest_id)
    .bind::<BigInt, _>(delivered)
    .bind::<BigInt, _>(read)
    .get_result(conn)
    .await?;
    Ok(progress.advanced)
}

#[derive(QueryableByName)]
struct ProgressChange {
    #[diesel(sql_type = Bool)]
    advanced: bool,
}

/// How far one participant has got in a conversation: the highest sequence that reached one of their devices
/// and the highest one they read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, QueryableByName)]
pub(crate) struct ParticipantProgress {
    #[diesel(sql_type = BigInt)]
    pub(crate) delivered: i64,
    #[diesel(sql_type = BigInt)]
    pub(crate) read: i64,
}

/// The sequences through which every other participant has received and read messages. A sender's message is
/// delivered when its sequence is at most `delivered_through_sequence`, and read when it is at most
/// `read_through_sequence`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessageReceipts {
    pub(crate) delivered_through_sequence: i64,
    pub(crate) read_through_sequence: i64,
}

/// Aggregates the progress of the participants a message went to: it is delivered or read only once all of
/// them have received or read it. With nobody else, nothing is delivered or read.
pub(crate) fn message_receipts(others: &[ParticipantProgress]) -> MessageReceipts {
    MessageReceipts {
        delivered_through_sequence: others
            .iter()
            .map(|progress| progress.delivered.max(progress.read))
            .min()
            .unwrap_or(0),
        read_through_sequence: others
            .iter()
            .map(|progress| progress.read)
            .min()
            .unwrap_or(0),
    }
}

/// The receipts of the conversation as `viewer_id` sees them: the progress of every participant except them.
pub(crate) async fn conversation_receipts(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    viewer_id: Uuid,
) -> QueryResult<MessageReceipts> {
    let others: Vec<ParticipantProgress> = sql_query(format!(
        "WITH participants AS ({CONVERSATION_PARTICIPANTS})
         SELECT COALESCE(reads.last_delivered_sequence, 0) AS delivered,
                COALESCE(reads.last_read_sequence, 0) AS read
         FROM participants
         LEFT JOIN conversation_read_states AS reads
           ON reads.conversation_id = participants.conversation_id
          AND reads.user_id = participants.user_id
         WHERE participants.user_id IS NOT NULL AND participants.user_id <> $2"
    ))
    .bind::<Array<SqlUuid>, _>(vec![conversation_id])
    .bind::<SqlUuid, _>(viewer_id)
    .load(conn)
    .await?;
    Ok(message_receipts(&others))
}

/// The participants of the conversations in `$1` (a UUID array), as `(conversation_id, user_id)` rows: a group's
/// members and the two users of a direct conversation. A direct conversation's user is NULL once their account
/// is deleted, so callers filter NULLs.
const CONVERSATION_PARTICIPANTS: &str =
    "SELECT conversation_id, user_id FROM conversation_members WHERE conversation_id = ANY($1)
     UNION
     SELECT id, direct_user_low_id FROM conversations WHERE id = ANY($1) AND kind = 'direct'
     UNION
     SELECT id, direct_user_high_id FROM conversations WHERE id = ANY($1) AND kind = 'direct'";

#[derive(QueryableByName)]
struct Participant {
    #[diesel(sql_type = SqlUuid)]
    user_id: Uuid,
}

/// Everyone in any of the conversations except `excluded_user_id`: the two users of a direct conversation and
/// a group's members, each once.
pub(crate) async fn other_participants(
    conn: &mut AsyncPgConnection,
    conversation_ids: &[Uuid],
    excluded_user_id: Uuid,
) -> QueryResult<Vec<Uuid>> {
    if conversation_ids.is_empty() {
        return Ok(Vec::new());
    }
    let participants: Vec<Participant> = sql_query(format!(
        "SELECT DISTINCT user_id FROM ({CONVERSATION_PARTICIPANTS}) AS participants
         WHERE user_id IS NOT NULL AND user_id <> $2"
    ))
    .bind::<Array<SqlUuid>, _>(conversation_ids.to_vec())
    .bind::<SqlUuid, _>(excluded_user_id)
    .load(conn)
    .await?;
    Ok(participants
        .into_iter()
        .map(|participant| participant.user_id)
        .collect())
}

/// Tells the people who see message status in the conversations that a reader's delivery or read progress
/// changed, so their ticks update: the other participants of a group or direct conversation, and everyone in a
/// meeting chat's room, guests over signaling. `reader` is the signed-in user whose progress changed, who is
/// left out; a guest reader is `None`.
pub(crate) async fn publish_progress_change(
    state: &AppState,
    conn: &mut AsyncPgConnection,
    conversation_ids: &[Uuid],
    reader: Option<Uuid>,
) -> QueryResult<()> {
    let mut users = match reader {
        Some(reader) => other_participants(conn, conversation_ids, reader).await?,
        None => Vec::new(),
    };
    let meeting_chats: Vec<(Uuid, Option<String>)> = conversations::table
        .filter(conversations::id.eq_any(conversation_ids))
        .filter(conversations::meeting_room_id.is_not_null())
        .select((conversations::id, conversations::meeting_room_id))
        .load(conn)
        .await?;
    for (conversation_id, room_id) in meeting_chats {
        let Some(room_id) = room_id else { continue };
        users.extend(
            LiveRoom::read(&state.room_repo, &room_id)
                .await
                .users()
                .into_iter()
                .filter(|user_id| Some(*user_id) != reader),
        );
        notify_meeting_chat_guests(&state.room_repo, &room_id, conversation_id);
    }
    state
        .social_events
        .publish(users, SocialResource::Conversations);
    Ok(())
}

/// Moves the conversation to the top of every list after a new message, and shows it again to the
/// participants other than the sender who hid it. A guest sender (`None`) has no account. The caller has
/// authorized the sender.
pub(crate) async fn bump_for_new_message(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    sender_id: Option<Uuid>,
) -> QueryResult<()> {
    touch(conn, conversation_id).await?;
    diesel::delete(
        conversation_hidden_states::table
            .filter(conversation_hidden_states::conversation_id.eq(conversation_id))
            .filter(
                conversation_hidden_states::user_id
                    .nullable()
                    .is_distinct_from(sender_id),
            ),
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Marks the conversation as changed now, which also changes its group avatar URL's revision.
pub(crate) async fn touch(conn: &mut AsyncPgConnection, conversation_id: Uuid) -> QueryResult<()> {
    diesel::update(conversations::table.find(conversation_id))
        .set(conversations::updated_at.eq(Utc::now()))
        .execute(conn)
        .await?;
    Ok(())
}

/// Creates a group with its creator in the `creator` role and `member_ids` as members. The caller has
/// validated the group and authorized its members.
pub(crate) async fn insert_group(
    conn: &mut AsyncPgConnection,
    group: NewConversation,
    member_ids: &[Uuid],
) -> QueryResult<Conversation> {
    let conversation: Conversation = diesel::insert_into(conversations::table)
        .values(group)
        .returning(Conversation::as_returning())
        .get_result(conn)
        .await?;
    let mut members = Vec::with_capacity(member_ids.len() + 1);
    members.push(NewConversationMember {
        conversation_id: conversation.id,
        user_id: conversation.creator_id,
        role: "creator".to_string(),
    });
    members.extend(member_ids.iter().map(|member_id| NewConversationMember {
        conversation_id: conversation.id,
        user_id: *member_id,
        role: "member".to_string(),
    }));
    diesel::insert_into(conversation_members::table)
        .values(&members)
        .execute(conn)
        .await?;
    Ok(conversation)
}

/// Replaces a group's title, access policy, and password hash. The caller has authorized a group admin
/// and validated the values.
pub(crate) async fn update_group(
    conn: &mut AsyncPgConnection,
    group_id: Uuid,
    title: String,
    access_policy: GroupAccessPolicy,
    password_hash: Option<String>,
) -> QueryResult<Conversation> {
    diesel::update(conversations::table.find(group_id))
        .set((
            conversations::title.eq(title),
            conversations::access_policy.eq(access_policy.as_db_value()),
            conversations::password_hash.eq(password_hash),
            conversations::updated_at.eq(Utc::now()),
        ))
        .returning(Conversation::as_returning())
        .get_result(conn)
        .await
}

/// Sets or clears a group's avatar storage key. The caller has authorized a group admin and deletes the
/// replaced file.
pub(crate) async fn set_group_avatar(
    conn: &mut AsyncPgConnection,
    group_id: Uuid,
    avatar_key: Option<&str>,
) -> QueryResult<Conversation> {
    diesel::update(conversations::table.find(group_id))
        .set((
            conversations::avatar_key.eq(avatar_key),
            conversations::updated_at.eq(Utc::now()),
        ))
        .returning(Conversation::as_returning())
        .get_result(conn)
        .await
}

/// Adds the user to a group as a `member`. Does nothing to an existing member's role. The caller has
/// authorized the admission.
pub(crate) async fn add_member(
    conn: &mut AsyncPgConnection,
    group_id: Uuid,
    user_id: Uuid,
) -> QueryResult<()> {
    diesel::insert_into(conversation_members::table)
        .values(NewConversationMember {
            conversation_id: group_id,
            user_id,
            role: "member".to_string(),
        })
        .on_conflict((
            conversation_members::conversation_id,
            conversation_members::user_id,
        ))
        .do_nothing()
        .execute(conn)
        .await?;
    touch(conn, group_id).await
}

/// Removes the user from a group with their pin on it. Returns whether they were a member. The caller has
/// authorized the removal and passed on the group first if the user created it.
pub(crate) async fn remove_member(
    conn: &mut AsyncPgConnection,
    group_id: Uuid,
    user_id: Uuid,
) -> QueryResult<bool> {
    let removed = diesel::delete(
        conversation_members::table
            .filter(conversation_members::conversation_id.eq(group_id))
            .filter(conversation_members::user_id.eq(user_id)),
    )
    .execute(conn)
    .await?;
    if removed == 0 {
        return Ok(false);
    }
    unpin(conn, group_id, user_id).await?;
    touch(conn, group_id).await?;
    Ok(true)
}

/// Removes the user's pin on the conversation, if any. The caller acts for that user.
pub(super) async fn unpin(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    user_id: Uuid,
) -> QueryResult<()> {
    diesel::delete(
        conversation_pins::table
            .filter(conversation_pins::user_id.eq(user_id))
            .filter(conversation_pins::conversation_id.eq(conversation_id)),
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Changes a group member's role. Returns whether the user is a member. The caller has authorized the
/// change.
pub(crate) async fn set_member_role(
    conn: &mut AsyncPgConnection,
    group_id: Uuid,
    user_id: Uuid,
    role: &str,
) -> QueryResult<bool> {
    let updated = diesel::update(
        conversation_members::table
            .filter(conversation_members::conversation_id.eq(group_id))
            .filter(conversation_members::user_id.eq(user_id)),
    )
    .set(conversation_members::role.eq(role))
    .execute(conn)
    .await?;
    if updated == 0 {
        return Ok(false);
    }
    touch(conn, group_id).await?;
    Ok(true)
}

/// Makes the next person in line the creator of a group its creator is leaving. Returns the new creator,
/// or `None` with nothing changed when nobody else is a member. The caller holds the group's row lock.
pub(crate) async fn pass_group_ownership(
    conn: &mut AsyncPgConnection,
    group_id: Uuid,
    leaving_user_id: Uuid,
) -> QueryResult<Option<Uuid>> {
    let members = members_by_role(conn, group_id).await?;
    let Some(successor) = group_successor(&members, leaving_user_id) else {
        return Ok(None);
    };
    make_creator(conn, group_id, successor).await?;
    Ok(Some(successor))
}

async fn members_by_role(
    conn: &mut AsyncPgConnection,
    group_id: Uuid,
) -> QueryResult<Vec<(Uuid, String, DateTime<Utc>)>> {
    conversation_members::table
        .filter(conversation_members::conversation_id.eq(group_id))
        .select((
            conversation_members::user_id,
            conversation_members::role,
            conversation_members::joined_at,
        ))
        .load(conn)
        .await
}

async fn make_creator(
    conn: &mut AsyncPgConnection,
    group_id: Uuid,
    user_id: Uuid,
) -> QueryResult<()> {
    diesel::update(conversations::table.find(group_id))
        .set(conversations::creator_id.eq(user_id))
        .execute(conn)
        .await?;
    diesel::update(
        conversation_members::table
            .filter(conversation_members::conversation_id.eq(group_id))
            .filter(conversation_members::user_id.eq(user_id)),
    )
    .set(conversation_members::role.eq("creator"))
    .execute(conn)
    .await?;
    Ok(())
}

/// Who owns a group after its owner leaves: the admin who joined first, otherwise the member who joined first.
fn group_successor(members: &[(Uuid, String, DateTime<Utc>)], leaving: Uuid) -> Option<Uuid> {
    let staying = || members.iter().filter(|(id, _, _)| *id != leaving);
    staying()
        .filter(|(_, role, _)| role == "admin")
        .min_by_key(|(_, _, joined_at)| *joined_at)
        .or_else(|| staying().min_by_key(|(_, _, joined_at)| *joined_at))
        .map(|(id, _, _)| *id)
}

/// Deletes the conversations with their members, messages, read and hidden states, pins, and calls, which the
/// foreign keys cascade. Returns their group avatar storage keys for the caller to delete. The caller has
/// authorized the deletion and has read whatever it needs from the cascaded rows.
pub(crate) async fn delete_conversations(
    conn: &mut AsyncPgConnection,
    conversation_ids: &[Uuid],
) -> QueryResult<Vec<String>> {
    if conversation_ids.is_empty() {
        return Ok(Vec::new());
    }
    let avatar_keys =
        diesel::delete(conversations::table.filter(conversations::id.eq_any(conversation_ids)))
            .returning(conversations::avatar_key)
            .get_results::<Option<String>>(conn)
            .await?;
    Ok(avatar_keys.into_iter().flatten().collect())
}

/// The user's conversations once their groups are passed on, for account deletion.
pub(crate) struct ReleasedConversations {
    /// Direct conversations and groups with no other member. They end with the account.
    pub(crate) ended: Vec<Uuid>,
    /// The groups that stay without the user.
    pub(crate) kept_groups: Vec<Uuid>,
    /// The other members of those conversations, whose conversation lists change.
    pub(crate) recipients: HashSet<Uuid>,
}

/// First step of account deletion: passes on every group the user created to the next person in line, as
/// when a creator leaves, and sorts the user's conversations into the ones that end with the account and
/// the groups that stay. The caller deletes the ended ones with [`delete_conversations`] after reading
/// what it needs from them. The caller has authorized the deletion and runs this in its transaction.
pub(crate) async fn release_user_conversations(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> QueryResult<ReleasedConversations> {
    let mut ended: Vec<Uuid> = conversations::table
        .filter(conversations::kind.eq("direct"))
        .filter(
            conversations::direct_user_low_id
                .eq(user_id)
                .or(conversations::direct_user_high_id.eq(user_id)),
        )
        .select(conversations::id)
        .load(conn)
        .await?;
    let groups: Vec<(Uuid, Uuid)> = conversations::table
        .inner_join(conversation_members::table)
        .filter(conversations::kind.eq("group"))
        .filter(conversation_members::user_id.eq(user_id))
        .select((conversations::id, conversations::creator_id))
        .for_update()
        .load(conn)
        .await?;
    let mut kept_groups = Vec::new();
    let mut recipients = HashSet::new();
    for (group_id, creator_id) in groups {
        let members = members_by_role(conn, group_id).await?;
        let Some(successor) = group_successor(&members, user_id) else {
            ended.push(group_id);
            continue;
        };
        if creator_id == user_id {
            make_creator(conn, group_id, successor).await?;
        }
        recipients.extend(members.iter().map(|(id, _, _)| *id));
        kept_groups.push(group_id);
    }
    recipients.extend(
        conversation_members::table
            .filter(conversation_members::conversation_id.eq_any(&ended))
            .select(conversation_members::user_id)
            .load::<Uuid>(conn)
            .await?,
    );
    recipients.remove(&user_id);
    Ok(ReleasedConversations {
        ended,
        kept_groups,
        recipients,
    })
}

/// Last step of account deletion: groups that still name the user as creator after they left name the
/// deleted-account placeholder, so the groups stay. The user's member rows, read and hidden states, pins,
/// and direct-message requests go with the `users` row through their foreign keys. The caller has authorized
/// the deletion and runs this in its transaction.
pub(crate) async fn delete_user_data(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> QueryResult<()> {
    diesel::update(conversations::table.filter(conversations::creator_id.eq(user_id)))
        .set(conversations::creator_id.eq(DELETED_USER_ID))
        .execute(conn)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, TimeZone, Utc};
    use uuid::Uuid;

    use super::{
        MessageReceipts, ParticipantProgress, group_avatar_url_with_revision, group_successor,
        message_receipts,
    };

    #[test]
    fn group_avatar_url_changes_revision_without_changing_route() {
        let group_id = Uuid::new_v4();
        let first_update = Utc.timestamp_micros(1_700_000_000_000_000).unwrap();
        let second_update = first_update + Duration::microseconds(1);

        let first = group_avatar_url_with_revision(group_id, first_update);
        let second = group_avatar_url_with_revision(group_id, second_update);

        assert_ne!(first, second);
        assert!(first.starts_with(&format!(
            "/social/conversations/groups/{group_id}/avatar?v="
        )));
        assert!(second.starts_with(&format!(
            "/social/conversations/groups/{group_id}/avatar?v="
        )));
    }

    #[test]
    fn passes_a_group_to_the_earliest_admin_then_the_earliest_member() {
        let at = |minutes: i64| chrono::DateTime::from_timestamp(minutes * 60, 0).unwrap();
        let (owner, admin, early, late) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let members = vec![
            (owner, "creator".to_string(), at(0)),
            (late, "member".to_string(), at(9)),
            (admin, "admin".to_string(), at(5)),
            (early, "member".to_string(), at(1)),
        ];
        assert_eq!(group_successor(&members, owner), Some(admin));
        assert_eq!(group_successor(&members[..2], owner), Some(late));
        let with_early = vec![members[0].clone(), members[1].clone(), members[3].clone()];
        assert_eq!(group_successor(&with_early, owner), Some(early));
        assert_eq!(group_successor(&members[..1], owner), None);
    }

    #[test]
    fn a_message_counts_as_delivered_and_read_only_through_the_slowest_other_participant() {
        let progress = |delivered, read| ParticipantProgress { delivered, read };

        // A direct conversation: the one other person.
        assert_eq!(
            message_receipts(&[progress(12, 7)]),
            MessageReceipts {
                delivered_through_sequence: 12,
                read_through_sequence: 7,
            }
        );
        // A group: the member furthest behind decides each sequence on its own.
        assert_eq!(
            message_receipts(&[progress(20, 18), progress(15, 15), progress(30, 9)]),
            MessageReceipts {
                delivered_through_sequence: 15,
                read_through_sequence: 9,
            }
        );
        // Reading a message means it reached the device, even when no delivery was recorded.
        assert_eq!(
            message_receipts(&[progress(0, 11), progress(14, 3)]),
            MessageReceipts {
                delivered_through_sequence: 11,
                read_through_sequence: 3,
            }
        );
        // Nobody else in the conversation: nothing has been delivered or read.
        assert_eq!(
            message_receipts(&[]),
            MessageReceipts {
                delivered_through_sequence: 0,
                read_through_sequence: 0,
            }
        );
    }
}
