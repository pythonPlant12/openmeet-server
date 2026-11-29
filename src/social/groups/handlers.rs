use std::collections::HashSet;

use axum::{
    Json,
    extract::{Multipart, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use chrono::{DateTime, Utc};
use diesel::{
    deserialize::QueryableByName,
    prelude::*,
    sql_query,
    sql_types::{BigInt, Nullable, Text, Timestamptz, Uuid as SqlUuid},
};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::{
    access::{
        authorize_group_admission, can_see_group, group_member_ids, group_member_role,
        group_not_found, group_policy, load_group, load_group_by_code, load_group_for_update,
        publish_group_update, require_group_admin, require_group_admin_for_update,
    },
    codes::group_code_from_uuid,
    models::GroupAccessPolicy,
    paging::{GROUP_PAGE_SIZE, invalid_search_query, next_page_offset, validated_page_offset},
    serializers::{
        CreateGroupRequest, GroupCodeInfoRequest, GroupInfoResponse, GroupSearchPage,
        GroupSearchQuery, GroupSearchResult, JoinGroupByCodeRequest, JoinGroupRequest,
        UpdateGroupPolicyRequest, UpdateGroupRequest,
    },
    services::{hash_group_password, verify_group_password},
};
use crate::{
    AppState,
    auth::CurrentUser,
    common::{ApiError, ApiResult},
    rooms::calls::services::{revoke_and_close_sfu_rooms, revoke_sfu_rooms},
    schema::{call_session_members, call_sessions, conversation_members, friendships},
    social::{
        conversations::{
            models::{Conversation, NewConversation},
            services::{
                ConversationKind, ConversationResponse, add_member, conversation_response,
                delete_conversations, group_avatar_url, group_avatar_url_with_revision,
                insert_group, set_group_avatar, update_group as update_group_row,
                user_conversations,
            },
        },
        events::services::SocialResource,
        messages::services::attachment_keys_in_conversations,
        users::services::{
            AvatarQuery, avatar_response, delete_avatar, parse_avatar_upload, store_avatar,
            user_search_pattern, validated_user_search_query,
        },
    },
};

// GET /social/conversations/groups
pub(super) async fn list_groups(
    State(state): State<AppState>,
    user: CurrentUser,
) -> ApiResult<Json<Vec<ConversationResponse>>> {
    let mut conn = state.pool.get().await?;
    let mut conversations = user_conversations(&mut conn, user.id()).await?;
    conversations.retain(|conversation| matches!(conversation.kind, ConversationKind::Group));
    Ok(Json(conversations))
}

// POST /social/conversations/groups
pub(super) async fn create_group(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(request): Json<CreateGroupRequest>,
) -> ApiResult<Json<ConversationResponse>> {
    let user_id = user.id();
    let title = validate_group_title(&request.title)?;
    validate_password_for_policy(request.access_policy, request.password.as_deref())?;
    let member_ids = validate_initial_member_ids(user_id, request.member_ids)?;
    let password_hash = hash_group_password(request.password).await?;
    let group_id = Uuid::new_v4();
    let group_code = group_code_from_uuid(group_id);
    let mut conn = state.pool.get().await?;
    let initial_member_ids = member_ids.clone();
    let access_policy = request.access_policy;
    let conversation = conn
        .transaction(async move |conn| -> ApiResult<Conversation> {
            validate_initial_member_friendships(conn, user_id, &member_ids, access_policy).await?;

            let group = NewConversation {
                id: group_id,
                kind: "group".to_string(),
                creator_id: user_id,
                title: Some(title),
                access_policy: Some(access_policy.as_db_value().to_string()),
                password_hash,
                direct_user_low_id: None,
                direct_user_high_id: None,
                group_code: Some(group_code),
                legacy_group_code: None,
                avatar_key: None,
            };
            Ok(insert_group(conn, group, &member_ids).await?)
        })
        .await?;

    let mut recipients = initial_member_ids;
    recipients.push(user_id);
    state
        .social_events
        .publish(recipients, SocialResource::Conversations);

    Ok(Json(conversation_response(
        &conversation,
        user_id,
        Some("creator".to_string()),
    )?))
}

// GET /social/conversations/groups/{id}/info
pub(super) async fn get_group_info(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(group_id): Path<Uuid>,
) -> ApiResult<Json<GroupInfoResponse>> {
    let mut conn = state.pool.get().await?;
    let group = load_group(&mut conn, group_id).await?;
    Ok(Json(
        group_info_response(&mut conn, group, user.id()).await?,
    ))
}

// POST /social/conversations/groups/code/info
pub(super) async fn get_group_info_by_code(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(request): Json<GroupCodeInfoRequest>,
) -> ApiResult<Json<GroupInfoResponse>> {
    let mut conn = state.pool.get().await?;
    let group = load_group_by_code(&mut conn, &request.group_code).await?;
    Ok(Json(
        group_info_response(&mut conn, group, user.id()).await?,
    ))
}

// GET /social/conversations/groups/search
/// Finds groups the user is not in by name or group code, one page at a time. Open and password groups are found by
/// anyone; friends-only and friends-of-friends groups only by people their friendship rule would let join, the same
/// rule `can_see_group` and joining apply.
pub(super) async fn search_groups(
    State(state): State<AppState>,
    user: CurrentUser,
    Query(request): Query<GroupSearchQuery>,
) -> ApiResult<Json<GroupSearchPage>> {
    let offset = validated_page_offset(request.offset)?;
    // Group codes are shown with a leading #, so a pasted code matches too.
    let query = validated_user_search_query(request.query.trim().trim_start_matches('#'))
        .ok_or_else(invalid_search_query)?;
    let mut conn = state.pool.get().await?;

    let mut groups: Vec<GroupSearchRow> = sql_query(
        "SELECT g.id, g.title, g.group_code, g.access_policy, g.avatar_key, g.updated_at,
                (SELECT COUNT(*) FROM conversation_members AS counted
                 WHERE counted.conversation_id = g.id) AS member_count
         FROM conversations AS g
         WHERE g.kind = 'group'
           AND g.title IS NOT NULL
           AND g.group_code IS NOT NULL
           AND NOT EXISTS (
               SELECT 1 FROM conversation_members AS own
               WHERE own.conversation_id = g.id AND own.user_id = $1
           )
           AND (g.title ILIKE $2 OR g.group_code ILIKE $2 OR g.legacy_group_code ILIKE $2)
           AND CASE g.access_policy
               WHEN 'open' THEN TRUE
               WHEN 'password' THEN TRUE
               WHEN 'friends_of_friends' THEN EXISTS (
                   SELECT 1
                   FROM conversation_members AS member
                   JOIN friendships AS friendship
                     ON friendship.status = 'accepted'
                    AND ((friendship.requester_id = member.user_id AND friendship.addressee_id = $1)
                      OR (friendship.addressee_id = member.user_id AND friendship.requester_id = $1))
                   WHERE member.conversation_id = g.id
               )
               WHEN 'friends_only' THEN NOT EXISTS (
                   SELECT 1
                   FROM conversation_members AS member
                   WHERE member.conversation_id = g.id
                     AND NOT EXISTS (
                         SELECT 1 FROM friendships AS friendship
                         WHERE friendship.status = 'accepted'
                           AND ((friendship.requester_id = member.user_id AND friendship.addressee_id = $1)
                             OR (friendship.addressee_id = member.user_id AND friendship.requester_id = $1))
                     )
               )
               ELSE FALSE
           END
         ORDER BY g.title, g.id
         OFFSET $3
         LIMIT $4",
    )
    .bind::<SqlUuid, _>(user.id())
    .bind::<Text, _>(user_search_pattern(query))
    .bind::<BigInt, _>(offset)
    .bind::<BigInt, _>(GROUP_PAGE_SIZE + 1)
    .load(&mut conn)
    .await?;
    let next_offset = next_page_offset(&mut groups, offset);

    let mut results = Vec::with_capacity(groups.len());
    for group in groups {
        let access_policy = GroupAccessPolicy::from_db_value(&group.access_policy)
            .ok_or_else(|| ApiError::internal("group has an unknown access policy"))?;
        results.push(GroupSearchResult {
            avatar_url: group
                .avatar_key
                .as_ref()
                .map(|_| group_avatar_url_with_revision(group.id, group.updated_at)),
            id: group.id,
            title: group.title,
            group_code: group.group_code,
            access_policy,
            member_count: group.member_count,
        });
    }

    Ok(Json(GroupSearchPage {
        results,
        next_offset,
    }))
}

#[derive(QueryableByName)]
struct GroupSearchRow {
    #[diesel(sql_type = SqlUuid)]
    id: Uuid,
    #[diesel(sql_type = Text)]
    title: String,
    #[diesel(sql_type = Text)]
    group_code: String,
    #[diesel(sql_type = Text)]
    access_policy: String,
    #[diesel(sql_type = Nullable<Text>)]
    avatar_key: Option<String>,
    #[diesel(sql_type = Timestamptz)]
    updated_at: DateTime<Utc>,
    #[diesel(sql_type = BigInt)]
    member_count: i64,
}

// POST /social/conversations/groups/{id}/unlock
/// Checks a password group's password before its info is shown, so a person found by search sees the group only
/// after entering it. Joining still sends the password again.
pub(super) async fn unlock_group_info(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(group_id): Path<Uuid>,
    Json(request): Json<JoinGroupRequest>,
) -> ApiResult<Json<GroupInfoResponse>> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    let group = load_group(&mut conn, group_id).await?;
    if matches!(group_policy(&group)?, GroupAccessPolicy::Password)
        && group_member_role(&mut conn, group_id, user_id)
            .await?
            .is_none()
        && !verify_group_password(group.password_hash.clone(), request.password).await?
    {
        return Err(ApiError::forbidden("Invalid group password"));
    }
    Ok(Json(group_info_response(&mut conn, group, user_id).await?))
}

async fn group_info_response(
    conn: &mut AsyncPgConnection,
    group: Conversation,
    user_id: Uuid,
) -> ApiResult<GroupInfoResponse> {
    let role = group_member_role(conn, group.id, user_id).await?;
    let policy = group_policy(&group)?;

    if !can_see_group(conn, &group, user_id, role.is_some()).await? {
        return Err(group_not_found());
    }

    let member_count = conversation_members::table
        .filter(conversation_members::conversation_id.eq(group.id))
        .count()
        .get_result(conn)
        .await?;
    let avatar_url = group_avatar_url(&group);
    let title = group
        .title
        .ok_or_else(|| ApiError::internal("group is missing a title"))?;
    let group_code = group
        .group_code
        .ok_or_else(|| ApiError::internal("group is missing a code"))?;
    let is_member = role.is_some();

    Ok(GroupInfoResponse {
        id: group.id,
        title,
        group_code,
        avatar_url,
        access_policy: policy,
        member_count,
        is_member,
        role,
        can_join: can_join_group(is_member),
        created_at: group.created_at,
    })
}

// POST /social/conversations/groups/{id}/join
pub(super) async fn join_group(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(group_id): Path<Uuid>,
    Json(request): Json<JoinGroupRequest>,
) -> ApiResult<Json<ConversationResponse>> {
    join_group_impl(&state, user.id(), group_id, request).await
}

// POST /social/conversations/groups/code/join
pub(super) async fn join_group_by_code(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(request): Json<JoinGroupByCodeRequest>,
) -> ApiResult<Json<ConversationResponse>> {
    let mut conn = state.pool.get().await?;
    let group_id = load_group_by_code(&mut conn, &request.group_code).await?.id;
    drop(conn);
    join_group_impl(
        &state,
        user.id(),
        group_id,
        JoinGroupRequest {
            password: request.password,
        },
    )
    .await
}

async fn join_group_impl(
    state: &AppState,
    user_id: Uuid,
    group_id: Uuid,
    request: JoinGroupRequest,
) -> ApiResult<Json<ConversationResponse>> {
    let mut conn = state.pool.get().await?;
    let (group, role) = conn
        .transaction(async move |conn| -> ApiResult<(Conversation, String)> {
            let group = load_group_for_update(conn, group_id).await?;

            if let Some(role) = group_member_role(conn, group_id, user_id).await? {
                return Ok((group, role));
            }
            authorize_group_admission(conn, &group, user_id, request.password).await?;
            add_member(conn, group_id, user_id).await?;

            Ok((group, "member".to_string()))
        })
        .await?;

    publish_group_update(state, &mut conn, group_id, &[]).await;

    Ok(Json(conversation_response(&group, user_id, Some(role))?))
}

// POST /social/conversations/groups/{id}/policy
pub(super) async fn update_group_policy(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(group_id): Path<Uuid>,
    Json(request): Json<UpdateGroupPolicyRequest>,
) -> ApiResult<Json<ConversationResponse>> {
    update_group_impl(
        &state,
        user.id(),
        group_id,
        UpdateGroupRequest {
            title: None,
            access_policy: Some(request.access_policy),
            password: request.password,
        },
    )
    .await
}

// PATCH /social/conversations/groups/{id}
pub(super) async fn update_group(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(group_id): Path<Uuid>,
    Json(request): Json<UpdateGroupRequest>,
) -> ApiResult<Json<ConversationResponse>> {
    update_group_impl(&state, user.id(), group_id, request).await
}

async fn update_group_impl(
    state: &AppState,
    user_id: Uuid,
    group_id: Uuid,
    request: UpdateGroupRequest,
) -> ApiResult<Json<ConversationResponse>> {
    if request.title.is_none() && request.access_policy.is_none() && request.password.is_none() {
        return Err(ApiError::bad_request(
            "At least one group field must be provided",
        ));
    }
    let title = request
        .title
        .as_deref()
        .map(validate_group_title)
        .transpose()?;
    if request.password.is_some() {
        validate_password_for_policy(GroupAccessPolicy::Password, request.password.as_deref())?;
    }
    let mut conn = state.pool.get().await?;
    let group = require_group_admin(&mut conn, group_id, user_id).await?;
    validate_group_update_request(
        group_policy(&group)?,
        request.access_policy,
        request.password.is_some(),
    )?;
    drop(conn);

    let password_hash = hash_group_password(request.password.clone()).await?;
    let requested_policy = request.access_policy;
    let password_supplied = request.password.is_some();
    let mut conn = state.pool.get().await?;
    let (updated, role) = conn
        .transaction(async move |conn| -> ApiResult<(Conversation, String)> {
            let (group, role) = require_group_admin_for_update(conn, group_id, user_id).await?;
            let current_policy = group_policy(&group)?;
            let access_policy =
                validate_group_update_request(current_policy, requested_policy, password_supplied)?;
            let title = title.unwrap_or_else(|| {
                group
                    .title
                    .expect("persisted groups are constrained to have titles")
            });
            let password_hash = if access_policy == GroupAccessPolicy::Password {
                password_hash.or(group.password_hash)
            } else {
                None
            };
            let updated =
                update_group_row(conn, group_id, title, access_policy, password_hash).await?;

            Ok((updated, role))
        })
        .await?;

    publish_group_update(state, &mut conn, group_id, &[]).await;

    Ok(Json(conversation_response(&updated, user_id, Some(role))?))
}

struct DeletedGroup {
    member_ids: Vec<Uuid>,
    call_recipients: Vec<Uuid>,
    sfu_room_ids: Vec<String>,
    avatar_key: Option<String>,
    attachment_keys: Vec<String>,
}

// DELETE /social/conversations/groups/{id}
pub(super) async fn delete_group(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(group_id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    let deleted = conn
        .transaction(async move |conn| -> ApiResult<DeletedGroup> {
            let (group, role) = require_group_admin_for_update(conn, group_id, user_id).await?;
            if !can_delete_group(&role) {
                return Err(ApiError::forbidden("Group admin access is required"));
            }
            let member_ids = group_member_ids(conn, group_id).await?;
            let call_recipients = call_session_members::table
                .inner_join(call_sessions::table)
                .filter(call_sessions::conversation_id.eq(group_id))
                .select(call_session_members::user_id)
                .distinct()
                .load::<Uuid>(conn)
                .await?;
            let sfu_room_ids = call_sessions::table
                .filter(call_sessions::conversation_id.eq(group_id))
                .select(call_sessions::sfu_room_id)
                .load::<String>(conn)
                .await?;
            let attachment_keys = attachment_keys_in_conversations(conn, &[group_id]).await?;
            revoke_sfu_rooms(conn, &sfu_room_ids).await?;
            delete_conversations(conn, &[group_id]).await?;
            Ok(DeletedGroup {
                member_ids,
                call_recipients,
                sfu_room_ids,
                avatar_key: group.avatar_key,
                attachment_keys,
            })
        })
        .await?;

    revoke_and_close_sfu_rooms(&state, &deleted.sfu_room_ids).await;
    state
        .social_events
        .publish(deleted.member_ids, SocialResource::Conversations);
    state
        .social_events
        .publish(deleted.call_recipients, SocialResource::Calls);
    if let Some(avatar_key) = deleted.avatar_key
        && let Err(error) = delete_avatar(state.avatar_storage.as_ref(), &avatar_key).await
    {
        tracing::warn!(%error, %group_id, %avatar_key, "Failed to remove deleted group avatar");
    }
    for attachment_key in deleted.attachment_keys {
        if let Err(error) = state.avatar_storage.delete(&attachment_key).await {
            tracing::warn!(%error, %group_id, %attachment_key, "Failed to remove deleted group attachment");
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

// GET /social/conversations/groups/{id}/avatar
pub(super) async fn get_group_avatar(
    State(state): State<AppState>,
    user: CurrentUser,
    headers: HeaderMap,
    Path(group_id): Path<Uuid>,
    Query(query): Query<AvatarQuery>,
) -> ApiResult<Response> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    let group = load_group(&mut conn, group_id).await?;
    let is_member = group_member_role(&mut conn, group_id, user_id)
        .await?
        .is_some();
    if !can_see_group(&mut conn, &group, user_id, is_member).await? {
        return Err(group_not_found());
    }
    let avatar_key = group
        .avatar_key
        .ok_or_else(|| ApiError::not_found("Avatar not found"))?;
    avatar_response(
        state.avatar_storage.as_ref(),
        &headers,
        &avatar_key,
        query.size,
    )
    .await
}

// DELETE /social/conversations/groups/{id}/avatar
pub(super) async fn remove_group_avatar(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(group_id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    let avatar_key = conn
        .transaction(async move |conn| -> ApiResult<Option<String>> {
            let (group, _) = require_group_admin_for_update(conn, group_id, user_id).await?;
            let Some(avatar_key) = group.avatar_key else {
                return Ok(None);
            };
            set_group_avatar(conn, group_id, None).await?;
            Ok(Some(avatar_key))
        })
        .await?;
    if let Some(avatar_key) = avatar_key {
        if let Err(error) = delete_avatar(state.avatar_storage.as_ref(), &avatar_key).await {
            tracing::warn!(%error, %group_id, %avatar_key, "Failed to remove deleted group avatar");
        }
        publish_group_update(&state, &mut conn, group_id, &[]).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

// POST /social/conversations/groups/{id}/avatar
pub(super) async fn upload_group_avatar(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(group_id): Path<Uuid>,
    multipart: Multipart,
) -> ApiResult<Json<ConversationResponse>> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    require_group_admin(&mut conn, group_id, user_id).await?;
    drop(conn);

    let avatar = parse_avatar_upload(multipart).await?;
    let key = format!(
        "group-avatars/{group_id}/{}.{}",
        Uuid::new_v4(),
        avatar.extension
    );
    store_avatar(
        state.avatar_storage.as_ref(),
        &key,
        &avatar.content_type,
        avatar.bytes,
    )
    .await?;

    let stored_key = key.clone();
    let update_result = match state.pool.get().await {
        Ok(mut conn) => conn
            .transaction(
                async move |conn| -> ApiResult<(Conversation, String, Option<String>)> {
                    let (group, role) =
                        require_group_admin_for_update(conn, group_id, user_id).await?;
                    let previous_avatar_key = group.avatar_key;
                    let updated = set_group_avatar(conn, group_id, Some(&stored_key)).await?;
                    Ok((updated, role, previous_avatar_key))
                },
            )
            .await
            .map(|updated| (conn, updated)),
        Err(error) => Err(error.into()),
    };
    let (mut conn, (updated, role, previous_avatar_key)) = match update_result {
        Ok(updated) => updated,
        Err(error) => {
            if let Err(delete_error) = delete_avatar(state.avatar_storage.as_ref(), &key).await {
                tracing::error!(%delete_error, avatar_key = %key, "Failed to remove orphaned group avatar");
            }
            return Err(error);
        }
    };

    if let Some(previous_key) = previous_avatar_key
        .as_deref()
        .filter(|previous| *previous != key.as_str())
        && let Err(error) = delete_avatar(state.avatar_storage.as_ref(), previous_key).await
    {
        tracing::warn!(%error, avatar_key = %previous_key, "Failed to remove replaced group avatar");
    }
    publish_group_update(&state, &mut conn, group_id, &[]).await;

    Ok(Json(conversation_response(&updated, user_id, Some(role))?))
}

async fn validate_initial_member_friendships(
    conn: &mut AsyncPgConnection,
    creator_id: Uuid,
    member_ids: &[Uuid],
    access_policy: GroupAccessPolicy,
) -> ApiResult<()> {
    let required_pairs = required_initial_friendship_pairs(creator_id, member_ids, access_policy);
    if required_pairs.is_empty() {
        return Ok(());
    }

    let mut participant_ids = member_ids.to_vec();
    participant_ids.push(creator_id);
    let accepted_pairs = friendships::table
        .filter(friendships::status.eq("accepted"))
        .filter(friendships::requester_id.eq_any(&participant_ids))
        .filter(friendships::addressee_id.eq_any(&participant_ids))
        .select((friendships::requester_id, friendships::addressee_id))
        .load::<(Uuid, Uuid)>(conn)
        .await?
        .into_iter()
        .map(|(first, second)| canonical_user_pair(first, second))
        .collect::<HashSet<_>>();

    if required_pairs
        .iter()
        .all(|pair| accepted_pairs.contains(pair))
    {
        return Ok(());
    }

    Err(ApiError::forbidden(
        if access_policy == GroupAccessPolicy::FriendsOnly {
            "Friends-only groups require friendship with every member"
        } else {
            "Initial group members must be accepted friends"
        },
    ))
}

fn required_initial_friendship_pairs(
    creator_id: Uuid,
    member_ids: &[Uuid],
    access_policy: GroupAccessPolicy,
) -> HashSet<(Uuid, Uuid)> {
    let mut pairs = member_ids
        .iter()
        .map(|member_id| canonical_user_pair(creator_id, *member_id))
        .collect::<HashSet<_>>();
    if access_policy == GroupAccessPolicy::FriendsOnly {
        for (index, member_id) in member_ids.iter().enumerate() {
            pairs.extend(
                member_ids[index + 1..]
                    .iter()
                    .map(|other_id| canonical_user_pair(*member_id, *other_id)),
            );
        }
    }
    pairs
}

fn canonical_user_pair(first: Uuid, second: Uuid) -> (Uuid, Uuid) {
    if first < second {
        (first, second)
    } else {
        (second, first)
    }
}

fn validate_initial_member_ids(creator_id: Uuid, member_ids: Vec<Uuid>) -> ApiResult<Vec<Uuid>> {
    if member_ids.len() > 100 {
        return Err(ApiError::bad_request(
            "Groups may include at most 100 initial members",
        ));
    }
    let mut unique_ids = HashSet::with_capacity(member_ids.len());
    for member_id in &member_ids {
        if *member_id == creator_id {
            return Err(ApiError::bad_request(
                "The group creator cannot be an initial member",
            ));
        }
        if !unique_ids.insert(*member_id) {
            return Err(ApiError::bad_request(
                "Initial group members must be unique",
            ));
        }
    }
    Ok(member_ids)
}

fn validate_group_update_request(
    current_policy: GroupAccessPolicy,
    requested_policy: Option<GroupAccessPolicy>,
    password_supplied: bool,
) -> ApiResult<GroupAccessPolicy> {
    let policy = requested_policy.unwrap_or(current_policy);
    if policy == GroupAccessPolicy::Password {
        if current_policy != GroupAccessPolicy::Password && !password_supplied {
            return Err(ApiError::bad_request(
                "Group passwords must contain 8 to 256 characters",
            ));
        }
    } else if password_supplied {
        return Err(ApiError::bad_request(
            "Only password groups may include a password",
        ));
    }
    Ok(policy)
}

fn can_delete_group(role: &str) -> bool {
    matches!(role, "creator" | "admin")
}

fn can_join_group(is_member: bool) -> bool {
    !is_member
}

fn validate_group_title(title: &str) -> ApiResult<String> {
    let title = title.trim();
    if title.is_empty() || title.len() > 128 {
        return Err(ApiError::bad_request(
            "Group title must contain 1 to 128 characters",
        ));
    }
    Ok(title.to_string())
}

fn validate_password_for_policy(
    policy: GroupAccessPolicy,
    password: Option<&str>,
) -> ApiResult<()> {
    match (policy, password) {
        (GroupAccessPolicy::Password, Some(password)) if (8..=256).contains(&password.len()) => {
            Ok(())
        }
        (GroupAccessPolicy::Password, _) => Err(ApiError::bad_request(
            "Group passwords must contain 8 to 256 characters",
        )),
        (_, None) => Ok(()),
        _ => Err(ApiError::bad_request(
            "Only password groups may include a password",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        GroupAccessPolicy, can_delete_group, can_join_group, required_initial_friendship_pairs,
        validate_group_title, validate_group_update_request, validate_initial_member_ids,
        validate_password_for_policy,
    };
    use uuid::Uuid;

    #[test]
    fn validates_initial_group_members() {
        let creator_id = Uuid::new_v4();
        let member_id = Uuid::new_v4();

        assert_eq!(
            validate_initial_member_ids(creator_id, vec![member_id]).unwrap(),
            vec![member_id]
        );
        assert!(validate_initial_member_ids(creator_id, vec![creator_id]).is_err());
        assert!(validate_initial_member_ids(creator_id, vec![member_id, member_id]).is_err());
        assert!(
            validate_initial_member_ids(creator_id, (0..101).map(|_| Uuid::new_v4()).collect())
                .is_err()
        );
    }

    #[test]
    fn friends_only_initial_members_require_every_friendship_pair() {
        let creator_id = Uuid::new_v4();
        let first_member_id = Uuid::new_v4();
        let second_member_id = Uuid::new_v4();
        let member_ids = [first_member_id, second_member_id];

        let friends_only_pairs = required_initial_friendship_pairs(
            creator_id,
            &member_ids,
            GroupAccessPolicy::FriendsOnly,
        );
        assert_eq!(friends_only_pairs.len(), 3);
        assert!(
            friends_only_pairs.contains(&super::canonical_user_pair(creator_id, first_member_id,))
        );
        assert!(
            friends_only_pairs.contains(&super::canonical_user_pair(creator_id, second_member_id,))
        );
        assert!(friends_only_pairs.contains(&super::canonical_user_pair(
            first_member_id,
            second_member_id,
        )));

        for policy in [GroupAccessPolicy::Open, GroupAccessPolicy::Password] {
            let invitation_pairs =
                required_initial_friendship_pairs(creator_id, &member_ids, policy);
            assert_eq!(invitation_pairs.len(), 2);
            assert!(!invitation_pairs.contains(&super::canonical_user_pair(
                first_member_id,
                second_member_id,
            )));
        }
    }

    #[test]
    fn validates_partial_group_updates() {
        assert_eq!(
            validate_group_update_request(GroupAccessPolicy::Open, None, false).unwrap(),
            GroupAccessPolicy::Open
        );
        assert_eq!(
            validate_group_update_request(GroupAccessPolicy::Password, None, false).unwrap(),
            GroupAccessPolicy::Password
        );
        assert_eq!(
            validate_group_update_request(
                GroupAccessPolicy::Password,
                Some(GroupAccessPolicy::Password),
                false
            )
            .unwrap(),
            GroupAccessPolicy::Password
        );
        assert!(
            validate_group_update_request(
                GroupAccessPolicy::Open,
                Some(GroupAccessPolicy::Password),
                false
            )
            .is_err()
        );
        assert!(validate_group_update_request(GroupAccessPolicy::Open, None, true).is_err());
    }

    #[test]
    fn allows_creator_and_admin_to_delete_groups() {
        assert!(can_delete_group("creator"));
        assert!(can_delete_group("admin"));
        assert!(!can_delete_group("member"));
    }

    #[test]
    fn validates_group_titles() {
        assert_eq!(validate_group_title("  Team chat  ").unwrap(), "Team chat");
        assert!(validate_group_title(" ").is_err());
        assert!(validate_group_title(&"a".repeat(129)).is_err());
    }

    #[test]
    fn requires_password_only_for_password_groups() {
        assert!(
            validate_password_for_policy(GroupAccessPolicy::Password, Some("password1")).is_ok()
        );
        assert!(validate_password_for_policy(GroupAccessPolicy::Password, Some("short")).is_err());
        assert!(
            validate_password_for_policy(GroupAccessPolicy::Password, Some(&"a".repeat(257)))
                .is_err()
        );
        assert!(validate_password_for_policy(GroupAccessPolicy::Password, None).is_err());
        assert!(validate_password_for_policy(GroupAccessPolicy::Open, Some("password1")).is_err());
        assert!(validate_password_for_policy(GroupAccessPolicy::FriendsOnly, None).is_ok());
    }

    #[test]
    fn only_non_members_can_join_a_group() {
        assert!(can_join_group(false));
        assert!(!can_join_group(true));
    }
}
