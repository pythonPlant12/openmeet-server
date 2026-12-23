use axum::{
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    response::Response,
};
use futures_util::{SinkExt, StreamExt};
use metrics::{counter, gauge};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::AppState;
use crate::auth::GuestPasses;
use crate::auth::services::{TokenRejection, authenticate};
use crate::rooms::MeetingRecorder;
use crate::rooms::calls::services::{SfuRoomAuthorization, authorize_sfu_room};
use crate::rooms::meetings::services::{MeetingRoomAdmission, admit_to_meeting_room};
use crate::sfu::{
    participant::{Participant, ParticipantConnection},
    peer_connection::{PeerConnectionConfig, SfuPeerConnection},
    repository::RoomRepository,
    room::Room,
};
use crate::signaling::message::SignalingMessage;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::track::track_local::TrackLocal;
use webrtc::track::track_remote::TrackRemote;

const MUTE_RATE_LIMIT: usize = 10;
const MUTE_RATE_WINDOW: Duration = Duration::from_secs(5);
/// Receive layer choices a connection may send at once (a large grid re-choosing every tile), and how many
/// a second come back after that. Each choice can make the SFU ask a sender for a keyframe.
const RECEIVE_LAYER_BURST: f64 = 30.0;
const RECEIVE_LAYER_PER_SECOND: f64 = 10.0;
/// Bump with every change to the signaling messages, on both sides (`openmeet-client/src/services/signaling.ts`),
/// so an old client is refused instead of misreading messages. 3: room chat moved to meeting chats
/// (`meetingChatChanged`, `joined.guestChatToken`), and `setReceiveLayer`.
const SIGNALING_PROTOCOL_VERSION: u16 = 3;
const MAX_SIGNALING_MESSAGE_BYTES: usize = 64 * 1024;

#[derive(Default)]
struct SessionIdentity {
    decided: bool,
    user_id: Option<Uuid>,
    display_name: Option<String>,
}

#[derive(Default)]
struct CandidateTypeCounts {
    host: usize,
    srflx: usize,
    relay: usize,
    other: usize,
}

impl CandidateTypeCounts {
    fn record(&mut self, candidate: &str) {
        match ice_candidate_type(candidate) {
            "host" => self.host += 1,
            "srflx" => self.srflx += 1,
            "relay" => self.relay += 1,
            _ => self.other += 1,
        }
    }
}

fn ice_candidate_type(candidate: &str) -> &str {
    let parts: Vec<&str> = candidate.split_whitespace().collect();
    parts
        .iter()
        .position(|part| *part == "typ")
        .and_then(|index| parts.get(index + 1))
        .copied()
        .unwrap_or("unknown")
}

fn ice_candidate_protocol(candidate: &str) -> &str {
    candidate.split_whitespace().nth(2).unwrap_or("unknown")
}

fn ice_candidate_address(candidate: &str) -> Option<&str> {
    candidate.split_whitespace().nth(4)
}

fn is_loopback_candidate(candidate: &str) -> bool {
    ice_candidate_address(candidate)
        .map(|address| address == "127.0.0.1" || address == "::1" || address == "localhost")
        .unwrap_or(false)
}

fn is_docker_private_candidate(candidate: &str) -> bool {
    ice_candidate_address(candidate)
        .map(|address| address.starts_with("172.") || address.starts_with("10."))
        .unwrap_or(false)
}

fn turn_url_host(url: &str) -> &str {
    url.strip_prefix("turn:")
        .or_else(|| url.strip_prefix("turns:"))
        .unwrap_or(url)
        .split([':', '?', '/'])
        .next()
        .unwrap_or(url)
}

/// WebSocket handler - upgrades HTTP to WebSocket
pub async fn websocket_handler(ws: WebSocketUpgrade, State(state): State<AppState>) -> Response {
    ws.max_message_size(MAX_SIGNALING_MESSAGE_BYTES)
        .max_frame_size(MAX_SIGNALING_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_socket(socket, state))
}

/// Handle an individual WebSocket connection
async fn handle_socket(socket: WebSocket, state: AppState) {
    let room_repo = Arc::clone(&state.room_repo);
    let meeting_recorder = state.meeting_recorder.clone();
    let guest_passes = state.guest_passes.clone();
    let (mut sender, mut receiver) = socket.split();

    // Channel for sending messages to this client
    let (tx, mut rx) = mpsc::unbounded_channel::<SignalingMessage>();

    let participant_id = Uuid::new_v4().to_string();
    info!("New WebSocket connection: {}", participant_id);

    // Metrics: track new connection
    counter!("sfu_websocket_connections_total").increment(1);
    gauge!("sfu_active_connections").increment(1.0);

    // Task to send messages from the channel to the WebSocket
    let participant_id_for_logging = participant_id.clone();
    let mut send_task = tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            match serde_json::to_string(&message) {
                Ok(json) => {
                    match tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        sender.send(Message::Text(json.into())),
                    )
                    .await
                    {
                        Ok(Ok(_)) => {}
                        Ok(Err(e)) => {
                            error!("✗ Send failed to {}: {}", participant_id_for_logging, e);
                            break;
                        }
                        Err(_) => {
                            error!("✗ Send timed out to {}", participant_id_for_logging);
                            break;
                        }
                    }
                }
                Err(e) => {
                    error!(
                        "✗ Serialize failed for {}: {}",
                        participant_id_for_logging, e
                    );
                }
            }
        }
    });

    // Variables to track this participant's state
    let mut current_room_id: Option<String> = None;
    let mut participant_name: Option<String> = None;
    let mut identity = SessionIdentity::default();
    let mut budgets = ConnectionBudgets::new();

    // Clone for use in recv_task (Arc clone is cheap, String clone is needed)
    let room_repo_clone = Arc::clone(&room_repo);
    let participant_id_clone = participant_id.clone();

    // Task to receive messages from WebSocket and handle them
    let mut recv_task = tokio::spawn(async move {
        while let Some(Ok(message)) = receiver.next().await {
            match message {
                Message::Text(text) => {
                    // Parse the JSON message
                    match serde_json::from_str::<SignalingMessage>(&text) {
                        Ok(msg) => {
                            if let SignalingMessage::Authenticate {
                                protocol_version,
                                access_token,
                            } = &msg
                            {
                                if identity.decided {
                                    let _ = tx.send(SignalingMessage::Error {
                                        message: "Session identity already decided".to_string(),
                                    });
                                    break;
                                }

                                match authenticate_session(
                                    &state,
                                    *protocol_version,
                                    access_token.as_deref(),
                                )
                                .await
                                {
                                    Ok(authenticated_identity) => {
                                        identity = authenticated_identity;
                                        let _ = tx.send(SignalingMessage::Authenticated {
                                            protocol_version: SIGNALING_PROTOCOL_VERSION,
                                            authenticated: identity.user_id.is_some(),
                                        });
                                    }
                                    Err(message) => {
                                        let _ = tx.send(SignalingMessage::Error { message });
                                        break;
                                    }
                                }
                                continue;
                            }

                            if !identity.decided {
                                if state.enforce_room_access {
                                    let _ = tx.send(SignalingMessage::Error {
                                        message: "Authenticate before room operations".to_string(),
                                    });
                                    break;
                                }
                                identity.decided = true;
                            }

                            handle_message(
                                msg,
                                &participant_id_clone,
                                &mut current_room_id,
                                &mut participant_name,
                                &tx,
                                &room_repo_clone,
                                &mut budgets,
                                &state.pool,
                                &state.meeting_recorder,
                                &state.guest_passes,
                                identity.user_id,
                                identity.display_name.as_deref(),
                            )
                            .await;
                        }
                        Err(e) => {
                            warn!("Failed to parse message: {}", e);
                            let _ = tx.send(SignalingMessage::Error {
                                message: format!("Invalid message format: {}", e),
                            });
                        }
                    }
                }
                Message::Close(_) => {
                    info!(
                        "WebSocket closing for participant: {}",
                        participant_id_clone
                    );
                    break;
                }
                _ => {}
            }
        }

        (current_room_id, participant_id_clone)
    });

    // Wait for either task to finish
    tokio::select! {
        _ = &mut send_task => {
            recv_task.abort();
            // Wait until the receiver has stopped, so a join it was finishing (and the guest pass it issues)
            // cannot land after the cleanup and revocation below.
            let _ = (&mut recv_task).await;
            cleanup_participant_connection(&room_repo, None, &participant_id).await;
        }
        result = &mut recv_task => {
            // Clean up: remove participant from room
            if let Ok((Some(room_id), participant_id)) = result {
                cleanup_participant_connection(&room_repo, Some(room_id.as_str()), &participant_id).await;
            }

            // Let queued terminal errors reach the socket after the receiver exits.
            if tokio::time::timeout(Duration::from_millis(250), &mut send_task)
                .await
                .is_err()
            {
                send_task.abort();
            }
        }
    }

    // Every exit path ends here, including removals that did not go through this socket's cleanup.
    meeting_recorder.participant_left(&participant_id);
    // A guest's meeting chat pass ends with their connection.
    guest_passes.revoke(&participant_id);

    info!("WebSocket connection closed: {}", participant_id);

    // Metrics: track disconnection
    counter!("sfu_websocket_disconnections_total").increment(1);
    gauge!("sfu_active_connections").decrement(1.0);
}

