use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use crate::schema::chat_segments;

/// Deletes the user's segments; their conversation rows go with them. The caller has authorized the
/// deletion.
pub(crate) async fn delete_user_data(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> QueryResult<()> {
    diesel::delete(chat_segments::table.filter(chat_segments::user_id.eq(user_id)))
        .execute(conn)
        .await?;
    Ok(())
}
