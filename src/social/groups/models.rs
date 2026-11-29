use serde::{Deserialize, Serialize};

/// Who may join a group or a meeting room, stored in `conversations.access_policy` and
/// `meeting_rooms.access_policy` and sent to clients in camelCase.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum GroupAccessPolicy {
    Open,
    Password,
    FriendsOnly,
    FriendsOfFriends,
}

impl GroupAccessPolicy {
    pub(crate) fn as_db_value(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Password => "password",
            Self::FriendsOnly => "friends_only",
            Self::FriendsOfFriends => "friends_of_friends",
        }
    }

    pub(crate) fn from_db_value(value: &str) -> Option<Self> {
        match value {
            "open" => Some(Self::Open),
            "password" => Some(Self::Password),
            "friends_only" => Some(Self::FriendsOnly),
            "friends_of_friends" => Some(Self::FriendsOfFriends),
            _ => None,
        }
    }
}
