use serde::{Deserialize, Serialize};

use super::services::{SocialAlert, SocialResource};

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(super) enum ClientMessage {
    Authenticate { access_token: String },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(super) enum ServerMessage<'a> {
    Authenticated,
    Error { message: &'static str },
    Refresh { resource: SocialResource },
    Alert { alert: &'a SocialAlert },
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::{ClientMessage, ServerMessage};
    use crate::social::events::services::{AlertCallKind, SocialAlert};

    #[test]
    fn serializes_alerts_with_camel_case_kind_and_fields() {
        let call_id = Uuid::nil();
        let alert = SocialAlert::IncomingCall {
            call_id,
            call_kind: AlertCallKind::Session,
            caller_name: "Ada".to_string(),
            conversation_id: None,
            conversation_title: None,
            avatar_url: Some("/social/users/x/avatar?v=1".to_string()),
            expires_at: chrono::DateTime::UNIX_EPOCH,
        };

        let json = serde_json::to_value(ServerMessage::Alert { alert: &alert }).unwrap();

        assert_eq!(json["type"], "alert");
        assert_eq!(json["alert"]["kind"], "incomingCall");
        assert_eq!(json["alert"]["callKind"], "session");
        assert_eq!(json["alert"]["callerName"], "Ada");
        assert_eq!(json["alert"]["callId"], call_id.to_string());
        assert_eq!(json["alert"]["avatarUrl"], "/social/users/x/avatar?v=1");
    }

    #[test]
    fn parses_camel_case_authentication_message() {
        let message: ClientMessage =
            serde_json::from_str(r#"{"type":"authenticate","accessToken":"signed-token"}"#)
                .unwrap();

        assert!(
            matches!(message, ClientMessage::Authenticate { access_token } if access_token == "signed-token")
        );
    }
}
