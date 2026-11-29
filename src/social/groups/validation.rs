//! The rules a group create, update, or join request must meet: the title, the password for the access
//! policy, the initial members and their friendships, and who may join or delete a group.

use std::collections::HashSet;

use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::services::GroupAccessPolicy;
use crate::{
    common::{ApiError, ApiResult},
    schema::friendships,
    social::friends::services::FRIENDSHIP_ACCEPTED,
};

pub(super) async fn validate_initial_member_friendships(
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
        .filter(friendships::status.eq(FRIENDSHIP_ACCEPTED))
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

pub(super) fn validate_initial_member_ids(
    creator_id: Uuid,
    member_ids: Vec<Uuid>,
) -> ApiResult<Vec<Uuid>> {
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

pub(super) fn validate_group_update_request(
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

pub(super) fn can_delete_group(role: &str) -> bool {
    matches!(role, "creator" | "admin")
}

pub(super) fn can_join_group(is_member: bool) -> bool {
    !is_member
}

pub(super) fn validate_group_title(title: &str) -> ApiResult<String> {
    let title = title.trim();
    if title.is_empty() || title.len() > 128 {
        return Err(ApiError::bad_request(
            "Group title must contain 1 to 128 characters",
        ));
    }
    Ok(title.to_string())
}

pub(super) fn validate_password_for_policy(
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
