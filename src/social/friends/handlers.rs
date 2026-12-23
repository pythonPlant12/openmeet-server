use std::collections::HashMap;

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use diesel::{
    prelude::*,
    result::{DatabaseErrorKind, Error as DieselError},
};
use diesel_async::{AsyncConnection, RunQueryDsl};
use serde_json::json;
use uuid::Uuid;

use super::{
    models::{Friendship, NewFriendship},
    serializers::{
        CreateFriendRequest, FriendRequestItem, FriendSummary, FriendsResponse,
        OutgoingFriendRequest,
    },
    services::{FRIENDSHIP_ACCEPTED, FRIENDSHIP_PENDING},
};
use crate::{
    AppState,
    auth::{
        CurrentUser,
        models::{DELETED_USER_ID, User},
    },
    common::{ApiError, ApiResult},
    schema::{friendships, user_presence, users},
    social::{
        events::services::SocialResource,
        notifications::services::{create_notification, delete_unread_notifications},
        presence::{
            models::UserPresence,
            services::{Relationship, visible_presence},
        },
        users::services::{UserStatus, user_avatar_url},
    },
};

/// The notification a friend request sends. It is deleted again when the request is withdrawn or
/// declined before it was read.
const FRIEND_REQUEST_NOTIFICATION: &str = "friendRequest";
const FRIEND_REMOVED_NOTIFICATION: &str = "friendRemoved";

// GET /social/friends
pub(super) async fn list_friends(
    State(state): State<AppState>,
    user: CurrentUser,
) -> ApiResult<Json<FriendsResponse>> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;

    let relationships: Vec<Friendship> = friendships::table
        .filter(
            friendships::requester_id
                .eq(user_id)
                .or(friendships::addressee_id.eq(user_id)),
        )
        .order(friendships::updated_at.desc())
        .select(Friendship::as_select())
        .load(&mut conn)
        .await?;

    let related_ids: Vec<Uuid> = relationships
        .iter()
        .map(|relationship| other_user(relationship, user_id))
        .collect();

    let related_users: Vec<User> = users::table
        .filter(users::id.eq_any(&related_ids))
        .select(User::as_select())
        .load(&mut conn)
        .await?;

    let presence: Vec<UserPresence> = user_presence::table
        .filter(user_presence::user_id.eq_any(&related_ids))
        .select(UserPresence::as_select())
        .load(&mut conn)
        .await?;
    let last_seen_by_user: HashMap<Uuid, DateTime<Utc>> = presence
        .into_iter()
        .map(|entry| (entry.user_id, entry.last_seen_at))
        .collect();
    let users_by_id: HashMap<Uuid, (FriendSummary, Option<UserStatus>)> = related_users
        .into_iter()
        .map(|user| {
            let status = UserStatus::from_db_value(&user.status);
            (user.id, (friend_summary(user), status))
        })
        .collect();

    let mut friends = Vec::new();
    let mut incoming_requests = Vec::new();
    let mut outgoing_requests = Vec::new();
    for relationship in relationships {
        let related_id = other_user(&relationship, user_id);
        let Some((mut user, status)) = users_by_id.get(&related_id).cloned() else {
            continue;
        };
        user.friendship_id = Some(relationship.id);

        if relationship.status == FRIENDSHIP_ACCEPTED {
            if let Some(presence) = status.and_then(|status| {
                visible_presence(
                    related_id,
                    status,
                    last_seen_by_user.get(&related_id).copied(),
                    Relationship::FRIEND,
                )
            }) {
                user.status = Some(presence.status);
                user.is_online = presence.is_online;
            }
            friends.push(user);
        } else if relationship.addressee_id == user_id {
            if let Some(presence) = status.and_then(|status| {
                visible_presence(
                    related_id,
                    status,
                    last_seen_by_user.get(&related_id).copied(),
                    Relationship::INCOMING_FRIEND_REQUEST,
                )
            }) {
                user.status = Some(presence.status);
                user.is_online = presence.is_online;
            }
            incoming_requests.push(FriendRequestItem {
                id: relationship.id,
                user,
                created_at: relationship.created_at,
            });
        } else {
            outgoing_requests.push(OutgoingFriendRequest {
                id: relationship.id,
                user_id: related_id,
                created_at: relationship.created_at,
            });
        }
    }

    Ok(Json(FriendsResponse {
        friends,
        incoming_requests,
        outgoing_requests,
    }))
}

