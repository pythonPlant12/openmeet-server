//! Notification writes that other features call.

use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use serde_json::Value;
use uuid::Uuid;

use super::models::NewNotification;
use crate::schema::notifications;

/// Notifies `recipient_id` that `actor_id` did something of `kind`, with `data` for the client. The caller
/// has authorized and publishes the notifications update once its transaction commits.
pub(crate) async fn create_notification(
    conn: &mut AsyncPgConnection,
    recipient_id: Uuid,
    actor_id: Uuid,
    kind: &str,
    data: Value,
) -> QueryResult<()> {
    diesel::insert_into(notifications::table)
        .values(NewNotification {
            recipient_id,
            actor_id,
            kind,
            data,
        })
        .execute(conn)
        .await?;
    Ok(())
}

/// Deletes the unread notifications of `kind` that `actor_id` caused for `recipient_id`, such as the
/// notification of a friend request that was withdrawn before it was read. The caller has authorized.
pub(crate) async fn delete_unread_notifications(
    conn: &mut AsyncPgConnection,
    recipient_id: Uuid,
    actor_id: Uuid,
    kind: &str,
) -> QueryResult<()> {
    diesel::delete(
        notifications::table
            .filter(notifications::recipient_id.eq(recipient_id))
            .filter(notifications::actor_id.eq(actor_id))
            .filter(notifications::kind.eq(kind))
            .filter(notifications::read_at.is_null()),
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Deletes every notification the user received or caused, for account deletion. The caller has authorized
/// the deletion and runs this inside its transaction.
pub(crate) async fn delete_user_data(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> QueryResult<()> {
    diesel::delete(
        notifications::table.filter(
            notifications::recipient_id
                .eq(user_id)
                .or(notifications::actor_id.eq(user_id)),
        ),
    )
    .execute(conn)
    .await?;
    Ok(())
}
