//! Online presence, user statuses, and who may see them. Every endpoint that reports `isOnline` or a
//! status goes through these services, so a per-user privacy setting only needs to change `visibility_for`.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use crate::{
    schema::user_presence,
    social::{friends, users::services::UserStatus},
};

/// Clients heartbeat presence more often than this, so a newer timestamp means the user is online.
pub(crate) const ONLINE_WINDOW_SECONDS: i64 = 45;

/// Who can see a user's online state and status.
#[allow(dead_code)] // Everyone, Contacts, and Nobody become reachable once users pick a setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PresenceVisibility {
    Everyone,
    /// Accepted friends and people who share a group with the user.
    Contacts,
    Friends,
    Nobody,
}

/// Statuses are personal, so only accepted friends see them until users can choose otherwise.
pub(crate) const DEFAULT_PRESENCE_VISIBILITY: PresenceVisibility = PresenceVisibility::Friends;

/// How the viewer relates to the user whose presence is requested.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Relationship {
    pub(crate) is_self: bool,
    pub(crate) is_friend: bool,
    /// A requester has explicitly asked the viewer to connect, so the viewer may see the requester's presence.
    pub(crate) has_pending_friend_request: bool,
    pub(crate) shares_group: bool,
    /// Both people are connected to the same live meeting right now.
    pub(crate) shares_meeting: bool,
}

impl Relationship {
    pub(crate) const FRIEND: Self = Self {
        is_self: false,
        is_friend: true,
        has_pending_friend_request: false,
        shares_group: false,
        shares_meeting: false,
    };
    pub(crate) const INCOMING_FRIEND_REQUEST: Self = Self {
        is_self: false,
        is_friend: false,
        has_pending_friend_request: true,
        shares_group: false,
        shares_meeting: false,
    };
    pub(crate) const SELF: Self = Self {
        is_self: true,
        is_friend: false,
        has_pending_friend_request: false,
        shares_group: false,
        shares_meeting: false,
    };
    /// People in the same live meeting see each other's status on their video tiles.
    pub(crate) const MEETING_PEER: Self = Self {
        is_self: false,
        is_friend: false,
        has_pending_friend_request: false,
        shares_group: false,
        shares_meeting: true,
    };
}

/// A user's status and online state as one viewer is allowed to see them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VisiblePresence {
    pub(crate) status: UserStatus,
    pub(crate) is_online: bool,
}

/// The visibility a user chose. Users cannot choose yet, so everyone has the default.
pub(crate) fn visibility_for(_user_id: Uuid) -> PresenceVisibility {
    DEFAULT_PRESENCE_VISIBILITY
}

pub(crate) fn can_see(visibility: PresenceVisibility, relationship: Relationship) -> bool {
    if relationship.is_self {
        return true;
    }
    // A shared live meeting already shows who is there, so only users who hide from everyone stay hidden.
    if relationship.shares_meeting {
        return visibility != PresenceVisibility::Nobody;
    }
    match visibility {
        PresenceVisibility::Everyone => true,
        PresenceVisibility::Contacts => {
            relationship.is_friend
                || relationship.has_pending_friend_request
                || relationship.shares_group
        }
        PresenceVisibility::Friends => {
            relationship.is_friend || relationship.has_pending_friend_request
        }
        PresenceVisibility::Nobody => false,
    }
}

pub(crate) fn is_recent(last_seen_at: DateTime<Utc>) -> bool {
    last_seen_at > Utc::now() - Duration::seconds(ONLINE_WINDOW_SECONDS)
}

/// Returns what the viewer may see, or `None` when the user's presence is hidden from them.
/// "Appear offline" hides online state from everyone else but the user still sees their own.
pub(crate) fn visible_presence(
    user_id: Uuid,
    status: UserStatus,
    last_seen_at: Option<DateTime<Utc>>,
    relationship: Relationship,
) -> Option<VisiblePresence> {
    if !can_see(visibility_for(user_id), relationship) {
        return None;
    }
    let connected = last_seen_at.is_some_and(is_recent);
    let is_online = connected && (relationship.is_self || status != UserStatus::Offline);
    Some(VisiblePresence { status, is_online })
}

