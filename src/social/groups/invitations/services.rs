//! What other features use from group invitations: clean-up for account deletion.

use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use crate::schema::group_invitations;

/// Deletes every group invitation the user sent or received, for account deletion. The caller has
/// authorized the deletion and runs this inside its transaction.
pub(crate) async fn delete_user_data(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> QueryResult<()> {
    diesel::delete(
        group_invitations::table.filter(
            group_invitations::inviter_id
                .eq(user_id)
                .or(group_invitations::invitee_id.eq(user_id)),
        ),
    )
    .execute(conn)
    .await?;
    Ok(())
}
