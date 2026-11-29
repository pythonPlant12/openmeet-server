use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use diesel::{
    deserialize::QueryableByName,
    prelude::*,
    sql_query,
    sql_types::{BigInt, Text, Uuid as SqlUuid},
};
use diesel_async::{AsyncConnection, RunQueryDsl};
use uuid::Uuid;

use super::serializers::{
    AddConversationMemberRequest, GroupCandidate, GroupCandidatesPage, GroupCandidatesQuery,
    GroupMemberResponse, GroupMembersPage, PageQuery, UpdateConversationMemberRoleRequest,
};
use crate::{
    AppState,
    auth::CurrentUser,
    common::{ApiError, ApiResult},
    rooms::calls::services::{disconnect_user_from_sfu_rooms, revoke_group_call_memberships},
    schema::{conversation_members, users},
    social::{
        conversations::{
            models::Conversation,
            services::{
                ConversationResponse, add_member, conversation_response, pass_group_ownership,
                remove_member, set_member_role,
            },
        },
        events::services::SocialResource,
        groups::{
            access::{
                authorize_admin_addition, group_member_role, group_not_found, group_policy,
                load_group, load_group_for_update, publish_group_update, require_group_admin,
                require_group_admin_for_update,
            },
            paging::{
                GROUP_PAGE_SIZE, invalid_search_query, next_page_offset, validated_page_offset,
            },
        },
        presence::services::visible_group_member_presence,
        users::{
            models::UserStatus,
            services::{
                ensure_user_exists, user_avatar_url, user_search_pattern,
                validated_user_search_query,
            },
        },
    },
};

// GET /social/conversations/groups/{id}/members
pub(super) async fn list_group_members(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(group_id): Path<Uuid>,
    Query(page): Query<PageQuery>,
) -> ApiResult<Json<GroupMembersPage>> {
    let user_id = user.id();
    let offset = validated_page_offset(page.offset)?;
    let mut conn = state.pool.get().await?;
    load_group(&mut conn, group_id).await?;

    if group_member_role(&mut conn, group_id, user_id)
        .await?
        .is_none()
    {
        return Err(group_not_found());
    }

    let mut members: Vec<(
        Uuid,
        String,
        String,
        Option<String>,
        String,
        String,
        DateTime<Utc>,
    )> = conversation_members::table
        .inner_join(users::table.on(users::id.eq(conversation_members::user_id)))
        .filter(conversation_members::conversation_id.eq(group_id))
        .order((conversation_members::joined_at.asc(), users::id.asc()))
        .select((
            users::id,
            users::name,
            users::nickname,
            users::avatar_key,
            users::status,
            conversation_members::role,
            conversation_members::joined_at,
        ))
        .offset(offset)
        .limit(GROUP_PAGE_SIZE + 1)
        .load(&mut conn)
        .await?;
    let next_offset = next_page_offset(&mut members, offset);
    let member_statuses = members
        .iter()
        .filter_map(|member| UserStatus::from_db_value(&member.4).map(|status| (member.0, status)))
        .collect::<Vec<_>>();
    let presence_by_member =
        visible_group_member_presence(&mut conn, user_id, &member_statuses).await?;

    Ok(Json(GroupMembersPage {
        members: members
            .into_iter()
            .map(
                |(id, name, nickname, avatar_key, _, role, joined_at)| GroupMemberResponse {
                    id,
                    name,
                    nickname,
                    avatar_url: avatar_key.map(|key| user_avatar_url(id, &key)),
                    is_online: presence_by_member
                        .get(&id)
                        .is_some_and(|presence| presence.is_online),
                    status: presence_by_member.get(&id).map(|presence| presence.status),
                    role,
                    joined_at,
                },
            )
            .collect(),
        next_offset,
    }))
}

// GET /social/conversations/groups/{id}/candidates
/// Lists people an admin may add to the group, filtered by the group's access policy.
pub(super) async fn list_group_candidates(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(group_id): Path<Uuid>,
    Query(request): Query<GroupCandidatesQuery>,
) -> ApiResult<Json<GroupCandidatesPage>> {
    let user_id = user.id();
    let offset = validated_page_offset(request.offset)?;
    let query = validated_user_search_query(&request.query).ok_or_else(invalid_search_query)?;
    let mut conn = state.pool.get().await?;
    let group = require_group_admin(&mut conn, group_id, user_id).await?;
    let policy = group_policy(&group)?;

    let mut candidates: Vec<GroupCandidateRow> = sql_query(
        "SELECT candidate.id, candidate.name, candidate.nickname
         FROM users AS candidate
         WHERE candidate.id <> $1
           AND NOT EXISTS (
               SELECT 1 FROM conversation_members AS member
               WHERE member.conversation_id = $2 AND member.user_id = candidate.id
           )
           AND (candidate.name ILIKE $3 OR candidate.email ILIKE $3 OR candidate.nickname ILIKE $3)
           AND CASE $4
               WHEN 'friends_of_friends' THEN EXISTS (
                   SELECT 1
                   FROM conversation_members AS member
                   JOIN friendships AS friendship
                     ON friendship.status = 'accepted'
                    AND ((friendship.requester_id = member.user_id AND friendship.addressee_id = candidate.id)
                      OR (friendship.addressee_id = member.user_id AND friendship.requester_id = candidate.id))
                   WHERE member.conversation_id = $2
               )
               WHEN 'friends_only' THEN NOT EXISTS (
                   SELECT 1
                   FROM conversation_members AS member
                   WHERE member.conversation_id = $2
                     AND NOT EXISTS (
                         SELECT 1 FROM friendships AS friendship
                         WHERE friendship.status = 'accepted'
                           AND ((friendship.requester_id = member.user_id AND friendship.addressee_id = candidate.id)
                             OR (friendship.addressee_id = member.user_id AND friendship.requester_id = candidate.id))
                     )
               )
               ELSE TRUE
           END
         ORDER BY candidate.name, candidate.email, candidate.id
         OFFSET $5
         LIMIT $6",
    )
    .bind::<SqlUuid, _>(user_id)
    .bind::<SqlUuid, _>(group_id)
    .bind::<Text, _>(user_search_pattern(query))
    .bind::<Text, _>(policy.as_db_value())
    .bind::<BigInt, _>(offset)
    .bind::<BigInt, _>(GROUP_PAGE_SIZE + 1)
    .load(&mut conn)
    .await?;
    let next_offset = next_page_offset(&mut candidates, offset);

    Ok(Json(GroupCandidatesPage {
        results: candidates
            .into_iter()
            .map(|candidate| GroupCandidate {
                id: candidate.id,
                name: candidate.name,
                nickname: candidate.nickname,
            })
            .collect(),
        next_offset,
    }))
}

