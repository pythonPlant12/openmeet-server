//! Who may see, join, and run a group: loading a group, members' roles, admin checks, and the admission
//! rules of each access policy. Groups and their invitations both apply them.

use axum::http::StatusCode;
use diesel::{dsl::exists, prelude::*};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::{
    codes::normalize_group_code, models::GroupAccessPolicy, services::verify_group_password,
};
use crate::{
    AppState,
    common::{ApiError, ApiResult},
    schema::{conversation_members, conversations, friendships},
    social::{
        conversations::models::Conversation, events::services::SocialResource,
        friends::services::are_friends,
    },
};

pub(super) fn group_not_found() -> ApiError {
    ApiError::not_found("Group not found")
}

fn group_admin_required() -> ApiError {
    ApiError::forbidden("Group admin access is required")
}

fn not_found_as_group(error: diesel::result::Error) -> ApiError {
    match error {
        diesel::result::Error::NotFound => group_not_found(),
        error => error.into(),
    }
}

pub(super) async fn load_group(
    conn: &mut AsyncPgConnection,
    group_id: Uuid,
) -> ApiResult<Conversation> {
    conversations::table
        .find(group_id)
        .filter(conversations::kind.eq("group"))
        .select(Conversation::as_select())
        .first(conn)
        .await
        .map_err(not_found_as_group)
}

/// The group with a current or legacy code. Fails with 404 for a code that cannot be one.
pub(super) async fn load_group_by_code(
    conn: &mut AsyncPgConnection,
    code: &str,
) -> ApiResult<Conversation> {
    let Some(code) = normalize_group_code(code) else {
        return Err(group_not_found());
    };
    conversations::table
        .filter(conversations::kind.eq("group"))
        .filter(
            conversations::group_code
                .eq(&code)
                .or(conversations::legacy_group_code.eq(&code)),
        )
        .select(Conversation::as_select())
        .first(conn)
        .await
        .map_err(not_found_as_group)
}

/// The group with its row locked until the transaction ends, which serializes changes to its members.
pub(super) async fn load_group_for_update(
    conn: &mut AsyncPgConnection,
    group_id: Uuid,
) -> ApiResult<Conversation> {
    conversations::table
        .find(group_id)
        .filter(conversations::kind.eq("group"))
        .for_update()
        .select(Conversation::as_select())
        .first(conn)
        .await
        .map_err(not_found_as_group)
}

/// The group, when the user is its creator or an admin. Fails with 403 otherwise.
pub(super) async fn require_group_admin(
    conn: &mut AsyncPgConnection,
    group_id: Uuid,
    user_id: Uuid,
) -> ApiResult<Conversation> {
    let group = load_group(conn, group_id).await?;
    let role = group_member_role(conn, group_id, user_id).await?;
    if !matches!(role.as_deref(), Some("creator" | "admin")) {
        return Err(group_admin_required());
    }
    Ok(group)
}

/// The locked group and the user's role, when the user is its creator or an admin. Fails with 403
/// otherwise.
pub(super) async fn require_group_admin_for_update(
    conn: &mut AsyncPgConnection,
    group_id: Uuid,
    user_id: Uuid,
) -> ApiResult<(Conversation, String)> {
    let group = load_group_for_update(conn, group_id).await?;
    let Some(role) = group_member_role(conn, group_id, user_id).await? else {
        return Err(group_admin_required());
    };
    if !matches!(role.as_str(), "creator" | "admin") {
        return Err(group_admin_required());
    }
    Ok((group, role))
}

/// The user's role in the group, or `None` when they are not a member.
pub(super) async fn group_member_role(
    conn: &mut AsyncPgConnection,
    group_id: Uuid,
    user_id: Uuid,
) -> QueryResult<Option<String>> {
    conversation_members::table
        .filter(conversation_members::conversation_id.eq(group_id))
        .filter(conversation_members::user_id.eq(user_id))
        .select(conversation_members::role)
        .first(conn)
        .await
        .optional()
}

pub(super) fn group_policy(group: &Conversation) -> ApiResult<GroupAccessPolicy> {
    group
        .access_policy
        .as_deref()
        .and_then(GroupAccessPolicy::from_db_value)
        .ok_or_else(|| ApiError::internal("invalid group access policy"))
}

/// Whether the user may see a group's info and avatar: members always, anyone for open and password groups, and for
/// friends-only and friends-of-friends groups only the people their friendship rule would let join.
pub(super) async fn can_see_group(
    conn: &mut AsyncPgConnection,
    group: &Conversation,
    user_id: Uuid,
    is_member: bool,
) -> ApiResult<bool> {
    let policy = group_policy(group)?;
    if can_view_group_info(policy, is_member) {
        return Ok(true);
    }
    Ok(match policy {
        GroupAccessPolicy::FriendsOnly => {
            is_friends_with_every_member(conn, group.id, user_id).await?
        }
        GroupAccessPolicy::FriendsOfFriends => {
            is_friends_with_any_member(conn, group.id, user_id).await?
        }
        GroupAccessPolicy::Open | GroupAccessPolicy::Password => false,
    })
}

