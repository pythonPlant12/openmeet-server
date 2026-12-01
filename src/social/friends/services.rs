//! Friendship queries and writes that other features call.

use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use crate::schema::friendships;

/// `friendships.status` of a friendship that both users accepted.
pub(crate) const FRIENDSHIP_ACCEPTED: &str = "accepted";
/// `friendships.status` of a friend request that waits for an answer.
pub(crate) const FRIENDSHIP_PENDING: &str = "pending";

/// Whether the two users are friends. A pending request does not count.
pub(crate) async fn are_friends(
    conn: &mut AsyncPgConnection,
    first_user_id: Uuid,
    second_user_id: Uuid,
) -> QueryResult<bool> {
    friendships::table
        .filter(friendships::status.eq(FRIENDSHIP_ACCEPTED))
        .filter(
            friendships::requester_id
                .eq(first_user_id)
                .and(friendships::addressee_id.eq(second_user_id))
                .or(friendships::requester_id
                    .eq(second_user_id)
                    .and(friendships::addressee_id.eq(first_user_id))),
        )
        .select(friendships::id)
        .first::<Uuid>(conn)
        .await
        .optional()
        .map(|friendship| friendship.is_some())
}

/// The IDs of the user's friends. Pending requests are left out.
pub(crate) async fn accepted_friend_ids(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> QueryResult<Vec<Uuid>> {
    let pairs = friendships::table
        .filter(friendships::status.eq(FRIENDSHIP_ACCEPTED))
        .filter(
            friendships::requester_id
                .eq(user_id)
                .or(friendships::addressee_id.eq(user_id)),
        )
        .select((friendships::requester_id, friendships::addressee_id))
        .load::<(Uuid, Uuid)>(conn)
        .await?;
    Ok(other_users(user_id, pairs))
}

/// Deletes every friendship and friend request the user is part of, for account deletion. Returns the
/// other users, whose friend lists change. The caller has authorized the deletion and runs this inside
/// its transaction.
pub(crate) async fn delete_user_data(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> QueryResult<Vec<Uuid>> {
    let pairs = diesel::delete(
        friendships::table.filter(
            friendships::requester_id
                .eq(user_id)
                .or(friendships::addressee_id.eq(user_id)),
        ),
    )
    .returning((friendships::requester_id, friendships::addressee_id))
    .get_results::<(Uuid, Uuid)>(conn)
    .await?;
    Ok(other_users(user_id, pairs))
}

fn other_users(user_id: Uuid, pairs: Vec<(Uuid, Uuid)>) -> Vec<Uuid> {
    pairs
        .into_iter()
        .map(|(requester, addressee)| {
            if requester == user_id {
                addressee
            } else {
                requester
            }
        })
        .collect()
}
