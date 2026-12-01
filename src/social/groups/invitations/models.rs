use chrono::{DateTime, Utc};
use diesel::prelude::*;
use uuid::Uuid;

use crate::schema::group_invitations;

/// An invitation into a password group: `pending` until the invitee accepts or declines it.
#[derive(Debug, Queryable, Selectable)]
#[diesel(table_name = group_invitations)]
#[diesel(check_for_backend(diesel::pg::Pg))]
pub(crate) struct GroupInvitation {
    pub(crate) id: Uuid,
    pub(crate) conversation_id: Uuid,
    pub(crate) inviter_id: Uuid,
    pub(crate) invitee_id: Uuid,
    pub(crate) status: String,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) responded_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Insertable)]
#[diesel(table_name = group_invitations)]
pub(crate) struct NewGroupInvitation {
    pub(crate) conversation_id: Uuid,
    pub(crate) inviter_id: Uuid,
    pub(crate) invitee_id: Uuid,
}
