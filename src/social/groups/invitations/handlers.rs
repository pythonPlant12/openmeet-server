use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use chrono::Utc;
use diesel::prelude::*;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use serde_json::json;
use uuid::Uuid;

use super::{
    models::{GroupInvitation, NewGroupInvitation},
    serializers::{
        AcceptGroupInvitationRequest, CreateGroupInvitationRequest, GroupInvitationResponse,
    },
};
use crate::{
    AppState,
    auth::CurrentUser,
    common::{ApiError, ApiResult},
    schema::{conversations, group_invitations, users},
    social::{
        conversations::{
            models::Conversation,
            services::{ConversationResponse, add_member, conversation_response, group_avatar_url},
        },
        events::services::SocialResource,
        groups::{
            access::{
                authorize_group_admission, group_member_role, group_policy, load_group_for_update,
                publish_group_update, require_group_admin_for_update,
            },
            models::GroupAccessPolicy,
        },
        notifications::services::create_notification,
        users::services::ensure_user_exists,
    },
};

const PENDING: &str = "pending";

// POST /social/conversations/groups/{id}/invitations
pub(super) async fn create_group_invitation(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(group_id): Path<Uuid>,
    Json(request): Json<CreateGroupInvitationRequest>,
) -> ApiResult<StatusCode> {
    let user_id = user.id();
    let invitee_id = request.user_id;
    if invitee_id == user_id {
        return Err(ApiError::bad_request("You cannot invite yourself"));
    }

    let mut conn = state.pool.get().await?;
    let notified = conn
        .transaction(async move |conn| -> ApiResult<bool> {
            // Locking the group row serializes invitations, so the pending check below is safe.
            let (group, _) = require_group_admin_for_update(conn, group_id, user_id).await?;
            if group_policy(&group)? != GroupAccessPolicy::Password {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    "Only password-protected groups use invitations",
                ));
            }
            ensure_user_exists(conn, invitee_id).await?;
            if group_member_role(conn, group_id, invitee_id)
                .await?
                .is_some()
            {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    "That person is already a member",
                ));
            }
            if pending_invitation_exists(conn, group_id, invitee_id).await? {
                return Ok(false);
            }

            let invitation_id: Uuid = diesel::insert_into(group_invitations::table)
                .values(NewGroupInvitation {
                    conversation_id: group_id,
                    inviter_id: user_id,
                    invitee_id,
                })
                .returning(group_invitations::id)
                .get_result(conn)
                .await?;
            create_notification(
                conn,
                invitee_id,
                user_id,
                "groupInvitation",
                json!({
                    "invitationId": invitation_id,
                    "groupId": group_id,
                    "groupTitle": group.title,
                }),
            )
            .await?;
            Ok(true)
        })
        .await?;

    if notified {
        state
            .social_events
            .publish([invitee_id], SocialResource::Notifications);
    }
    Ok(StatusCode::NO_CONTENT)
}

// GET /social/conversations/groups/invitations
pub(super) async fn list_group_invitations(
    State(state): State<AppState>,
    user: CurrentUser,
) -> ApiResult<Json<Vec<GroupInvitationResponse>>> {
    let mut conn = state.pool.get().await?;
    let invitations: Vec<(GroupInvitation, Conversation, String)> = group_invitations::table
        .inner_join(conversations::table)
        .inner_join(users::table.on(users::id.eq(group_invitations::inviter_id)))
        .filter(group_invitations::invitee_id.eq(user.id()))
        .filter(group_invitations::status.eq(PENDING))
        .order(group_invitations::created_at.desc())
        .limit(100)
        .select((
            GroupInvitation::as_select(),
            Conversation::as_select(),
            users::name,
        ))
        .load(&mut conn)
        .await?;

    invitations
        .into_iter()
        .map(|(invitation, group, inviter_name)| {
            let group_avatar_url = group_avatar_url(&group);
            Ok(GroupInvitationResponse {
                id: invitation.id,
                group_id: group.id,
                access_policy: group_policy(&group)?,
                group_title: group
                    .title
                    .ok_or_else(|| ApiError::internal("group is missing a title"))?,
                group_avatar_url,
                inviter_id: invitation.inviter_id,
                inviter_name,
                created_at: invitation.created_at,
            })
        })
        .collect::<ApiResult<Vec<_>>>()
        .map(Json)
}

// POST /social/conversations/groups/invitations/{id}/accept
pub(super) async fn accept_group_invitation(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(invitation_id): Path<Uuid>,
    Json(request): Json<AcceptGroupInvitationRequest>,
) -> ApiResult<Json<ConversationResponse>> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    let (group, role) = conn
        .transaction(async move |conn| -> ApiResult<(Conversation, String)> {
            let invitation =
                load_pending_invitation_for_update(conn, invitation_id, user_id).await?;
            let group = load_group_for_update(conn, invitation.conversation_id).await?;
            let role = match group_member_role(conn, group.id, user_id).await? {
                Some(role) => role,
                None => {
                    // Admission rules apply at join time: a wrong password keeps the invitation pending.
                    authorize_group_admission(conn, &group, user_id, request.password).await?;
                    add_member(conn, group.id, user_id).await?;
                    "member".to_string()
                }
            };
            resolve_invitation(conn, invitation.id, "accepted").await?;
            Ok((group, role))
        })
        .await?;

    publish_group_update(&state, &mut conn, group.id, &[]).await;

    Ok(Json(conversation_response(&group, user_id, Some(role))?))
}

// POST /social/conversations/groups/invitations/{id}/decline
pub(super) async fn decline_group_invitation(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(invitation_id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let mut conn = state.pool.get().await?;
    let updated = diesel::update(
        group_invitations::table
            .filter(group_invitations::id.eq(invitation_id))
            .filter(group_invitations::invitee_id.eq(user.id()))
            .filter(group_invitations::status.eq(PENDING)),
    )
    .set((
        group_invitations::status.eq("declined"),
        group_invitations::responded_at.eq(Utc::now()),
    ))
    .execute(&mut conn)
    .await?;

    if updated == 0 {
        return Err(invitation_not_found());
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn pending_invitation_exists(
    conn: &mut AsyncPgConnection,
    group_id: Uuid,
    invitee_id: Uuid,
) -> QueryResult<bool> {
    diesel::select(diesel::dsl::exists(
        group_invitations::table
            .filter(group_invitations::conversation_id.eq(group_id))
            .filter(group_invitations::invitee_id.eq(invitee_id))
            .filter(group_invitations::status.eq(PENDING)),
    ))
    .get_result(conn)
    .await
}

async fn load_pending_invitation_for_update(
    conn: &mut AsyncPgConnection,
    invitation_id: Uuid,
    invitee_id: Uuid,
) -> ApiResult<GroupInvitation> {
    group_invitations::table
        .filter(group_invitations::id.eq(invitation_id))
        .filter(group_invitations::invitee_id.eq(invitee_id))
        .filter(group_invitations::status.eq(PENDING))
        .select(GroupInvitation::as_select())
        .for_update()
        .first(conn)
        .await
        .optional()?
        .ok_or_else(invitation_not_found)
}

async fn resolve_invitation(
    conn: &mut AsyncPgConnection,
    invitation_id: Uuid,
    status: &str,
) -> QueryResult<()> {
    diesel::update(group_invitations::table.find(invitation_id))
        .set((
            group_invitations::status.eq(status),
            group_invitations::responded_at.eq(Utc::now()),
        ))
        .execute(conn)
        .await
        .map(|_| ())
}

fn invitation_not_found() -> ApiError {
    ApiError::not_found("Invitation not found")
}
