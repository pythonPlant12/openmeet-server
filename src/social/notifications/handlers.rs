use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use chrono::Utc;
use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use uuid::Uuid;

use super::{models::Notification, serializers::NotificationResponse};
use crate::{
    AppState,
    auth::CurrentUser,
    common::ApiResult,
    schema::{notifications, users},
};

// GET /social/notifications
pub(super) async fn list_notifications(
    State(state): State<AppState>,
    user: CurrentUser,
) -> ApiResult<Json<Vec<NotificationResponse>>> {
    let mut conn = state.pool.get().await?;
    let notifications_with_actors: Vec<(Notification, String)> = notifications::table
        .inner_join(users::table.on(users::id.eq(notifications::actor_id)))
        .filter(notifications::recipient_id.eq(user.id()))
        .filter(notifications::read_at.is_null())
        .order(notifications::created_at.desc())
        .limit(100)
        .select((Notification::as_select(), users::name))
        .load(&mut conn)
        .await?;

    Ok(Json(
        notifications_with_actors
            .into_iter()
            .map(|(notification, actor_name)| notification_response(notification, actor_name))
            .collect(),
    ))
}

// POST /social/notifications/{id}/read: 204 also when no unread notification of the user matches.
pub(super) async fn mark_notification_read(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(notification_id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let mut conn = state.pool.get().await?;

    diesel::update(
        notifications::table
            .filter(notifications::id.eq(notification_id))
            .filter(notifications::recipient_id.eq(user.id()))
            .filter(notifications::read_at.is_null()),
    )
    .set(notifications::read_at.eq(Utc::now()))
    .execute(&mut conn)
    .await?;

    Ok(StatusCode::NO_CONTENT)
}

fn notification_response(notification: Notification, actor_name: String) -> NotificationResponse {
    NotificationResponse {
        id: notification.id,
        kind: notification.kind,
        actor_id: notification.actor_id,
        actor_name,
        data: notification.data,
        created_at: notification.created_at,
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use serde_json::json;
    use uuid::Uuid;

    use super::{Notification, notification_response};

    #[test]
    fn serializes_generic_notification_payload() {
        let notification = Notification {
            id: Uuid::nil(),
            recipient_id: Uuid::new_v4(),
            actor_id: Uuid::new_v4(),
            kind: "friendRequest".to_string(),
            data: json!({ "friendshipId": "friendship-id" }),
            created_at: Utc::now(),
            read_at: None,
        };

        let response = notification_response(notification, "Alice".to_string());

        assert_eq!(response.kind, "friendRequest");
        assert_eq!(response.actor_name, "Alice");
        assert_eq!(response.data["friendshipId"], "friendship-id");
    }
}
