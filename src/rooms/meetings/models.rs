use diesel::{
    deserialize::QueryableByName,
    prelude::*,
    sql_types::{Bool, Nullable, Text, Uuid as SqlUuid},
};
use uuid::Uuid;

use crate::{schema::meeting_rooms, social::groups::services::GroupAccessPolicy};

#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = meeting_rooms)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub(crate) struct MeetingRoom {
    pub(crate) room_id: String,
    pub(crate) owner_id: Uuid,
    pub(crate) access_policy: String,
    pub(crate) password_hash: Option<String>,
}

impl MeetingRoom {
    pub(crate) fn policy(&self) -> GroupAccessPolicy {
        // The table constraint only allows known values; anything else is treated as the strictest policy.
        GroupAccessPolicy::from_db_value(&self.access_policy)
            .unwrap_or(GroupAccessPolicy::FriendsOnly)
    }
}

/// A person the viewer could invite, with whether they are a friend and already invited.
#[derive(QueryableByName)]
pub(crate) struct InvitationCandidateRow {
    #[diesel(sql_type = SqlUuid)]
    pub(crate) id: Uuid,
    #[diesel(sql_type = Text)]
    pub(crate) name: String,
    #[diesel(sql_type = Text)]
    pub(crate) nickname: String,
    #[diesel(sql_type = Nullable<Text>)]
    pub(crate) avatar_key: Option<String>,
    #[diesel(sql_type = Bool)]
    pub(crate) is_friend: bool,
    #[diesel(sql_type = Bool)]
    pub(crate) invited: bool,
}