#[derive(QueryableByName)]
struct GroupCandidateRow {
    #[diesel(sql_type = SqlUuid)]
    id: Uuid,
    #[diesel(sql_type = Text)]
    name: String,
    #[diesel(sql_type = Text)]
    nickname: String,
}

// POST /social/conversations/groups/{id}/members
pub(super) async fn add_group_member(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(group_id): Path<Uuid>,
    Json(request): Json<AddConversationMemberRequest>,
) -> ApiResult<Json<ConversationResponse>> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    let (group, role) = conn
        .transaction(async move |conn| -> ApiResult<(Conversation, String)> {
            let (group, role) = require_group_admin_for_update(conn, group_id, user_id).await?;
            ensure_user_exists(conn, request.user_id).await?;

            if group_member_role(conn, group_id, request.user_id)
                .await?
                .is_none()
            {
                authorize_admin_addition(conn, &group, request.user_id).await?;
                add_member(conn, group_id, request.user_id).await?;
            }

            Ok((group, role))
        })
        .await?;

    publish_group_update(&state, &mut conn, group_id, &[]).await;

    Ok(Json(conversation_response(&group, user_id, Some(role))?))
}

// DELETE /social/conversations/groups/{id}/members/{user_id}
pub(super) async fn remove_group_member(
    State(state): State<AppState>,
    user: CurrentUser,
    Path((group_id, member_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<StatusCode> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    let room_ids = conn
        .transaction(async move |conn| -> ApiResult<Vec<String>> {
            let (group, _) = require_group_admin_for_update(conn, group_id, user_id).await?;
            if member_id == group.creator_id {
                return Err(ApiError::forbidden("The group creator cannot be removed"));
            }
            if !remove_member(conn, group_id, member_id).await? {
                return Err(ApiError::not_found("Group member not found"));
            }
            Ok(revoke_group_call_memberships(conn, group_id, member_id).await?)
        })
        .await?;
    publish_group_update(&state, &mut conn, group_id, &[member_id]).await;
    state
        .social_events
        .publish([member_id], SocialResource::Calls);
    disconnect_user_from_sfu_rooms(&state, &room_ids, member_id).await;
    Ok(StatusCode::NO_CONTENT)
}

// POST /social/conversations/groups/{id}/leave
pub(super) async fn leave_group(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(group_id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    let room_ids = conn
        .transaction(async move |conn| -> ApiResult<Vec<String>> {
            let group = load_group_for_update(conn, group_id).await?;
            // The owner can leave too: the group passes to the next person in line.
            if group.creator_id == user_id
                && pass_group_ownership(conn, group_id, user_id)
                    .await?
                    .is_none()
            {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    "You are the only member. Remove the group instead.",
                ));
            }
            if !remove_member(conn, group_id, user_id).await? {
                return Err(ApiError::not_found("Group membership not found"));
            }
            Ok(revoke_group_call_memberships(conn, group_id, user_id).await?)
        })
        .await?;
    publish_group_update(&state, &mut conn, group_id, &[user_id]).await;
    state
        .social_events
        .publish([user_id], SocialResource::Calls);
    disconnect_user_from_sfu_rooms(&state, &room_ids, user_id).await;
    Ok(StatusCode::NO_CONTENT)
}

/// What is left to clean up outside the database once a group is deleted.
// POST /social/conversations/groups/{id}/members/{user_id}/role
pub(super) async fn update_group_member_role(
    State(state): State<AppState>,
    user: CurrentUser,
    Path((group_id, member_id)): Path<(Uuid, Uuid)>,
    Json(request): Json<UpdateConversationMemberRoleRequest>,
) -> ApiResult<StatusCode> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    conn.transaction(async move |conn| -> ApiResult<()> {
        let group = load_group_for_update(conn, group_id).await?;
        if group.creator_id != user_id {
            return Err(ApiError::forbidden(
                "Only the group creator can change admin roles",
            ));
        }
        if member_id == group.creator_id {
            return Err(ApiError::bad_request(
                "The group creator role cannot be changed",
            ));
        }
        if !set_member_role(conn, group_id, member_id, request.role.as_db_value()).await? {
            return Err(ApiError::not_found("Group member not found"));
        }
        Ok(())
    })
    .await?;
    publish_group_update(&state, &mut conn, group_id, &[]).await;
    Ok(StatusCode::NO_CONTENT)
}