fn check_protocol_version(protocol_version: u16) -> Result<(), String> {
    if protocol_version == SIGNALING_PROTOCOL_VERSION {
        Ok(())
    } else {
        Err("Unsupported signaling protocol".to_string())
    }
}

async fn authenticate_session(
    state: &AppState,
    protocol_version: u16,
    access_token: Option<&str>,
) -> Result<SessionIdentity, String> {
    check_protocol_version(protocol_version)?;

    let Some(access_token) = access_token else {
        return Ok(SessionIdentity {
            decided: true,
            ..SessionIdentity::default()
        });
    };

    let (current_user, user) = authenticate(&state.jwt, &state.pool, access_token)
        .await
        .map_err(|rejection| match rejection {
            TokenRejection::Invalid => "Invalid or expired access token".to_string(),
            TokenRejection::Unverifiable => "Unable to verify session".to_string(),
        })?;

    Ok(SessionIdentity {
        decided: true,
        user_id: Some(current_user.id()),
        display_name: Some(user.name),
    })
}

async fn cleanup_participant_connection(
    room_repo: &Arc<dyn RoomRepository>,
    known_room_id: Option<&str>,
    participant_id: &str,
) {
    if let Some(room_id) = known_room_id {
        cleanup_participant_from_room(room_repo, room_id, participant_id).await;
        return;
    }

    for room_id in room_repo.list_rooms().await {
        let removed = cleanup_participant_from_room(room_repo, &room_id, participant_id).await;
        if removed {
            return;
        }
    }
}

async fn cleanup_participant_from_room(
    room_repo: &Arc<dyn RoomRepository>,
    room_id: &str,
    participant_id: &str,
) -> bool {
    let Some(room_lock) = room_repo.get_room(room_id).await else {
        return false;
    };

    let mut room = room_lock.write().await;
    if !room.participants.contains_key(participant_id) {
        return false;
    }

    room.remove_participant(participant_id).await;
    // A presenter's screen share cannot outlive them.
    for screen_share_id in room.screen_shares_of(participant_id) {
        room.remove_participant(&screen_share_id).await;
    }

    // Delete room if empty
    if room.is_empty() {
        drop(room); // Release lock before deleting
        let _ = room_repo.delete_room(room_id).await;
        info!("Deleted empty room: {}", room_id);
        // Metrics: room deleted
        counter!("sfu_rooms_deleted_total").increment(1);
        gauge!("sfu_active_rooms").decrement(1.0);
    }

    true
}

/// Per-connection limit on mutes within a sliding window, so nobody can flood another person with them.
fn allow_sender_mute(recent: &mut VecDeque<Instant>) -> bool {
    let now = Instant::now();
    while recent
        .front()
        .is_some_and(|sent_at| now.duration_since(*sent_at) >= MUTE_RATE_WINDOW)
    {
        recent.pop_front();
    }
    if recent.len() >= MUTE_RATE_LIMIT {
        return false;
    }
    recent.push_back(now);
    true
}

/// Per-connection token bucket for receive layer choices.
struct ReceiveLayerBudget {
    tokens: f64,
    refilled_at: Instant,
}

impl ReceiveLayerBudget {
    fn new(now: Instant) -> Self {
        Self {
            tokens: RECEIVE_LAYER_BURST,
            refilled_at: now,
        }
    }