fn can_view_group_info(policy: GroupAccessPolicy, is_member: bool) -> bool {
    is_member
        || matches!(
            policy,
            GroupAccessPolicy::Open | GroupAccessPolicy::Password
        )
}

/// Checks that the candidate may join the group by themselves: anyone joins an open group, the password
/// admits to a password group, and the friendship rule decides for the other policies.
pub(super) async fn authorize_group_admission(
    conn: &mut AsyncPgConnection,
    group: &Conversation,
    candidate_id: Uuid,
    password: Option<String>,
) -> ApiResult<()> {
    let policy = group_policy(group)?;
    match policy {
        GroupAccessPolicy::Open => Ok(()),
        GroupAccessPolicy::Password => {
            if verify_group_password(group.password_hash.clone(), password).await? {
                Ok(())
            } else {
                Err(ApiError::forbidden("Invalid group password"))
            }
        }
        GroupAccessPolicy::FriendsOnly | GroupAccessPolicy::FriendsOfFriends => {
            authorize_friendship_policy(conn, group, policy, candidate_id).await
        }
    }
}

/// Checks that an admin may add the candidate. Password groups take new members only by invitation.
pub(super) async fn authorize_admin_addition(
    conn: &mut AsyncPgConnection,
    group: &Conversation,
    candidate_id: Uuid,
) -> ApiResult<()> {
    match group_policy(group)? {
        GroupAccessPolicy::Open => Ok(()),
        GroupAccessPolicy::Password => Err(ApiError::new(
            StatusCode::CONFLICT,
            "Password-protected groups require an invitation",
        )),
        policy => authorize_friendship_policy(conn, group, policy, candidate_id).await,
    }
}

async fn authorize_friendship_policy(
    conn: &mut AsyncPgConnection,
    group: &Conversation,
    policy: GroupAccessPolicy,
    candidate_id: Uuid,
) -> ApiResult<()> {
    let (allowed, message) = match policy {
        GroupAccessPolicy::FriendsOnly => (
            is_friends_with_every_member(conn, group.id, candidate_id).await?,
            "Friends-only groups require friendship with every member",
        ),
        GroupAccessPolicy::FriendsOfFriends => (
            is_friends_with_any_member(conn, group.id, candidate_id).await?,
            "Friends-of-friends groups require friendship with a member",
        ),
        GroupAccessPolicy::Open | GroupAccessPolicy::Password => return Ok(()),
    };
    if allowed {
        Ok(())
    } else {
        Err(ApiError::forbidden(message))
    }
}

async fn is_friends_with_any_member(
    conn: &mut AsyncPgConnection,
    group_id: Uuid,
    candidate_id: Uuid,
) -> QueryResult<bool> {
    let member_ids = conversation_members::table
        .filter(conversation_members::conversation_id.eq(group_id))
        .filter(conversation_members::user_id.ne(candidate_id))
        .select(conversation_members::user_id);
    diesel::select(exists(
        friendships::table
            .filter(friendships::status.eq("accepted"))
            .filter(
                friendships::requester_id
                    .eq(candidate_id)
                    .and(friendships::addressee_id.eq_any(member_ids.clone()))
                    .or(friendships::addressee_id
                        .eq(candidate_id)
                        .and(friendships::requester_id.eq_any(member_ids))),
            ),
    ))
    .get_result(conn)
    .await
}

async fn is_friends_with_every_member(
    conn: &mut AsyncPgConnection,
    group_id: Uuid,
    candidate_id: Uuid,
) -> QueryResult<bool> {
    for member_id in group_member_ids(conn, group_id).await? {
        if member_id != candidate_id && !are_friends(conn, candidate_id, member_id).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) async fn group_member_ids(
    conn: &mut AsyncPgConnection,
    group_id: Uuid,
) -> QueryResult<Vec<Uuid>> {
    conversation_members::table
        .filter(conversation_members::conversation_id.eq(group_id))
        .select(conversation_members::user_id)
        .load(conn)
        .await
}

/// Tells the group's members, and `additional_recipients` such as someone who just left, that the group
/// changed. A failed member lookup is logged, since the change itself is already committed.
pub(super) async fn publish_group_update(
    state: &AppState,
    conn: &mut AsyncPgConnection,
    group_id: Uuid,
    additional_recipients: &[Uuid],
) {
    match group_member_ids(conn, group_id).await {
        Ok(mut recipients) => {
            recipients.extend_from_slice(additional_recipients);
            state
                .social_events
                .publish(recipients, SocialResource::Conversations);
        }
        Err(error) => {
            tracing::warn!(%error, %group_id, "Failed to publish group conversation update");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{GroupAccessPolicy, can_view_group_info};

    #[test]
    fn limits_group_info_previews_by_access_policy() {
        assert!(can_view_group_info(GroupAccessPolicy::Open, false));
        assert!(can_view_group_info(GroupAccessPolicy::Password, false));
        assert!(!can_view_group_info(GroupAccessPolicy::FriendsOnly, false));
        assert!(can_view_group_info(GroupAccessPolicy::FriendsOnly, true));
        assert!(!can_view_group_info(
            GroupAccessPolicy::FriendsOfFriends,
            false
        ));
        assert!(can_view_group_info(
            GroupAccessPolicy::FriendsOfFriends,
            true
        ));
    }
}
