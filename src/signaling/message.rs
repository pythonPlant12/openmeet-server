use crate::sfu::simulcast::Layer;
use serde::{Deserialize, Serialize};

/// The video a receiver wants of one participant's camera or screen share: a simulcast layer, or none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReceiveLayer {
    High,
    Medium,
    Low,
    Off,
}

impl ReceiveLayer {
    /// The layer to forward; `None` forwards no video.
    pub fn target(self) -> Option<Layer> {
        match self {
            Self::High => Some(Layer::High),
            Self::Medium => Some(Layer::Medium),
            Self::Low => Some(Layer::Low),
            Self::Off => None,
        }
    }
}

/// Messages sent between client and server for WebRTC signaling
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum SignalingMessage {
    /// First client message. Credentials are sent in-frame, never in the URL.
    #[serde(rename_all = "camelCase")]
    Authenticate {
        protocol_version: u16,
        access_token: Option<String>,
    },

    /// Server confirms session identity decision before room operations.
    #[serde(rename_all = "camelCase")]
    Authenticated {
        protocol_version: u16,
        authenticated: bool,
    },

    /// Client wants to join a room
    #[serde(rename_all = "camelCase")]
    Join {
        room_id: String,
        participant_name: String,
        /// Only for password-protected meeting rooms.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<String>,
        /// Joins as the screen share of this participant: it only sends media and receives none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        screen_share_of: Option<String>,
    },

    /// Server confirms participant joined
    #[serde(rename_all = "camelCase")]
    Joined {
        participant_id: String,
        participant_name: String,
        /// A guest in a meeting room gets the guest pass of the room's meeting chat, sent as
        /// `Authorization: Guest <token>`. It ends when this connection leaves the room.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        guest_chat_token: Option<String>,
    },

    /// WebRTC offer from client to server (or server to client)
    #[serde(rename_all = "camelCase")]
    Offer { target_id: String, sdp: String },

    /// WebRTC answer in response to offer
    #[serde(rename_all = "camelCase")]
    Answer { target_id: String, sdp: String },

    /// ICE candidate for NAT traversal
    #[serde(rename_all = "camelCase")]
    IceCandidate {
        target_id: String,
        candidate: String,
        sdp_mid: Option<String>,
        sdp_m_line_index: Option<u16>,
    },

    /// Notify when a new participant joins the room
    #[serde(rename_all = "camelCase")]
    ParticipantJoined {
        participant_id: String,
        participant_name: String,
        /// The presenter, when this participant is a screen share.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        screen_share_of: Option<String>,
    },

    /// Notify when a participant leaves the room
    #[serde(rename_all = "camelCase")]
    ParticipantLeft { participant_id: String },

    /// Maps a stream ID to its owner participant
    #[serde(rename_all = "camelCase")]
    StreamOwner {
        stream_id: String,
        participant_id: String,
        participant_name: String,
    },

    /// Participant toggled their audio/video
    #[serde(rename_all = "camelCase")]
    MediaStateChanged {
        participant_id: String,
        audio_enabled: bool,
        video_enabled: bool,
    },

    /// Client mutes another participant's microphone for everyone. Only that participant can unmute.
    #[serde(rename_all = "camelCase")]
    MuteParticipant { target_id: String },

    /// Server tells a participant who muted them; their client turns its microphone off.
    #[serde(rename_all = "camelCase")]
    MutedBy {
        participant_id: String,
        participant_name: String,
    },

    /// Client chooses the video it receives of another participant's camera or screen share (a screen share is its
    /// own participant). It changes only this client's forwarding, from the next keyframe of the new layer; audio
    /// is not affected. The choice lasts until either participant leaves.
    #[serde(rename_all = "camelCase")]
    SetReceiveLayer {
        target_id: String,
        layer: ReceiveLayer,
    },

    /// Server tells the guests in a room that its meeting chat changed, so they reload it. Signed-in people
    /// learn it from their social events.
    #[serde(rename_all = "camelCase")]
    MeetingChatChanged { conversation_id: uuid::Uuid },

    /// Error message from server
    Error { message: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_serialize_join_message() {
        let msg = SignalingMessage::Join {
            room_id: "room123".to_string(),
            participant_name: "Alice".to_string(),
            password: None,
            screen_share_of: None,
        };

        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"type\":\"join\""));
        assert!(json.contains("\"roomId\":\"room123\""));
        assert!(json.contains("\"participantName\":\"Alice\""));
    }

    #[test]
    fn test_authenticate_message_uses_camel_case() {
        let msg = SignalingMessage::Authenticate {
            protocol_version: 3,
            access_token: None,
        };

        assert_eq!(
            serde_json::to_string(&msg).unwrap(),
            r#"{"type":"authenticate","protocolVersion":3,"accessToken":null}"#
        );
    }

    #[test]
    fn test_deserialize_offer_message() {
        let json = r#"{"type":"offer","targetId":"peer123","sdp":"v=0..."}"#;
        let msg: SignalingMessage = serde_json::from_str(json).unwrap();

        match msg {
            SignalingMessage::Offer { target_id, sdp } => {
                assert_eq!(target_id, "peer123");
                assert_eq!(sdp, "v=0...");
            }
            _ => panic!("Wrong message type"),
        }
    }

    #[test]
    fn test_joined_carries_a_guest_pass_only_for_guests() {
        let member = SignalingMessage::Joined {
            participant_id: "peer1".to_string(),
            participant_name: "Ada".to_string(),
            guest_chat_token: None,
        };
        let guest = SignalingMessage::Joined {
            participant_id: "peer2".to_string(),
            participant_name: "Bob".to_string(),
            guest_chat_token: Some("secret".to_string()),
        };

        assert_eq!(
            serde_json::to_string(&member).unwrap(),
            r#"{"type":"joined","participantId":"peer1","participantName":"Ada"}"#
        );
        assert_eq!(
            serde_json::to_string(&guest).unwrap(),
            r#"{"type":"joined","participantId":"peer2","participantName":"Bob","guestChatToken":"secret"}"#
        );
    }

    #[test]
    fn test_meeting_chat_changed_uses_camel_case() {
        let message = SignalingMessage::MeetingChatChanged {
            conversation_id: uuid::Uuid::nil(),
        };

        assert_eq!(
            serde_json::to_string(&message).unwrap(),
            r#"{"type":"meetingChatChanged","conversationId":"00000000-0000-0000-0000-000000000000"}"#
        );
    }

    #[test]
    fn test_the_chat_over_signaling_is_gone() {
        for json in [
            r#"{"type":"chatMessage","participantId":"","participantName":"","message":"Hi","timestamp":0}"#,
            r#"{"type":"chatReaction","messageId":4,"emoji":"🎉"}"#,
            r#"{"type":"chatHistory","messages":[]}"#,
        ] {
            assert!(
                serde_json::from_str::<SignalingMessage>(json).is_err(),
                "{json}"
            );
        }
    }

    #[test]
    fn test_set_receive_layer_names_a_layer_or_off() {
        for (layer, target) in [
            ("high", Some(Layer::High)),
            ("medium", Some(Layer::Medium)),
            ("low", Some(Layer::Low)),
            ("off", None),
        ] {
            let json =
                format!(r#"{{"type":"setReceiveLayer","targetId":"peer2","layer":"{layer}"}}"#);
            let message: SignalingMessage = serde_json::from_str(&json).unwrap();
            match message {
                SignalingMessage::SetReceiveLayer { target_id, layer } => {
                    assert_eq!(target_id, "peer2");
                    assert_eq!(layer.target(), target);
                }
                _ => panic!("Wrong message type"),
            }
        }
        assert!(
            serde_json::from_str::<SignalingMessage>(
                r#"{"type":"setReceiveLayer","targetId":"peer2","layer":"auto"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn test_mute_messages_use_camel_case() {
        let mute: SignalingMessage =
            serde_json::from_str(r#"{"type":"muteParticipant","targetId":"peer2"}"#).unwrap();
        assert!(
            matches!(mute, SignalingMessage::MuteParticipant { target_id } if target_id == "peer2")
        );

        let muted = SignalingMessage::MutedBy {
            participant_id: "peer1".to_string(),
            participant_name: "Alice".to_string(),
        };
        assert_eq!(
            serde_json::to_string(&muted).unwrap(),
            r#"{"type":"mutedBy","participantId":"peer1","participantName":"Alice"}"#
        );
    }
}