    /// Whether another choice is allowed now; spends one when it is.
    fn allow(&mut self, now: Instant) -> bool {
        let elapsed = now
            .saturating_duration_since(self.refilled_at)
            .as_secs_f64();
        self.tokens = (self.tokens + elapsed * RECEIVE_LAYER_PER_SECOND).min(RECEIVE_LAYER_BURST);
        self.refilled_at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// The limits on what one connection may send often.
struct ConnectionBudgets {
    mutes: VecDeque<Instant>,
    receive_layers: ReceiveLayerBudget,
}

impl ConnectionBudgets {
    fn new() -> Self {
        Self {
            mutes: VecDeque::with_capacity(MUTE_RATE_LIMIT),
            receive_layers: ReceiveLayerBudget::new(Instant::now()),
        }
    }
}

/// Handle individual signaling messages
async fn handle_message(
    message: SignalingMessage,
    participant_id: &str,
    current_room_id: &mut Option<String>,
    participant_name: &mut Option<String>,
    tx: &mpsc::UnboundedSender<SignalingMessage>,
    room_repo: &Arc<dyn RoomRepository>,
    budgets: &mut ConnectionBudgets,
    pool: &crate::db::DbPool,
    meeting_recorder: &MeetingRecorder,
    guest_passes: &GuestPasses,
    session_user_id: Option<Uuid>,
    session_display_name: Option<&str>,
) {
    match message {
        SignalingMessage::Join {
            room_id,
            participant_name: name,
            password,
            screen_share_of,
        } => {
            if current_room_id.is_some() {
                warn!(
                    "Participant {} attempted to join more than one room",
                    participant_id
                );
                return;
            }

            let name = session_display_name.unwrap_or(&name).trim().to_string();
            if name.is_empty() || name.chars().count() > 80 {
                let _ = tx.send(SignalingMessage::Error {
                    message: "Participant name must be between 1 and 80 characters".to_string(),
                });
                return;
            }

            // Call-session rooms require an accepted authenticated member. This runs before
            // touching in-memory room state, so denied joins cannot allocate SFU resources.
            let room_authorization = match authorize_sfu_room(pool, &room_id, session_user_id).await
            {
                Ok(
                    authorization @ (SfuRoomAuthorization::Legacy
                    | SfuRoomAuthorization::Authorized),
                ) => authorization,
                Ok(SfuRoomAuthorization::Denied) => {
                    let _ = tx.send(SignalingMessage::Error {
                        message: "Call session access denied".to_string(),
                    });
                    return;
                }
                Err(error) => {
                    error!(
                        "Failed to authorize call-session room {}: {}",
                        room_id, error
                    );
                    let _ = tx.send(SignalingMessage::Error {
                        message: "Unable to authorize call session".to_string(),
                    });
                    return;
                }
            };

            // Rooms that are not conversation calls may belong to a signed-in host with an access policy.
            if room_authorization == SfuRoomAuthorization::Legacy {
                match admit_to_meeting_room(pool, &room_id, session_user_id, password.as_deref())
                    .await
                {
                    Ok(MeetingRoomAdmission::Allowed) => {}
                    Ok(admission) => {
                        let _ = tx.send(SignalingMessage::Error {
                            message: admission.message().to_string(),
                        });
                        return;
                    }
                    Err(error) => {
                        error!("Failed to check meeting room {}: {}", room_id, error);
                        let _ = tx.send(SignalingMessage::Error {
                            message: "Unable to authorize meeting".to_string(),
                        });
                        return;
                    }
                }
            }

            info!(
                "Participant {} ({}) joining room {}",
                name, participant_id, room_id
            );

            // Create room if it doesn't exist
            if !room_repo.room_exists(&room_id).await {
                if let Err(e) = room_repo.create_room(room_id.clone()).await {
                    error!("Failed to create room: {}", e);
                    let _ = tx.send(SignalingMessage::Error {
                        message: format!("Failed to create room: {}", e),
                    });
                    return;
                }
                // Metrics: new room created
                counter!("sfu_rooms_created_total").increment(1);
                gauge!("sfu_active_rooms").increment(1.0);
            }

            // Get the room
            if let Some(room_lock) = room_repo.get_room(&room_id).await {
                // Recheck managed rooms immediately before taking the room lock. The later
                // shared denial marker closes races during peer setup without another DB await.
                if room_authorization == SfuRoomAuthorization::Authorized {
                    match authorize_sfu_room(pool, &room_id, session_user_id).await {
                        Ok(SfuRoomAuthorization::Authorized) => {}
                        Ok(SfuRoomAuthorization::Legacy | SfuRoomAuthorization::Denied) => {
                            let _ = tx.send(SignalingMessage::Error {
                                message: "Call session access denied".to_string(),
                            });
                            return;
                        }
                        Err(error) => {
                            error!(
                                "Failed to reauthorize call-session room {}: {}",
                                room_id, error
                            );
                            let _ = tx.send(SignalingMessage::Error {
                                message: "Unable to authorize call session".to_string(),
                            });
                            return;
                        }
                    }
                }

                let mut room = room_lock.write().await;

                // Group deletion and member removal may commit after SQL authorization. Their
                // shared markers make this final check synchronous and race-safe.
                if room.is_revoked()
                    || session_user_id.is_some_and(|user_id| room.is_user_denied(user_id))
                {
                    let _ = tx.send(SignalingMessage::Error {
                        message: "Call session access denied".to_string(),
                    });
                    return;
                }

                // A screen share belongs to a presenter already in this room, signed in as the same user.
                if let Some(owner_id) = &screen_share_of {
                    let owner_present = room.participants.get(owner_id).is_some_and(|owner| {
                        owner.participant.screen_share_of.is_none()
                            && owner.participant.user_id == session_user_id
                    });
                    if !owner_present {
                        let _ = tx.send(SignalingMessage::Error {
                            message: "Screen share presenter is not in this meeting".to_string(),
                        });
                        return;
                    }
                }

                // Get list of existing participants before adding new one (including media states)
                let existing_participants = room.get_participants_with_media_state();

                // Create participant and add to room
                let mut participant = Participant::new(participant_id.to_string(), name.clone());
                participant.user_id = session_user_id;
                participant.screen_share_of = screen_share_of.clone();
                let mut participant_conn = ParticipantConnection::new(participant, tx.clone());

                // Create WebRTC peer connection for this participant
                // Use PUBLIC_IP env var for NAT traversal (production), or None (localhost dev)
                let mut config = PeerConnectionConfig::default();

                // Configure NAT1to1 IP if PUBLIC_IP is set
                if let Ok(ip) = std::env::var("PUBLIC_IP") {
                    if !ip.is_empty() {
                        config = config.with_public_ip(ip);
                    }
                }

                // Configure UDP port range if both UDP_PORT_MIN and UDP_PORT_MAX are set
                if let (Ok(min_str), Ok(max_str)) =
                    (std::env::var("UDP_PORT_MIN"), std::env::var("UDP_PORT_MAX"))
                {
                    if let (Ok(min), Ok(max)) = (min_str.parse::<u16>(), max_str.parse::<u16>()) {
                        config = config.with_udp_port_range(min, max);
                    }
                }

                // Configure TURN server for users behind symmetric NAT/restrictive firewalls
                if let (Ok(turn_url), Ok(turn_user), Ok(turn_password)) = (
                    std::env::var("TURN_URL"),
                    std::env::var("TURN_USER"),
                    std::env::var("TURN_PASSWORD"),
                ) {
                    if !turn_url.is_empty() && !turn_user.is_empty() {
                        info!("Configuring TURN server: {}", turn_url);
                        config = config.with_turn_server(turn_url, turn_user, turn_password);
                    }
                }

                // Configure custom STUN server if provided (in addition to default Google STUN)
                if let Ok(stun_url) = std::env::var("STUN_URL") {
                    if !stun_url.is_empty() {
                        config = config.with_stun_server(stun_url);
                    }
                }

                let turn_hosts: Vec<String> = config
                    .ice_servers
                    .iter()
                    .flat_map(|server| server.urls.iter())
                    .filter(|url| url.starts_with("turn:") || url.starts_with("turns:"))
                    .map(|url| turn_url_host(url).to_string())
                    .collect();

                info!(
                    "ICE config for {}: public_ip={}, udp_range={}, turn_hosts={:?}",
                    participant_id,
                    config.public_ip.as_deref().unwrap_or("<none>"),
                    config
                        .udp_port_range
                        .map(|(min, max)| format!("{}-{}", min, max))
                        .unwrap_or_else(|| "<ephemeral>".to_string()),
                    turn_hosts
                );

                if config.public_ip.is_none() {
                    warn!(
                        "PUBLIC_IP is not configured for {}. Remote browsers may receive Docker/private ICE candidates and fail to connect media.",
                        participant_id
                    );
                }

                if turn_hosts
                    .iter()
                    .any(|host| host == "localhost" || host == "127.0.0.1")
                {
                    warn!(
                        "TURN host for {} resolves to loopback. This only works for same-machine browser tests.",
                        participant_id
                    );
                }

                match SfuPeerConnection::new(participant_id.to_string(), config).await {
                    Ok(peer_conn) => {
                        // Metrics: peer connection created successfully
                        counter!("sfu_peer_connections_created_total").increment(1);
                        // Set up ICE candidate handler to send SFU candidates to client
                        {
                            let pc = peer_conn.lock().await;
                            let raw_pc = pc.get_peer_connection();
                            let tx_ice = tx.clone();
                            let participant_id_ice = participant_id.to_string();
                            let room_id_ice = room_id.clone();
                            let candidate_counts =
                                Arc::new(StdMutex::new(CandidateTypeCounts::default()));
                            let candidate_counts_for_handler = Arc::clone(&candidate_counts);

                            raw_pc.on_ice_candidate(Box::new(move |candidate| {
                                let tx = tx_ice.clone();
                                let participant_id = participant_id_ice.clone();
                                let candidate_counts = Arc::clone(&candidate_counts_for_handler);
                                Box::pin(async move {
                                    if let Some(candidate) = candidate {
                                        match candidate.to_json() {
                                            Ok(init) => {
                                                if let Ok(mut counts) = candidate_counts.lock() {
                                                    counts.record(&init.candidate);
                                                }

                                                if is_loopback_candidate(&init.candidate) {
                                                    warn!(
                                                        "SFU generated loopback ICE candidate for {}: {}. Remote browsers cannot use this candidate.",
                                                        participant_id, init.candidate
                                                    );
                                                } else if is_docker_private_candidate(&init.candidate) {
                                                    warn!(
                                                        "SFU generated private/container ICE candidate for {}: {}. Ensure PUBLIC_IP/NAT mapping is configured for remote browsers.",
                                                        participant_id, init.candidate
                                                    );
                                                }

                                                info!(
                                                    "SFU generated ICE candidate for {}: {}",
                                                    participant_id, init.candidate
                                                );
                                                let _ = tx.send(SignalingMessage::IceCandidate {
                                                    target_id: participant_id,
                                                    candidate: init.candidate,
                                                    sdp_mid: init.sdp_mid,
                                                    sdp_m_line_index: init.sdp_mline_index,
                                                });
                                            }
                                            Err(e) => {
                                                warn!("Failed to serialize ICE candidate: {}", e);
                                            }
                                        }
                                    } else {
                                        if let Ok(counts) = candidate_counts.lock() {
                                            info!(
                                                "ICE gathering complete for {}: host={}, srflx={}, relay={}, other={}",
                                                participant_id,
                                                counts.host,
                                                counts.srflx,
                                                counts.relay,
                                                counts.other
                                            );
                                        } else {
                                            info!("ICE gathering complete for {}", participant_id);
                                        }
                                    }
                                })
                            }));

                            // Weak, so a participant who leaves within 8 s does not keep the closed
                            // connection and its UDP sockets until this check runs.
                            let raw_pc_for_check = Arc::downgrade(&raw_pc);
                            let participant_id_for_check = participant_id.to_string();
                            tokio::spawn(async move {
                                tokio::time::sleep(std::time::Duration::from_secs(8)).await;
                                let Some(raw_pc_for_check) = raw_pc_for_check.upgrade() else {
                                    return;
                                };
                                let ice_state = raw_pc_for_check.ice_connection_state();
                                let peer_state = raw_pc_for_check.connection_state();

                                if !matches!(
                                    ice_state,
                                    webrtc::ice_transport::ice_connection_state::RTCIceConnectionState::Connected
                                        | webrtc::ice_transport::ice_connection_state::RTCIceConnectionState::Completed
                                        | webrtc::ice_transport::ice_connection_state::RTCIceConnectionState::Closed
                                ) {
                                    warn!(
                                        "Participant {} in room {} negotiated but ICE is still {:?} after 8s (peer={:?}). Check PUBLIC_IP, TURN external-ip, and firewall/UDP reachability.",
                                        participant_id_for_check,
                                        room_id_ice,
                                        ice_state,
                                        peer_state
                                    );
                                }
                            });
                        }

                        // Set up track handler to forward media to other participants. The peer
                        // connection stores this handler, so it holds the room only weakly.
                        let room_weak = Arc::downgrade(&room_lock);
                        let participant_id_clone = participant_id.to_string();
                        let session_user_id_for_track = session_user_id;

                        {
                            let pc = peer_conn.lock().await;

                            pc.on_track(move |track, receiver, sender_pc| {
                                let Some(room_lock) = room_weak.upgrade() else {
                                    return;
                                };
                                let participant_id = participant_id_clone.clone();

                                tokio::spawn(async move {
                                    // Registering takes the room lock only briefly; adding the track to
                                    // every receiver's peer connection runs after it is released.
                                    let forwarding = {
                                        let mut room = room_lock.write().await;
                                        if !room.has_active_participant(
                                            &participant_id,
                                            session_user_id_for_track,
                                        ) {
                                            return;
                                        }
                                        room.handle_incoming_track(
                                            &participant_id,
                                            track,
                                            receiver,
                                            sender_pc,
                                        )
                                    };
                                    if let Some(forwarding) = forwarding {
                                        forwarding.run().await;
                                    }
                                });
                            });
                        }

                        // Store peer connection in participant
                        participant_conn.set_peer_connection(peer_conn);
                    }
                    Err(e) => {
                        error!(
                            "Failed to create peer connection for {}: {}",
                            participant_id, e
                        );
                        // Metrics: peer connection failed
                        counter!("sfu_peer_connection_failures_total").increment(1);
                        let _ = tx.send(SignalingMessage::Error {
                            message: format!("Failed to create peer connection: {}", e),
                        });
                        return;
                    }
                }

                // A membership removal can mark denial while peer setup holds the room lock.
                // Check shared access markers again before exposing this participant to the room.
                if room.is_revoked()
                    || session_user_id.is_some_and(|user_id| room.is_user_denied(user_id))
                {
                    if let Some(peer_conn) = participant_conn.get_peer_connection() {
                        let peer_conn = peer_conn.lock().await;
                        if let Err(error) = peer_conn.close().await {
                            warn!(
                                "Failed to close denied peer connection for {}: {}",
                                participant_id, error
                            );
                        }
                    }
                    let _ = tx.send(SignalingMessage::Error {
                        message: "Call session access denied".to_string(),
                    });
                    return;
                }

                room.add_participant(participant_conn);
                // A screen share is not another person in the meeting history.
                if screen_share_of.is_none() {
                    meeting_recorder.participant_joined(
                        &room_id,
                        participant_id,
                        session_user_id,
                        &name,
                    );
                }
                // Metrics: participant joined
                counter!("sfu_participants_joined_total").increment(1);

                // Update state
                *current_room_id = Some(room_id.clone());
                *participant_name = Some(name.clone());

                // A guest in a meeting room gets the pass of its meeting chat, which ends when this
                // connection does. Signed-in people use their own token, a call uses its conversation's chat,
                // and a screen share does not chat.
                let guest_chat_token = (session_user_id.is_none()
                    && screen_share_of.is_none()
                    && room_authorization == SfuRoomAuthorization::Legacy)
                    .then(|| guest_passes.issue(&room_id, participant_id, &name))
                    .flatten();

                // Send confirmation to the joining participant
                let _ = tx.send(SignalingMessage::Joined {
                    participant_id: participant_id.to_string(),
                    participant_name: name,
                    guest_chat_token,
                });

                // Send list of existing participants to the new joiner (with media states)
                for (id, name, audio_enabled, video_enabled, screen_share_of) in
                    existing_participants
                {
                    // Send ParticipantJoined first
                    let _ = tx.send(SignalingMessage::ParticipantJoined {
                        participant_id: id.clone(),
                        participant_name: name,
                        screen_share_of,
                    });

                    // If media state is not default (both enabled), send MediaStateChanged
                    if !audio_enabled || !video_enabled {
                        let _ = tx.send(SignalingMessage::MediaStateChanged {
                            participant_id: id,
                            audio_enabled,
                            video_enabled,
                        });
                    }
                }

                info!(
                    "✓ {} joined room {} ({} total)",
                    participant_id,
                    room_id,
                    room.participant_count()
                );
            } else {
                error!("Room {} not found after creation", room_id);
                let _ = tx.send(SignalingMessage::Error {
                    message: "Room not found".to_string(),
                });
            }
        }

        SignalingMessage::Authenticate { .. } | SignalingMessage::Authenticated { .. } => {
            let _ = tx.send(SignalingMessage::Error {
                message: "Invalid signaling direction".to_string(),
            });
        }

        SignalingMessage::Offer { target_id: _, sdp } => {
            // In SFU mode, client sends offer to server (not to other participants)
            // Server processes offer and sends back an answer
            if let Some(room_id) = current_room_id {
                if let Some(room_lock) = room_repo.get_room(room_id).await {
                    let room = room_lock.read().await;

                    if !room.has_active_participant(participant_id, session_user_id) {
                        return;
                    }

                    // Get this participant's peer connection
                    if let Some(participant_conn) = room.participants.get(participant_id) {
                        if let Some(peer_conn) = participant_conn.get_peer_connection() {
                            let peer_conn_lock = peer_conn.lock().await;

                            // Set remote description (client's offer)
                            match peer_conn_lock.set_remote_description(sdp, "offer").await {
                                Ok(_) => {
                                    // Create answer WITHOUT adding existing tracks
                                    // We'll send existing tracks via a separate renegotiation offer
                                    match peer_conn_lock.create_answer().await {
                                        Ok(answer) => {
                                            // Send answer back to client
                                            let _ = tx.send(SignalingMessage::Answer {
                                                target_id: participant_id.to_string(),
                                                sdp: answer.sdp,
                                            });

                                            // After initial connection, send existing tracks via renegotiation
                                            // This is more reliable than adding tracks in the initial answer
                                            // Clone the track info for use in async task (sender_id, track, sender_peer_connection, sender_ssrc, packet_broadcaster)
                                            let existing_tracks: Vec<(
                                                String,
                                                Vec<(
                                                    Arc<TrackRemote>,
                                                    Arc<webrtc::peer_connection::RTCPeerConnection>,
                                                    u32,
                                                    tokio::sync::broadcast::Sender<
                                                        crate::sfu::simulcast::LayerPacket,
                                                    >,
                                                )>,
                                            )> =
                                                room.participant_tracks
                                                    .iter()
                                                    .filter(|(id, _)| {
                                                        room.should_forward(id, participant_id)
                                                    })
                                                    .map(|(id, tracks)| {
                                                        (
                                                            id.clone(),
                                                            tracks
                                                                .iter()
                                                                .map(|info| {
                                                                    (
                                                        Arc::clone(&info.track),
                                                        Arc::clone(&info.sender_peer_connection),
                                                        info.sender_ssrc,
                                                        info.packet_broadcaster.clone(),
                                                    )
                                                                })
                                                                .collect(),
                                                        )
                                                    })
                                                    .collect();

                                            if !existing_tracks.is_empty() {
                                                let peer_conn_for_renego = Arc::clone(&peer_conn);
                                                let tx_for_renego = tx.clone();
                                                let participant_id_for_renego =
                                                    participant_id.to_string();
                                                let pending_negotiated_tracks_ref =
                                                    Arc::clone(&room.pending_negotiated_tracks);
                                                let forwarded_tracks_ref =
                                                    Arc::clone(&room.forwarded_tracks);
                                                let forwarded_senders_ref =
                                                    Arc::clone(&room.forwarded_senders);
                                                let receive_layers_ref =
                                                    room.receive_layers.clone();
                                                let room_lock_for_renego = Arc::clone(&room_lock);
                                                let session_user_id_for_renego = session_user_id;

                                                // Get the late joiner's shutdown receiver - used to stop writer tasks when they disconnect
                                                let shutdown_rx_for_late_joiner =
                                                    participant_conn.get_shutdown_receiver();

                                                // Collect sender info for StreamOwner messages
                                                let sender_info: std::collections::HashMap<
                                                    String,
                                                    String,
                                                > = room
                                                    .participants
                                                    .iter()
                                                    .map(|(id, conn)| {
                                                        (id.clone(), conn.participant.name.clone())
                                                    })
                                                    .collect();

                                                info!(
                                                    "Will send {} existing tracks to {} via renegotiation",
                                                    existing_tracks
                                                        .iter()
                                                        .map(|(_, tracks)| tracks.len())
                                                        .sum::<usize>(),
                                                    participant_id
                                                );

                                                tokio::spawn(async move {
                                                    {
                                                        let room =
                                                            room_lock_for_renego.read().await;
                                                        if !room.has_active_participant(
                                                            &participant_id_for_renego,
                                                            session_user_id_for_renego,
                                                        ) {
                                                            return;
                                                        }
                                                    }

                                                    let peer_conn_lock =
                                                        peer_conn_for_renego.lock().await;
                                                    let pc = peer_conn_lock.get_peer_connection();

                                                    use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;
                                                    use webrtc::rtp_transceiver::rtp_sender::RTCRtpSender;
                                                    use webrtc::peer_connection::RTCPeerConnection;

                                                    // Include sender_peer_connection, sender_ssrc, and packet_broadcaster for late joiner subscription
                                                    let mut pending_forwards: Vec<(
                                                        Arc<TrackRemote>,
                                                        Arc<TrackLocalStaticRTP>,
                                                        Arc<RTCRtpSender>,
                                                        String,
                                                        String,
                                                        Arc<RTCPeerConnection>,
                                                        u32,
                                                        tokio::sync::broadcast::Sender<
                                                            crate::sfu::simulcast::LayerPacket,
                                                        >,
                                                    )> = Vec::new();

                                                    // Add all existing tracks to peer connection
                                                    for (sender_id, track_tuples) in existing_tracks
                                                    {
                                                        // Send StreamOwner for each sender's stream
                                                        if let Some((first_track, _, _, _)) =
                                                            track_tuples.as_slice().first()
                                                        {
                                                            let sender_name = sender_info
                                                                .get(&sender_id)
                                                                .cloned()
                                                                .unwrap_or_else(|| {
                                                                    "Unknown".to_string()
                                                                });
                                                            let _ = tx_for_renego.send(
                                                                SignalingMessage::StreamOwner {
                                                                    stream_id: first_track
                                                                        .stream_id(),
                                                                    participant_id: sender_id
                                                                        .clone(),
                                                                    participant_name: sender_name,
                                                                },
                                                            );
                                                        }

                                                        for (
                                                            track,
                                                            sender_pc,
                                                            sender_ssrc,
                                                            packet_broadcaster,
                                                        ) in track_tuples
                                                        {
                                                            let original_track_id =
                                                                track.id().to_string();

                                                            if !Room::reserve_forwarded_track(
                                                                &forwarded_tracks_ref,
                                                                &participant_id_for_renego,
                                                                &original_track_id,
                                                            )
                                                            .await
                                                            {
                                                                info!(
                                                                    "Skipping duplicate existing {} track {} from {} to {}",
                                                                    track.kind(),
                                                                    original_track_id,
                                                                    sender_id,
                                                                    participant_id_for_renego
                                                                );
                                                                continue;
                                                            }

                                                            match Room::create_forwarding_track(
                                                                &track, &sender_id,
                                                            )
                                                            .await
                                                            {
                                                                Ok(local_track) => {
                                                                    match pc
                                                                        .add_track(Arc::clone(
                                                                            &local_track,
                                                                        )
                                                                            as Arc<
                                                                                dyn TrackLocal
                                                                                    + Send
                                                                                    + Sync,
                                                                            >)
                                                                        .await
                                                                    {
                                                                        Ok(rtp_sender) => {
                                                                            let local_ssrc = rtp_sender
                                                                                .get_parameters()
                                                                                .await
                                                                                .encodings
                                                                                .as_slice()
                                                                                .first()
                                                                                .map(|encoding| encoding.ssrc)
                                                                                .unwrap_or(0);
                                                                            info!(
                                                                                "Added existing {} track {} from {} to {} (sender_ssrc={}, local_ssrc={})",
                                                                                track.kind(),
                                                                                original_track_id,
                                                                                sender_id,
                                                                                participant_id_for_renego,
                                                                                sender_ssrc,
                                                                                local_ssrc
                                                                            );
                                                                            Room::record_forwarded_sender(
                                                                                &forwarded_senders_ref,
                                                                                &participant_id_for_renego,
                                                                                &sender_id,
                                                                                Arc::clone(&rtp_sender),
                                                                            )
                                                                            .await;
                                                                            pending_forwards
                                                                                .push((
                                                                                Arc::clone(&track),
                                                                                local_track,
                                                                                rtp_sender,
                                                                                sender_id
                                                                                    .to_string(),
                                                                                track
                                                                                    .id()
                                                                                    .to_string(),
                                                                                Arc::clone(
                                                                                    &sender_pc,
                                                                                ),
                                                                                sender_ssrc,
                                                                                packet_broadcaster,
                                                                            ));
                                                                        }
                                                                        Err(e) => {
                                                                            Room::release_forwarded_track(
                                                                                &forwarded_tracks_ref,
                                                                                &participant_id_for_renego,
                                                                                &original_track_id,
                                                                            )
                                                                            .await;
                                                                            error!(
                                                                                "Failed to add track: {}",
                                                                                e
                                                                            );
                                                                        }
                                                                    }
                                                                }
                                                                Err(e) => {
                                                                    Room::release_forwarded_track(
                                                                        &forwarded_tracks_ref,
                                                                        &participant_id_for_renego,
                                                                        &original_track_id,
                                                                    )
                                                                    .await;
                                                                    error!(
                                                                        "Failed to create forwarding track: {}",
                                                                        e
                                                                    );
                                                                }
                                                            }
                                                        }
                                                    }

                                                    drop(peer_conn_lock);

                                                    // Send renegotiation offer and mark tracks as pending only on success.
                                                    // A non-stable signaling state is glare/collision; retry briefly because otherwise
                                                    // the added tracks can remain on the PeerConnection without a matching offer.
                                                    let mut offer_result = None;
                                                    for attempt in 1..=5 {
                                                        let peer_conn_lock =
                                                            peer_conn_for_renego.lock().await;
                                                        let result = peer_conn_lock
                                                            .create_offer_if_stable()
                                                            .await;
                                                        drop(peer_conn_lock);

                                                        match result {
                                                            Ok(Some(offer)) => {
                                                                offer_result = Some(Ok(offer));
                                                                break;
                                                            }
                                                            Ok(None) => {
                                                                info!(
                                                                    "Skipping renegotiation for {} - collision, retry attempt {}",
                                                                    participant_id_for_renego,
                                                                    attempt
                                                                );
                                                                tokio::time::sleep(std::time::Duration::from_millis(250 * attempt)).await;
                                                            }
                                                            Err(e) => {
                                                                offer_result = Some(Err(e));
                                                                break;
                                                            }
                                                        }
                                                    }

                                                    match offer_result {
                                                        Some(Ok(offer)) => {
                                                            {
                                                                let room = room_lock_for_renego
                                                                    .read()
                                                                    .await;
                                                                if !room.has_active_participant(
                                                                    &participant_id_for_renego,
                                                                    session_user_id_for_renego,
                                                                ) {
                                                                    return;
                                                                }
                                                            }
                                                            info!(
                                                                "Sending renegotiation offer to {} with {} tracks",
                                                                participant_id_for_renego,
                                                                pending_forwards.len()
                                                            );
                                                            if let Err(e) =
                                                                tx_for_renego
                                                                    .send(SignalingMessage::Offer {
                                                                    target_id:
                                                                        participant_id_for_renego
                                                                            .clone(),
                                                                    sdp: offer.sdp,
                                                                })
                                                            {
                                                                warn!(
                                                                    "Failed to queue renegotiation offer to {}: {}",
                                                                    participant_id_for_renego, e
                                                                );
                                                                return;
                                                            }

                                                            // Mark tracks as pending and start RTP forwarding via broadcast subscription.
                                                            // They become negotiated only after the client answers this server offer.
                                                            let mut pending =
                                                                pending_negotiated_tracks_ref
                                                                    .write()
                                                                    .await;
                                                            for (
                                                                track_remote,
                                                                local_track,
                                                                rtp_sender,
                                                                from_id,
                                                                track_id,
                                                                sender_pc,
                                                                sender_ssrc,
                                                                packet_broadcaster,
                                                            ) in pending_forwards
                                                            {
                                                                pending
                                                                    .entry(participant_id_for_renego.clone())
                                                                    .or_insert_with(std::collections::HashSet::new)
                                                                    .insert(track_id.clone());

                                                                let track_kind =
                                                                    track_remote.kind();
                                                                let to_id =
                                                                    participant_id_for_renego
                                                                        .clone();
                                                                let from_id_clone = from_id.clone();

                                                                // Get local SSRC for this sender
                                                                let local_ssrc = match rtp_sender
                                                                    .get_parameters()
                                                                    .await
                                                                    .encodings
                                                                    .as_slice()
                                                                    .first()
                                                                {
                                                                    Some(encoding) => encoding.ssrc,
                                                                    None => {
                                                                        error!(
                                                                            "No SSRC found for RTP sender to {}",
                                                                            to_id
                                                                        );
                                                                        continue;
                                                                    }
                                                                };

                                                                Room::subscribe_new_participant_to_track(
                                                                    local_track,
                                                                    rtp_sender,
                                                                    &packet_broadcaster,
                                                                    Arc::clone(&sender_pc),
                                                                    sender_ssrc,
                                                                    local_ssrc,
                                                                    track_remote
                                                                        .codec()
                                                                        .capability
                                                                        .clock_rate,
                                                                    from_id.clone(),
                                                                    to_id.clone(),
                                                                    track_kind,
                                                                    shutdown_rx_for_late_joiner.clone(),
                                                                    &receive_layers_ref,
                                                                );

                                                                // CRITICAL: Send PLI to original sender to request immediate keyframe
                                                                // This ensures the new participant gets a fresh keyframe right away
                                                                if track_kind == webrtc::rtp_transceiver::rtp_codec::RTPCodecType::Video {
                                                                    let pli = PictureLossIndication {
                                                                        sender_ssrc: 0,  // Will be filled by the stack
                                                                        media_ssrc: sender_ssrc,
                                                                    };
                                                                    if let Err(e) = sender_pc.write_rtcp(&[Box::new(pli)]).await {
                                                                        error!("Failed to send PLI to {} for new participant: {}", from_id_clone, e);
                                                                    } else {
                                                                        info!("📹 Sent PLI to {} requesting keyframe for new participant {}", from_id_clone, participant_id_for_renego);
                                                                    }
                                                                }
                                                            }
                                                        }
                                                        None => {
                                                            warn!(
                                                                "Failed to send renegotiation offer to {} after collision retries",
                                                                participant_id_for_renego
                                                            );
                                                        }
                                                        Some(Err(e)) => {
                                                            error!(
                                                                "Failed to create renegotiation offer for {}: {}",
                                                                participant_id_for_renego, e
                                                            );
                                                        }
                                                    }
                                                });
                                            }
                                        }
                                        Err(e) => {
                                            error!(
                                                "Failed to create answer for {}: {}",
                                                participant_id, e
                                            );
                                            let _ = tx.send(SignalingMessage::Error {
                                                message: format!("Failed to create answer: {}", e),
                                            });
                                        }
                                    }
                                }
                                Err(e) => {
                                    error!(
                                        "Failed to set remote description for {}: {}",
                                        participant_id, e
                                    );
                                    let _ = tx.send(SignalingMessage::Error {
                                        message: format!("Failed to process offer: {}", e),
                                    });
                                }
                            }
                        } else {
                            warn!("No peer connection for participant {}", participant_id);
                        }
                    }
                }
            }
        }

        SignalingMessage::Answer { target_id: _, sdp } => {
            // Client sends answer in response to server-initiated renegotiation offer
            if let Some(room_id) = current_room_id {
                if let Some(room_lock) = room_repo.get_room(room_id).await {
                    let room = room_lock.read().await;

                    if !room.has_active_participant(participant_id, session_user_id) {
                        return;
                    }

                    if let Some(participant_conn) = room.participants.get(participant_id) {
                        if let Some(peer_conn) = participant_conn.get_peer_connection() {
                            let peer_conn_lock = peer_conn.lock().await;

                            match peer_conn_lock.set_remote_description(sdp, "answer").await {
                                Ok(_) => {
                                    info!("Set remote description (answer) for {}", participant_id);

                                    // Retry renegotiation for any tracks that weren't negotiated due to collision
                                    drop(peer_conn_lock);
                                    let participant_id_for_retry = participant_id.to_string();
                                    let peer_conn_for_retry = Arc::clone(&peer_conn);
                                    let tx_for_retry = tx.clone();
                                    let room_lock_for_retry = Arc::clone(&room_lock);
                                    let session_user_id_for_retry = session_user_id;

                                    tokio::spawn(async move {
                                        tokio::time::sleep(std::time::Duration::from_millis(100))
                                            .await;

                                        let room = room_lock_for_retry.read().await;
                                        if !room.has_active_participant(
                                            &participant_id_for_retry,
                                            session_user_id_for_retry,
                                        ) {
                                            return;
                                        }
                                        let peer_conn_lock = peer_conn_for_retry.lock().await;

                                        // Promote tracks from the answered server offer into the negotiated set.
                                        let pending_track_ids = {
                                            let mut pending =
                                                room.pending_negotiated_tracks.write().await;
                                            pending
                                                .remove(&participant_id_for_retry)
                                                .unwrap_or_default()
                                        };

                                        if !pending_track_ids.is_empty() {
                                            let mut negotiated =
                                                room.negotiated_tracks.write().await;
                                            negotiated
                                                .entry(participant_id_for_retry.clone())
                                                .or_insert_with(std::collections::HashSet::new)
                                                .extend(pending_track_ids);
                                        }

                                        // Get track IDs already negotiated to this participant.
                                        let negotiated = room.negotiated_tracks.read().await;
                                        let already_negotiated = negotiated
                                            .get(&participant_id_for_retry)
                                            .cloned()
                                            .unwrap_or_default();
                                        drop(negotiated);

                                        let pending = room.pending_negotiated_tracks.read().await;
                                        let already_pending = pending
                                            .get(&participant_id_for_retry)
                                            .cloned()
                                            .unwrap_or_default();
                                        drop(pending);

                                        let forwarded = room.forwarded_tracks.read().await;
                                        let already_forwarded = forwarded
                                            .get(&participant_id_for_retry)
                                            .cloned()
                                            .unwrap_or_default();
                                        drop(forwarded);

                                        // Check for tracks not yet negotiated (uses track_id, not stream_id)
                                        let all_track_ids: Vec<String> = room
                                            .participant_tracks
                                            .iter()
                                            .filter(|(id, _)| {
                                                room.should_forward(id, &participant_id_for_retry)
                                            })
                                            .flat_map(|(_, tracks)| tracks)
                                            .map(|track_info| track_info.track.id().to_string())
                                            .collect();

                                        let missing_track_ids: Vec<String> = all_track_ids
                                            .iter()
                                            .filter(|track_id| {
                                                !already_negotiated.contains(*track_id)
                                                    && !already_pending.contains(*track_id)
                                                    && already_forwarded.contains(*track_id)
                                            })
                                            .cloned()
                                            .collect();

                                        let unforwarded_missing_track_ids: Vec<String> =
                                            all_track_ids
                                                .iter()
                                                .filter(|track_id| {
                                                    !already_negotiated.contains(*track_id)
                                                        && !already_pending.contains(*track_id)
                                                        && !already_forwarded.contains(*track_id)
                                                })
                                                .cloned()
                                                .collect();

                                        if !unforwarded_missing_track_ids.is_empty() {
                                            warn!(
                                                "Not retrying {} unforwarded tracks for {}: {:?}",
                                                unforwarded_missing_track_ids.len(),
                                                participant_id_for_retry,
                                                unforwarded_missing_track_ids
                                            );
                                        }

                                        if !missing_track_ids.is_empty() {
                                            info!(
                                                "🔄 Retrying for {} - {} tracks pending: {:?}",
                                                participant_id_for_retry,
                                                missing_track_ids.len(),
                                                missing_track_ids
                                            );

                                            // Send new offer including pending tracks
                                            match peer_conn_lock.create_offer_if_stable().await {
                                                Ok(Some(offer)) => {
                                                    info!(
                                                        "✓ Retry offer sent for {}",
                                                        participant_id_for_retry
                                                    );
                                                    if let Err(e) =
                                                        tx_for_retry.send(SignalingMessage::Offer {
                                                            target_id: participant_id_for_retry
                                                                .clone(),
                                                            sdp: offer.sdp,
                                                        })
                                                    {
                                                        warn!(
                                                            "Failed to queue retry offer to {}: {}",
                                                            participant_id_for_retry, e
                                                        );
                                                        return;
                                                    }

                                                    // Mark these tracks pending until the client answers this retry offer.
                                                    let mut pending = room
                                                        .pending_negotiated_tracks
                                                        .write()
                                                        .await;
                                                    for track_id in missing_track_ids {
                                                        pending
                                                            .entry(participant_id_for_retry.clone())
                                                            .or_insert_with(
                                                                std::collections::HashSet::new,
                                                            )
                                                            .insert(track_id);
                                                    }
                                                }
                                                Ok(None) => {
                                                    info!(
                                                        "⚠ Still in collision for {}, will retry on next answer",
                                                        participant_id_for_retry
                                                    );
                                                }
                                                Err(e) => {
                                                    error!(
                                                        "✗ Retry failed for {}: {}",
                                                        participant_id_for_retry, e
                                                    );
                                                }
                                            }
                                        } else {
                                            info!(
                                                "✓ All tracks negotiated to {}",
                                                participant_id_for_retry
                                            );
                                        }
                                    });
                                }
                                Err(e) => {
                                    error!("Failed to set answer for {}: {}", participant_id, e);
                                }
                            }
                        }
                    }
                }
            }
        }

        SignalingMessage::IceCandidate {
            target_id: _,
            candidate,
            sdp_mid,
            sdp_m_line_index,
        } => {
            // Client sends ICE candidate to server
            if let Some(room_id) = current_room_id {
                if let Some(room_lock) = room_repo.get_room(room_id).await {
                    let room = room_lock.read().await;

                    if !room.has_active_participant(participant_id, session_user_id) {
                        return;
                    }

                    // Get this participant's peer connection
                    if let Some(participant_conn) = room.participants.get(participant_id) {
                        if let Some(peer_conn) = participant_conn.get_peer_connection() {
                            let peer_conn_lock = peer_conn.lock().await;

                            // Add ICE candidate to peer connection
                            match peer_conn_lock
                                .add_ice_candidate(
                                    candidate.clone(),
                                    sdp_mid.clone(),
                                    sdp_m_line_index,
                                )
                                .await
                            {
                                Ok(_) => {
                                    info!(
                                        "Added ICE candidate for participant {}: typ={}, protocol={}",
                                        participant_id,
                                        ice_candidate_type(&candidate),
                                        ice_candidate_protocol(&candidate)
                                    );
                                    // Metrics: ICE candidate received
                                    counter!("sfu_ice_candidates_received_total").increment(1);
                                }
                                Err(e) => {
                                    error!(
                                        "Failed to add ICE candidate for {}: {}",
                                        participant_id, e
                                    );
                                }
                            }
                        } else {
                            warn!("No peer connection for participant {}", participant_id);
                        }
                    }
                }
            }
        }

        SignalingMessage::MediaStateChanged {
            participant_id: _,
            audio_enabled,
            video_enabled,
        } => {
            // Update participant's media state and broadcast to others
            if let Some(room_id) = current_room_id {
                if let Some(room_lock) = room_repo.get_room(room_id).await {
                    let mut room = room_lock.write().await;

                    if !room.has_active_participant(participant_id, session_user_id) {
                        return;
                    }

                    // Update the participant's stored media state
                    if let Some(participant_conn) = room.participants.get_mut(participant_id) {
                        participant_conn.participant.audio_enabled = audio_enabled;
                        participant_conn.participant.video_enabled = video_enabled;
                    }

                    info!(
                        "📢 {} toggled media: audio={}, video={}",
                        participant_id, audio_enabled, video_enabled
                    );
                    room.broadcast_except(
                        participant_id,
                        SignalingMessage::MediaStateChanged {
                            participant_id: participant_id.to_string(),
                            audio_enabled,
                            video_enabled,
                        },
                    );
                }
            }
        }

        SignalingMessage::MuteParticipant { target_id } => {
            let Some(room_id) = current_room_id else {
                return;
            };
            let Some(room_lock) = room_repo.get_room(room_id).await else {
                return;
            };
            let room = room_lock.read().await;
            if !room.has_active_participant(participant_id, session_user_id)
                || !room.can_mute(participant_id, &target_id)
            {
                return;
            }
            if !allow_sender_mute(&mut budgets.mutes) {
                warn!("Rate-limited mute from {}", participant_id);
                return;
            }
            info!(
                "🔇 {} muted {} in room {}",
                participant_id, target_id, room_id
            );
            if let Err(e) = room.send_to(
                &target_id,
                SignalingMessage::MutedBy {
                    participant_id: participant_id.to_string(),
                    participant_name: participant_name
                        .clone()
                        .unwrap_or_else(|| "Unknown".to_string()),
                },
            ) {
                warn!("Failed to send mute to {}: {}", target_id, e);
            }
        }

        SignalingMessage::SetReceiveLayer { target_id, layer } => {
            let Some(room_id) = current_room_id else {
                return;
            };
            if !budgets.receive_layers.allow(Instant::now()) {
                debug!(
                    "Dropped receive layer from {} for {}: too many choices",
                    participant_id, target_id
                );
                return;
            }
            let Some(room_lock) = room_repo.get_room(room_id).await else {
                return;
            };
            let room = room_lock.read().await;
            if !room.has_active_participant(participant_id, session_user_id) {
                return;
            }
            if room.choose_receive_layer(participant_id, &target_id, layer.target()) {
                debug!(
                    "{} receives {:?} of {} in room {}",
                    participant_id, layer, target_id, room_id
                );
            } else {
                debug!(
                    "Ignored receive layer from {} for {} in room {}",
                    participant_id, target_id, room_id
                );
            }
        }

        _ => {
            warn!("Unhandled message type from {}", participant_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{ReceiveLayerBudget, check_protocol_version};

    #[test]
    fn clients_from_before_meeting_chats_and_receive_layers_are_refused() {
        assert!(check_protocol_version(2).is_err());
        assert!(check_protocol_version(3).is_ok());
    }

    #[test]
    fn receive_layer_choices_allow_a_burst_then_a_steady_rate() {
        let start = Instant::now();
        let mut budget = ReceiveLayerBudget::new(start);

        let burst = (0..100).filter(|_| budget.allow(start)).count();
        assert_eq!(burst, 30);
        assert!(!budget.allow(start + Duration::from_millis(50)));

        // Ten more choices a second come back, up to the burst.
        let second = start + Duration::from_secs(1);
        let refilled = (0..100).filter(|_| budget.allow(second)).count();
        assert_eq!(refilled, 10);
        let much_later = start + Duration::from_secs(60);
        let full = (0..100).filter(|_| budget.allow(much_later)).count();
        assert_eq!(full, 30);
    }
}
