use diesel::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::schema::users;

/// The public identity of a user that people search returns.
#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = users)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub(crate) struct UserDiscovery {
    pub(crate) id: Uuid,
    pub(crate) name: String,
    pub(crate) nickname: String,
    pub(crate) avatar_key: Option<String>,
}

/// The status a user picks, stored in `users.status` and sent to clients in camelCase.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum UserStatus {
    Available,
    Away,
    DoNotDisturb,
    Sleeping,
    /// Appear offline: other people never see this user as online.
    Offline,
}

impl UserStatus {
    pub(crate) fn as_db_value(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Away => "away",
            Self::DoNotDisturb => "do_not_disturb",
            Self::Sleeping => "sleeping",
            Self::Offline => "offline",
        }
    }

    pub(crate) fn from_db_value(value: &str) -> Option<Self> {
        match value {
            "available" => Some(Self::Available),
            "away" => Some(Self::Away),
            "do_not_disturb" => Some(Self::DoNotDisturb),
            "sleeping" => Some(Self::Sleeping),
            "offline" => Some(Self::Offline),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::UserStatus;

    #[test]
    fn validates_persisted_user_statuses() {
        assert_eq!(
            UserStatus::from_db_value("available"),
            Some(UserStatus::Available)
        );
        assert_eq!(UserStatus::from_db_value("away"), Some(UserStatus::Away));
        assert_eq!(
            UserStatus::from_db_value("do_not_disturb"),
            Some(UserStatus::DoNotDisturb)
        );
        assert_eq!(
            UserStatus::from_db_value("offline"),
            Some(UserStatus::Offline)
        );
        assert_eq!(UserStatus::from_db_value("busy"), None);
        assert_eq!(UserStatus::from_db_value("doNotDisturb"), None);
    }

    #[test]
    fn serializes_user_statuses_for_profile_api() {
        assert_eq!(
            serde_json::to_value(UserStatus::DoNotDisturb).unwrap(),
            "doNotDisturb"
        );
    }
}
