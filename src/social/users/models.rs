use diesel::prelude::*;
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