/// Presence of one group's members as the viewer may see it. Callers must already have checked
/// that the viewer belongs to the group, which makes every member a shared-group contact.
pub(crate) async fn visible_group_member_presence(
    conn: &mut AsyncPgConnection,
    viewer_id: Uuid,
    members: &[(Uuid, UserStatus)],
) -> QueryResult<HashMap<Uuid, VisiblePresence>> {
    if members.is_empty() {
        return Ok(HashMap::new());
    }
    let member_ids = members.iter().map(|(id, _)| *id).collect::<Vec<_>>();
    let last_seen: HashMap<Uuid, DateTime<Utc>> = user_presence::table
        .filter(user_presence::user_id.eq_any(&member_ids))
        .select((user_presence::user_id, user_presence::last_seen_at))
        .load::<(Uuid, DateTime<Utc>)>(conn)
        .await?
        .into_iter()
        .collect();
    let friend_ids: HashSet<Uuid> = friends::services::accepted_friend_ids(conn, viewer_id)
        .await?
        .into_iter()
        .collect();

    Ok(members
        .iter()
        .filter_map(|(user_id, status)| {
            visible_presence(
                *user_id,
                *status,
                last_seen.get(user_id).copied(),
                Relationship {
                    is_self: *user_id == viewer_id,
                    is_friend: friend_ids.contains(user_id),
                    has_pending_friend_request: false,
                    shares_group: true,
                    shares_meeting: false,
                },
            )
            .map(|presence| (*user_id, presence))
        })
        .collect())
}

/// Deletes the user's presence heartbeat, for account deletion. The caller has authorized the deletion
/// and runs this inside its transaction.
pub(crate) async fn delete_user_data(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> QueryResult<()> {
    diesel::delete(user_presence::table.filter(user_presence::user_id.eq(user_id)))
        .execute(conn)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, Utc};
    use uuid::Uuid;

    use super::{
        PresenceVisibility, Relationship, VisiblePresence, can_see, is_recent, visible_presence,
    };
    use crate::social::users::services::UserStatus;

    const STRANGER: Relationship = Relationship {
        is_self: false,
        is_friend: false,
        has_pending_friend_request: false,
        shares_group: false,
        shares_meeting: false,
    };
    const GROUP_CONTACT: Relationship = Relationship {
        is_self: false,
        is_friend: false,
        has_pending_friend_request: false,
        shares_group: true,
        shares_meeting: false,
    };
    const PENDING_FRIEND_REQUEST: Relationship = Relationship {
        is_self: false,
        is_friend: false,
        has_pending_friend_request: true,
        shares_group: false,
        shares_meeting: false,
    };

    #[test]
    fn shares_presence_only_with_friends_by_default() {
        let now = Some(Utc::now());
        let user = Uuid::new_v4();

        assert_eq!(
            visible_presence(user, UserStatus::Away, now, Relationship::FRIEND),
            Some(VisiblePresence {
                status: UserStatus::Away,
                is_online: true
            })
        );
        assert_eq!(
            visible_presence(user, UserStatus::Away, now, GROUP_CONTACT),
            None
        );
        assert!(visible_presence(user, UserStatus::Away, now, PENDING_FRIEND_REQUEST).is_some());
        assert_eq!(
            visible_presence(user, UserStatus::Away, now, STRANGER),
            None
        );
    }

    #[test]
    fn appear_offline_hides_online_state_from_others_only() {
        let now = Some(Utc::now());
        let user = Uuid::new_v4();

        assert!(
            !visible_presence(user, UserStatus::Offline, now, Relationship::FRIEND)
                .unwrap()
                .is_online
        );
        assert!(
            visible_presence(user, UserStatus::Offline, now, Relationship::SELF)
                .unwrap()
                .is_online
        );
    }

    #[test]
    fn visibility_settings_cover_each_audience() {
        assert!(can_see(PresenceVisibility::Contacts, GROUP_CONTACT));
        assert!(!can_see(PresenceVisibility::Contacts, STRANGER));
        assert!(!can_see(PresenceVisibility::Friends, GROUP_CONTACT));
        assert!(!can_see(PresenceVisibility::Nobody, Relationship::FRIEND));
        assert!(can_see(PresenceVisibility::Nobody, Relationship::SELF));
        assert!(can_see(PresenceVisibility::Everyone, STRANGER));
    }

    #[test]
    fn meeting_peers_see_status_unless_the_user_hides_from_everyone() {
        assert!(can_see(
            PresenceVisibility::Friends,
            Relationship::MEETING_PEER
        ));
        assert!(can_see(
            PresenceVisibility::Contacts,
            Relationship::MEETING_PEER
        ));
        assert!(!can_see(
            PresenceVisibility::Nobody,
            Relationship::MEETING_PEER
        ));
    }

    #[test]
    fn treats_only_recent_heartbeats_as_online() {
        assert!(is_recent(Utc::now() - Duration::seconds(10)));
        assert!(!is_recent(Utc::now() - Duration::seconds(120)));
        assert!(
            !visible_presence(
                Uuid::new_v4(),
                UserStatus::Available,
                None,
                Relationship::FRIEND
            )
            .unwrap()
            .is_online
        );
    }
}
