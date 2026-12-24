//! The live-update hub. Other features publish refreshes and alerts through it; the events
//! WebSocket delivers them to each recipient.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use diesel::prelude::*;
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use serde::Serialize;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::{schema::users, social::users::services::UserStatus};

const EVENT_CAPACITY: usize = 1024;

#[derive(Clone)]
pub struct SocialEventHub {
    sender: broadcast::Sender<SocialEvent>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SocialResource {
    Calls,
    Conversations,
    Friends,
    Notifications,
    Segments,
}

/// Something the user should hear about even when OpenMeet is not in front of them. Clients show
/// it as an OS notification. Push delivery can reuse the same payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SocialAlert {
    Message {
        conversation_id: Uuid,
        sequence: i64,
        sender_id: Uuid,
        sender_name: String,
        /// Group title; `None` for direct conversations.
        conversation_title: Option<String>,
        /// The group's avatar, or the sender's in a direct conversation. Clients fetch it with
        /// their access token to show it on the notification.
        avatar_url: Option<String>,
        preview: String,
        has_attachments: bool,
        /// The message was edited after the recipient had read it.
        edited: bool,
    },
    IncomingCall {
        call_id: Uuid,
        call_kind: AlertCallKind,
        caller_name: String,
        conversation_id: Option<Uuid>,
        conversation_title: Option<String>,
        /// The group's avatar for a group call, otherwise the caller's.
        avatar_url: Option<String>,
        expires_at: DateTime<Utc>,
    },
}

/// Which endpoint answers the call. Every call is now answered at `/call-sessions/{id}/respond`;
/// the field stays so the alert keeps its wire shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AlertCallKind {
    Session,
}

#[derive(Clone, Debug)]
pub(super) enum SocialEventPayload {
    Refresh(SocialResource),
    Alert(Arc<SocialAlert>),
}

#[derive(Clone, Debug)]
pub(super) struct SocialEvent {
    pub(super) recipients: Arc<[Uuid]>,
    pub(super) payload: SocialEventPayload,
}

impl SocialEventHub {
    pub fn new() -> Self {
        let (sender, _) = broadcast::channel(EVENT_CAPACITY);
        Self { sender }
    }

    pub fn publish(&self, recipients: impl IntoIterator<Item = Uuid>, resource: SocialResource) {
        self.send(recipients, SocialEventPayload::Refresh(resource));
    }

    /// Sends `alert` to the recipients whose status is Online. Away, Do not disturb, Sleeping, and
    /// Appear offline mean the user does not want to be interrupted, so they get no alert. The
    /// alert is best effort: a failed status lookup only logs, because the change it reports is
    /// already saved and the refresh event still reaches the client.
    pub async fn alert(
        &self,
        conn: &mut AsyncPgConnection,
        recipients: impl IntoIterator<Item = Uuid>,
        alert: SocialAlert,
    ) {
        let recipients = recipients.into_iter().collect::<Vec<_>>();
        if recipients.is_empty() {
            return;
        }
        let available = users::table
            .filter(users::id.eq_any(&recipients))
            .filter(users::status.eq(UserStatus::Available.as_db_value()))
            .select(users::id)
            .load::<Uuid>(conn)
            .await;
        match available {
            Ok(available) => self.send(available, SocialEventPayload::Alert(Arc::new(alert))),
            Err(error) => tracing::warn!(%error, "Failed to load alert recipients"),
        }
    }

    fn send(&self, recipients: impl IntoIterator<Item = Uuid>, payload: SocialEventPayload) {
        let recipients = recipients.into_iter().collect::<Vec<_>>();
        if recipients.is_empty() {
            return;
        }
        let _ = self.sender.send(SocialEvent {
            recipients: recipients.into(),
            payload,
        });
    }

    pub(super) fn subscribe(&self) -> broadcast::Receiver<SocialEvent> {
        self.sender.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::{SocialEventHub, SocialEventPayload, SocialResource};

    #[tokio::test]
    async fn publishes_targeted_resource_events() {
        let hub = SocialEventHub::new();
        let recipient = Uuid::new_v4();
        let mut receiver = hub.subscribe();

        hub.publish([recipient], SocialResource::Friends);

        let event = receiver.recv().await.unwrap();
        assert_eq!(event.recipients.as_ref(), &[recipient]);
        assert!(matches!(
            event.payload,
            SocialEventPayload::Refresh(SocialResource::Friends)
        ));
    }
}
