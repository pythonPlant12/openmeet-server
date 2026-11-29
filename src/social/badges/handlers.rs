use axum::{Json, extract::State};
use diesel::{QueryResult, sql_types::Uuid as SqlUuid};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::serializers::BadgeCounts;
use crate::{
    AppState, auth::CurrentUser, common::ApiResult, rooms::calls::services::missed_call_sql,
};

// GET /social/badges
pub(super) async fn get_badges(
    State(state): State<AppState>,
    user: CurrentUser,
) -> ApiResult<Json<BadgeCounts>> {
    let mut conn = state.pool.get().await?;
    Ok(Json(load_badges(&mut conn, user.id()).await?))
}

async fn load_badges(conn: &mut AsyncPgConnection, user_id: Uuid) -> QueryResult<BadgeCounts> {
    diesel::sql_query(badges_sql())
        .bind::<SqlUuid, _>(user_id)
        .get_result(conn)
        .await
}

/// The counts mirror what the sidebar lists: conversations come from group memberships and from direct
/// conversations the user has not hidden, and calls count while missed and unread.
fn badges_sql() -> String {
    format!(
        "SELECT
            (
                (SELECT COUNT(*) FROM conversations AS c
                 WHERE (
                        (c.kind = 'group' AND EXISTS (
                            SELECT 1 FROM conversation_members AS cm
                            WHERE cm.conversation_id = c.id AND cm.user_id = $1))
                     OR (c.kind = 'direct'
                         AND (c.direct_user_low_id = $1 OR c.direct_user_high_id = $1)
                         AND NOT EXISTS (
                            SELECT 1 FROM conversation_hidden_states AS h
                            WHERE h.conversation_id = c.id AND h.user_id = $1))
                   )
                   AND (
                        EXISTS (
                            SELECT 1 FROM conversation_messages AS m
                            LEFT JOIN conversation_read_states AS r
                              ON r.conversation_id = m.conversation_id AND r.user_id = $1
                            WHERE m.conversation_id = c.id
                              AND m.sender_id <> $1
                              AND m.sequence > COALESCE(r.last_read_sequence, 0))
                     OR EXISTS (
                            SELECT 1 FROM conversation_read_states AS r
                            WHERE r.conversation_id = c.id AND r.user_id = $1 AND r.marked_unread)
                   ))
              + (SELECT COUNT(*) FROM direct_message_requests
                 WHERE recipient_id = $1 AND status = 'pending')
              + (SELECT COUNT(*) FROM group_invitations
                 WHERE invitee_id = $1 AND status = 'pending')
            )::BIGINT AS messages,
            (SELECT COUNT(*) FROM friendships
             WHERE addressee_id = $1 AND status = 'pending')::BIGINT AS friends,
            (SELECT COUNT(*) FROM call_session_members AS member
             JOIN call_sessions AS s ON s.id = member.call_session_id
             WHERE member.user_id = $1
               AND {missed}
               AND NOT EXISTS (
                    SELECT 1 FROM call_read_states AS r
                    WHERE r.call_session_id = s.id AND r.user_id = $1)
            )::BIGINT AS calls",
        missed = missed_call_sql(),
    )
}

#[cfg(test)]
mod tests {
    use super::badges_sql;

    #[test]
    fn counts_only_unread_missed_calls() {
        let sql = badges_sql();
        assert!(sql.contains("member.status = 'pending'"));
        assert!(sql.contains("call_read_states"));
        assert!(!sql.contains("{room}") && !sql.contains("{missed}"));
    }
}
