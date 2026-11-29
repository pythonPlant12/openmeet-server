use diesel::{prelude::*, sql_types::BigInt};
use serde::Serialize;

/// The response body, read directly from the badge count query.
#[derive(Debug, Serialize, QueryableByName, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) struct BadgeCounts {
    #[diesel(sql_type = BigInt)]
    pub(super) messages: i64,
    #[diesel(sql_type = BigInt)]
    pub(super) friends: i64,
    #[diesel(sql_type = BigInt)]
    pub(super) calls: i64,
}