// POST /social/friends
pub(super) async fn create_friend_request(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(request): Json<CreateFriendRequest>,
) -> ApiResult<StatusCode> {
    let user_id = user.id();
    let email = request
        .email
        .as_deref()
        .map(str::trim)
        .filter(|email| !email.is_empty());
    let target_query = users::table
        .filter(users::id.ne(DELETED_USER_ID))
        .select(User::as_select())
        .into_boxed();
    let target_query = match (request.user_id, email) {
        (Some(target_id), _) => target_query.filter(users::id.eq(target_id)),
        (None, Some(email)) => target_query.filter(users::email.eq(email)),
        (None, None) => return Err(ApiError::bad_request("Email or user ID is required")),
    };

    let mut conn = state.pool.get().await?;
    // Unknown targets get the same response as a sent request, so accounts cannot be probed.
    let target: Option<User> = target_query.first(&mut conn).await.optional()?;

    let Some(target) = target.filter(|target| target.id != user_id) else {
        return Ok(StatusCode::NO_CONTENT);
    };

    let existing: Option<Friendship> = friendships::table
        .filter(
            friendships::requester_id
                .eq(user_id)
                .and(friendships::addressee_id.eq(target.id))
                .or(friendships::requester_id
                    .eq(target.id)
                    .and(friendships::addressee_id.eq(user_id))),
        )
        .select(Friendship::as_select())
        .first(&mut conn)
        .await
        .optional()?;
    if let Some(existing) = existing {
        let message = if existing.status == FRIENDSHIP_ACCEPTED {
            "Already friends"
        } else {
            "Friend request already pending"
        };
        return Err(ApiError::conflict(message));
    }

    conn.transaction(async move |conn| {
        let friendship: Friendship = diesel::insert_into(friendships::table)
            .values(NewFriendship {
                requester_id: user_id,
                addressee_id: target.id,
            })
            .returning(Friendship::as_returning())
            .get_result(conn)
            .await?;
        create_notification(
            conn,
            target.id,
            user_id,
            FRIEND_REQUEST_NOTIFICATION,
            json!({ "friendshipId": friendship.id }),
        )
        .await
    })
    .await
    .map_err(|error| match error {
        // Both users sent a request at the same time.
        DieselError::DatabaseError(DatabaseErrorKind::UniqueViolation, _) => {
            ApiError::conflict("Friend request already pending")
        }
        DieselError::DatabaseError(DatabaseErrorKind::CheckViolation, _) => {
            ApiError::bad_request("Invalid friend request")
        }
        error => error.into(),
    })?;

    state
        .social_events
        .publish([target.id], SocialResource::Notifications);
    state
        .social_events
        .publish([user_id, target.id], SocialResource::Friends);
    Ok(StatusCode::NO_CONTENT)
}

// POST /social/friends/{id}/accept
pub(super) async fn accept_friend_request(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(friendship_id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let mut conn = state.pool.get().await?;
    let friendship: Friendship = diesel::update(
        friendships::table
            .filter(friendships::id.eq(friendship_id))
            .filter(friendships::addressee_id.eq(user.id()))
            .filter(friendships::status.eq(FRIENDSHIP_PENDING)),
    )
    .set((
        friendships::status.eq(FRIENDSHIP_ACCEPTED),
        friendships::updated_at.eq(Utc::now()),
    ))
    .returning(Friendship::as_returning())
    .get_result(&mut conn)
    .await
    .map_err(ApiError::when_not_found("Friend request not found"))?;
    state.social_events.publish(
        [friendship.requester_id, friendship.addressee_id],
        SocialResource::Friends,
    );
    Ok(StatusCode::NO_CONTENT)
}

// DELETE /social/friends/{id}: removes a friend, or withdraws or declines a friend request.
pub(super) async fn delete_friendship(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(friendship_id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let user_id = user.id();
    let mut conn = state.pool.get().await?;
    let friendship: Friendship = conn
        .transaction(async move |conn| {
            let friendship: Friendship = diesel::delete(
                friendships::table
                    .filter(friendships::id.eq(friendship_id))
                    .filter(
                        friendships::requester_id
                            .eq(user_id)
                            .or(friendships::addressee_id.eq(user_id)),
                    ),
            )
            .returning(Friendship::as_returning())
            .get_result(conn)
            .await?;
            if friendship.status == FRIENDSHIP_ACCEPTED {
                create_notification(
                    conn,
                    other_user(&friendship, user_id),
                    user_id,
                    FRIEND_REMOVED_NOTIFICATION,
                    json!({ "friendshipId": friendship.id }),
                )
                .await?;
            } else {
                delete_unread_notifications(
                    conn,
                    friendship.addressee_id,
                    friendship.requester_id,
                    FRIEND_REQUEST_NOTIFICATION,
                )
                .await?;
            }
            Ok(friendship)
        })
        .await
        .map_err(ApiError::when_not_found("Friendship not found"))?;

    tracing::debug!(friendship_id = %friendship.id, user_id = %user_id, "Friendship removed");
    state.social_events.publish(
        [friendship.requester_id, friendship.addressee_id],
        SocialResource::Friends,
    );
    if friendship.status == FRIENDSHIP_ACCEPTED {
        state.social_events.publish(
            [other_user(&friendship, user_id)],
            SocialResource::Notifications,
        );
    }
    Ok(StatusCode::NO_CONTENT)
}

/// The user on the other side of the friendship from `user_id`.
fn other_user(friendship: &Friendship, user_id: Uuid) -> Uuid {
    if friendship.requester_id == user_id {
        friendship.addressee_id
    } else {
        friendship.requester_id
    }
}

/// The user as a friend list entry. Presence and the friendship ID are filled in by the caller.
fn friend_summary(user: User) -> FriendSummary {
    FriendSummary {
        avatar_url: user
            .avatar_key
            .as_ref()
            .map(|key| user_avatar_url(user.id, key)),
        id: user.id,
        name: user.name,
        nickname: user.nickname,
        email: user.email,
        is_online: false,
        status: None,
        friendship_id: None,
    }
}
