use crate::sfu::packet_buffer::RtpPacketBuffer;
use crate::sfu::participant::ParticipantConnection;
use crate::sfu::peer_connection::SfuPeerConnection;
use crate::sfu::simulcast::{Layer, LayerForwarder, LayerPacket, is_keyframe};
use crate::signaling::message::{
    ChatMessagePayload, ChatMessageReaction, ChatReplyPreview, SignalingMessage,
};
use metrics::counter;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{
    Arc, RwLock as StdRwLock,
    atomic::{AtomicBool, AtomicU32, Ordering},
};
use sysinfo::{Pid, System};
use tokio::sync::broadcast;
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio::time::{Duration, Instant};
use tracing::{debug, error, info, warn};
use uuid::Uuid;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use webrtc::rtcp::transport_feedbacks::transport_layer_nack::TransportLayerNack;
use webrtc::rtp_transceiver::rtp_receiver::RTCRtpReceiver;
use webrtc::rtp_transceiver::rtp_sender::RTCRtpSender;
use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;
use webrtc::track::track_local::{TrackLocal, TrackLocalWriter};
use webrtc::track::track_remote::TrackRemote;

/// Six seconds of typical video RTP gives receiver writers time to recover from short scheduling stalls.
const RTP_BROADCAST_CAPACITY: usize = 4096;
const CHAT_HISTORY_CAPACITY: usize = 500;
const ROOM_CHAT_RATE_LIMIT: usize = 50;
/// Distinct emoji one meeting chat message can collect.
const MAX_CHAT_MESSAGE_REACTIONS: usize = 20;
const ROOM_CHAT_RATE_WINDOW: Duration = Duration::from_secs(5);
const LOSS_RECOVERY_PLI_INTERVAL: Duration = Duration::from_secs(2);

/// Log current process memory usage
fn log_memory_usage(context: &str) {
    let mut sys = match System::new() {
        Ok(sys) => sys,
        Err(error) => {
            warn!("MEMORY [{}]: process info unavailable: {}", context, error);
            return;
        }
    };
    let pid = Pid::from_u32(std::process::id());
    sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);

    if let Some(process) = sys.process(pid) {
        let memory_mb = process.memory() as f64 / 1024.0 / 1024.0;
        info!("MEMORY [{}]: {:.2} MB", context, memory_mb);
    }
}

/// One simulcast layer the SFU receives for a published track.
pub struct SimulcastLayer {
    pub layer: Layer,
    /// RTP stream ID the sender gave the layer; empty when the track is not simulcast.
    pub rid: String,
    pub ssrc: u32,
}

/// Information about a track from a sender, including the peer connection for PLI forwarding
pub struct SenderTrackInfo {
    /// The first layer that arrived. Every layer shares its track ID, stream ID, kind, and codec.
    pub track: Arc<TrackRemote>,
    pub sender_peer_connection: Arc<RTCPeerConnection>,
    /// SSRC of the first layer that arrived.
    pub sender_ssrc: u32,
    /// Every layer received so far. A video without simulcast, and audio, have one.
    pub layers: Vec<SimulcastLayer>,
    /// Broadcast sender for this track's packets from all layers - new participants subscribe to this
    pub packet_broadcaster: broadcast::Sender<LayerPacket>,
}

impl Drop for SenderTrackInfo {
    fn drop(&mut self) {
        info!(
            "DROP SenderTrackInfo: ssrc={}, track_refs={}, pc_refs={}, receivers={}",
            self.sender_ssrc,
            Arc::strong_count(&self.track),
            Arc::strong_count(&self.sender_peer_connection),
            self.packet_broadcaster.receiver_count()
        );
    }
}

/// Receiver participant ID -> (source participant ID, sender) for each forwarded track.
pub type ForwardedSenders = Arc<RwLock<HashMap<String, Vec<(String, Arc<RTCRtpSender>)>>>>;

const RETIRE_OFFER_ATTEMPTS: u64 = 5;

/// A video conference room containing multiple participants
pub struct Room {
    pub id: String,
    pub participants: HashMap<String, ParticipantConnection>,
    revoked: Arc<AtomicBool>,
    denied_user_ids: Arc<StdRwLock<HashSet<Uuid>>>,
    /// Tracks being sent by each participant (participant_id -> list of track info)
    pub participant_tracks: HashMap<String, Vec<SenderTrackInfo>>,
    /// Track IDs that have been successfully negotiated to each participant.
    /// Uses track_id (not stream_id) because audio+video share same stream_id.
    pub negotiated_tracks: Arc<RwLock<HashMap<String, HashSet<String>>>>,
    /// Track IDs included in an outstanding server offer to each participant.
    /// They become negotiated only after the participant answers that offer.
    pub pending_negotiated_tracks: Arc<RwLock<HashMap<String, HashSet<String>>>>,
    /// Track IDs that have an RTP forwarding subscription to each participant.
    /// This is separate from negotiation state so retries cannot add duplicate writers.
    pub forwarded_tracks: Arc<RwLock<HashMap<String, HashSet<String>>>>,
    /// RTP senders forwarding media into each receiver's peer connection, tagged with the source
    /// participant. A source that leaves must have its senders removed from every receiver, otherwise
    /// the stale m-sections keep their msid and a rejoin with the same tracks produces duplicate
    /// a=msid lines that browsers reject.
    pub forwarded_senders: ForwardedSenders,
    chat_history: VecDeque<ChatMessagePayload>,
    last_chat_message_id: u64,
    recent_chat_messages: VecDeque<Instant>,
}

impl Room {
    pub fn new(id: String) -> Self {
        info!("Creating new room: {}", id);
        Self {
            id,
            participants: HashMap::new(),
            revoked: Arc::new(AtomicBool::new(false)),
            denied_user_ids: Arc::new(StdRwLock::new(HashSet::new())),
            participant_tracks: HashMap::new(),
            negotiated_tracks: Arc::new(RwLock::new(HashMap::new())),
            pending_negotiated_tracks: Arc::new(RwLock::new(HashMap::new())),
            forwarded_tracks: Arc::new(RwLock::new(HashMap::new())),
            forwarded_senders: Arc::new(RwLock::new(HashMap::new())),
            chat_history: VecDeque::with_capacity(CHAT_HISTORY_CAPACITY),
            last_chat_message_id: 0,
            recent_chat_messages: VecDeque::with_capacity(ROOM_CHAT_RATE_LIMIT),
        }
    }

    pub fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }

    pub(crate) fn revocation_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.revoked)
    }

    pub(crate) fn denied_user_ids(&self) -> Arc<StdRwLock<HashSet<Uuid>>> {
        Arc::clone(&self.denied_user_ids)
    }

    pub fn deny_user(&self, user_id: Uuid) {
        self.denied_user_ids
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(user_id);
    }

    pub fn is_user_denied(&self, user_id: Uuid) -> bool {
        self.denied_user_ids
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(&user_id)
    }

    pub fn has_active_participant(&self, participant_id: &str, user_id: Option<Uuid>) -> bool {
        !self.is_revoked()
            && !user_id.is_some_and(|user_id| self.is_user_denied(user_id))
            && self.participants.contains_key(participant_id)
    }

    /// A person can mute anyone else whose microphone is on. Screen shares neither mute nor get muted.
    pub fn can_mute(&self, by_id: &str, target_id: &str) -> bool {
        let person = |id: &str| {
            self.participants
                .get(id)
                .map(|conn| &conn.participant)
                .filter(|participant| participant.screen_share_of.is_none())
        };
        by_id != target_id
            && person(by_id).is_some()
            && person(target_id).is_some_and(|participant| participant.audio_enabled)
    }

    /// Add a participant to the room
    pub fn add_participant(&mut self, participant: ParticipantConnection) {
        let participant_id = participant.participant.id.clone();
        let participant_name = participant.participant.name.clone();
        let screen_share_of = participant.participant.screen_share_of.clone();

        info!(
            "Adding participant {} ({}) to room {}",
            participant_name, participant_id, self.id
        );

        self.participants
            .insert(participant_id.clone(), participant);

        // Notify all other participants about the new joiner
        self.broadcast_except(
            &participant_id,
            SignalingMessage::ParticipantJoined {
                participant_id: participant_id.clone(),
                participant_name,
                screen_share_of,
            },
        );

        log_memory_usage(&format!("after adding participant {}", participant_id));
    }

    /// Remove a participant from the room
    pub async fn remove_participant(&mut self, participant_id: &str) {
        if let Some(participant_conn) = self.participants.remove(participant_id) {
            info!(
                "Removing participant {} from room {}",
                participant_id, self.id
            );

            // Log Arc reference counts before cleanup
            if let Some(ref peer_conn) = participant_conn.peer_connection {
                info!(
                    "Participant {} peer_connection Arc strong_count={}",
                    participant_id,
                    Arc::strong_count(peer_conn)
                );
            }

            // CRITICAL: Close peer connection to stop all WebRTC tasks
            if let Some(peer_conn) = participant_conn.get_peer_connection() {
                let pc = peer_conn.lock().await;
                if let Err(e) = pc.close().await {
                    warn!(
                        "Error closing peer connection for {}: {}",
                        participant_id, e
                    );
                } else {
                    info!("Closed peer connection for {}", participant_id);
                }
            }

            // Log tracks being removed
            if let Some(tracks) = self.participant_tracks.get(participant_id) {
                info!(
                    "Participant {} has {} tracks to remove",
                    participant_id,
                    tracks.len()
                );
                for (i, track_info) in tracks.iter().enumerate() {
                    info!(
                        "  Track {}: ssrc={}, broadcaster receivers={}",
                        i,
                        track_info.sender_ssrc,
                        track_info.packet_broadcaster.receiver_count()
                    );
                }
            }

            // Remove their tracks (drops broadcast::Sender, causing receivers to stop)
            let removed_track_ids = self
                .participant_tracks
                .get(participant_id)
                .map(|tracks| {
                    tracks
                        .iter()
                        .map(|track| track.track.id().to_string())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            self.remove_participant_tracks(participant_id);

            // Clear negotiated tracks for this participant
            {
                let mut negotiated = self.negotiated_tracks.write().await;
                negotiated.remove(participant_id);
                for tracks in negotiated.values_mut() {
                    tracks.retain(|track_id| !removed_track_ids.contains(track_id));
                }
            }
            {
                let mut pending = self.pending_negotiated_tracks.write().await;
                pending.remove(participant_id);
                for tracks in pending.values_mut() {
                    tracks.retain(|track_id| !removed_track_ids.contains(track_id));
                }
            }
            {
                let mut forwarded = self.forwarded_tracks.write().await;
                forwarded.remove(participant_id);
                for tracks in forwarded.values_mut() {
                    tracks.retain(|track_id| !removed_track_ids.contains(track_id));
                }
            }
            self.retire_senders_from(participant_id).await;

            // Notify all remaining participants
            self.broadcast(SignalingMessage::ParticipantLeft {
                participant_id: participant_id.to_string(),
            });

            info!(
                "Removed participant {} from room {}, remaining participants={}",
                participant_id,
                self.id,
                self.participants.len()
            );

            log_memory_usage(&format!("after removing participant {}", participant_id));

            // participant_conn is dropped here, triggering Drop impl logging
        } else {
            warn!(
                "Tried to remove non-existent participant: {}",
                participant_id
            );
        }
    }

    pub async fn record_forwarded_sender(
        forwarded_senders: &ForwardedSenders,
        receiver_id: &str,
        source_id: &str,
        sender: Arc<RTCRtpSender>,
    ) {
        forwarded_senders
            .write()
            .await
            .entry(receiver_id.to_string())
            .or_default()
            .push((source_id.to_string(), sender));
    }

    /// Detach a departed participant's forwarded senders from every remaining receiver. The WebRTC
    /// work runs in spawned tasks so the room lock is not held across track removal and renegotiation.
    async fn retire_senders_from(&self, source_id: &str) {
        let stale = {
            let mut senders = self.forwarded_senders.write().await;
            senders.remove(source_id);
            senders
                .iter_mut()
                .filter_map(|(receiver_id, entries)| {
                    let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(entries)
                        .into_iter()
                        .partition(|(source, _)| source == source_id);
                    *entries = kept;
                    (!gone.is_empty()).then(|| {
                        let senders = gone
                            .into_iter()
                            .map(|(_, sender)| sender)
                            .collect::<Vec<_>>();
                        (receiver_id.clone(), senders)
                    })
                })
                .collect::<Vec<_>>()
        };

        for (receiver_id, senders) in stale {
            let Some(receiver) = self.participants.get(&receiver_id) else {
                continue;
            };
            let Some(peer_conn) = receiver.get_peer_connection() else {
                continue;
            };
            let signaling = receiver.sender.clone();
            tokio::spawn(Self::retire_forwarded_senders(
                peer_conn,
                signaling,
                receiver_id,
                senders,
            ));
        }
    }

    async fn retire_forwarded_senders(
        peer_conn: Arc<Mutex<SfuPeerConnection>>,
        signaling: mpsc::UnboundedSender<SignalingMessage>,
        receiver_id: String,
        senders: Vec<Arc<RTCRtpSender>>,
    ) {
        {
            let peer_conn_lock = peer_conn.lock().await;
            let pc = peer_conn_lock.get_peer_connection();
            for transceiver in pc.get_transceivers().await {
                let sender = transceiver.sender().await;
                if !senders.iter().any(|retired| Arc::ptr_eq(retired, &sender)) {
                    continue;
                }
                if let Err(e) = pc.remove_track(&sender).await {
                    warn!(
                        "Failed to remove departed track from {}: {}",
                        receiver_id, e
                    );
                }
                // add_track reuses a live transceiver whose original track ID matches, and a stopped sender
                // cannot bind a new track. Stopping the transceiver rejects its m-line, so a rejoin with
                // the same tracks gets a fresh transceiver.
                if let Err(e) = transceiver.stop().await {
                    warn!(
                        "Failed to stop departed transceiver for {}: {}",
                        receiver_id, e
                    );
                }
            }
        }

        // Tell the receiver its m-sections went inactive; retry while another negotiation is in flight.
        for attempt in 1..=RETIRE_OFFER_ATTEMPTS {
            let result = peer_conn.lock().await.create_offer_if_stable().await;
            match result {
                Ok(Some(offer)) => {
                    if let Err(e) = signaling.send(SignalingMessage::Offer {
                        target_id: receiver_id.clone(),
                        sdp: offer.sdp,
                    }) {
                        warn!(
                            "Failed to queue track-removal offer to {}: {}",
                            receiver_id, e
                        );
                    } else {
                        info!(
                            "Sent track-removal offer to {} ({} tracks)",
                            receiver_id,
                            senders.len()
                        );
                    }
                    return;
                }
                Ok(None) => {
                    tokio::time::sleep(std::time::Duration::from_millis(250 * attempt)).await;
                }
                Err(e) => {
                    error!(
                        "Track-removal renegotiation failed for {}: {}",
                        receiver_id, e
                    );
                    return;
                }
            }
        }
        warn!(
            "Gave up sending track-removal offer to {} after collision retries",
            receiver_id
        );
    }

    /// Get participant count
    pub fn participant_count(&self) -> usize {
        self.participants.len()
    }

    async fn track_is_negotiated_or_pending(
        negotiated_tracks: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
        pending_negotiated_tracks: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
        participant_id: &str,
        track_id: &str,
    ) -> bool {
        {
            let negotiated = negotiated_tracks.read().await;
            if negotiated
                .get(participant_id)
                .map(|tracks| tracks.contains(track_id))
                .unwrap_or(false)
            {
                return true;
            }
        }

        let pending = pending_negotiated_tracks.read().await;
        pending
            .get(participant_id)
            .map(|tracks| tracks.contains(track_id))
            .unwrap_or(false)
    }

    pub async fn reserve_forwarded_track(
        forwarded_tracks: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
        participant_id: &str,
        track_id: &str,
    ) -> bool {
        let mut forwarded = forwarded_tracks.write().await;
        let tracks = forwarded
            .entry(participant_id.to_string())
            .or_insert_with(HashSet::new);

        if tracks.contains(track_id) {
            return false;
        }

        tracks.insert(track_id.to_string());
        true
    }

    pub async fn release_forwarded_track(
        forwarded_tracks: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
        participant_id: &str,
        track_id: &str,
    ) {
        let mut forwarded = forwarded_tracks.write().await;
        if let Some(tracks) = forwarded.get_mut(participant_id) {
            tracks.remove(track_id);
            if tracks.is_empty() {
                forwarded.remove(participant_id);
            }
        }
    }

    /// Undoes a forwarding subscription made after its publisher or receiver left the room, whose cleanup may
    /// already have run: frees the track ID so a rejoin with the same tracks is forwarded again, and removes the
    /// sender. Returns whether the caller must retire the sender, which is false when the room already took it.
    pub async fn withdraw_subscription(
        forwarded_tracks: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
        forwarded_senders: &ForwardedSenders,
        receiver_id: &str,
        track_id: &str,
        sender: &Arc<RTCRtpSender>,
    ) -> bool {
        Self::release_forwarded_track(forwarded_tracks, receiver_id, track_id).await;
        let mut senders = forwarded_senders.write().await;
        let Some(entries) = senders.get_mut(receiver_id) else {
            return false;
        };
        let before = entries.len();
        entries.retain(|(_, recorded)| !Arc::ptr_eq(recorded, sender));
        let removed = entries.len() != before;
        if entries.is_empty() {
            senders.remove(receiver_id);
        }
        removed
    }

    /// Check if room is empty
    pub fn is_empty(&self) -> bool {
        self.participants.is_empty()
    }

    /// Keep recent chat attached to the active room for participants who join later.
    pub fn allow_chat_message(&mut self) -> bool {
        let now = Instant::now();
        while self
            .recent_chat_messages
            .front()
            .is_some_and(|sent_at| now.duration_since(*sent_at) >= ROOM_CHAT_RATE_WINDOW)
        {
            self.recent_chat_messages.pop_front();
        }
        if self.recent_chat_messages.len() >= ROOM_CHAT_RATE_LIMIT {
            return false;
        }
        self.recent_chat_messages.push_back(now);
        true
    }

    /// Stores a message under the next room-scoped ID and returns it as recorded.
    pub fn record_chat_message(&mut self, mut message: ChatMessagePayload) -> ChatMessagePayload {
        self.last_chat_message_id += 1;
        message.id = self.last_chat_message_id;
        if self.chat_history.len() == CHAT_HISTORY_CAPACITY {
            self.chat_history.pop_front();
        }
        self.chat_history.push_back(message.clone());
        message
    }

    /// Quote of a message still in the room's history.
    pub fn chat_reply_preview(&self, message_id: u64) -> Option<ChatReplyPreview> {
        self.chat_history
            .iter()
            .find(|message| message.id == message_id)
            .map(|message| ChatReplyPreview {
                id: message.id,
                participant_id: message.participant_id.clone(),
                participant_name: message.participant_name.clone(),
                message: crate::social::messages::services::excerpt(&message.message),
            })
    }

    /// Adds the participant's reaction, or removes it when they already reacted with the emoji. Returns
    /// the message's reactions after the change, or `None` when nothing changed.
    pub fn toggle_chat_reaction(
        &mut self,
        message_id: u64,
        participant_id: &str,
        emoji: &str,
    ) -> Option<Vec<ChatMessageReaction>> {
        let message = self
            .chat_history
            .iter_mut()
            .find(|message| message.id == message_id)?;
        match message
            .reactions
            .iter()
            .position(|reaction| reaction.emoji == emoji)
        {
            Some(index) => {
                let reaction = &mut message.reactions[index];
                match reaction
                    .participant_ids
                    .iter()
                    .position(|id| id == participant_id)
                {
                    Some(reactor) => {
                        reaction.participant_ids.remove(reactor);
                        if reaction.participant_ids.is_empty() {
                            message.reactions.remove(index);
                        }
                    }
                    None => reaction.participant_ids.push(participant_id.to_string()),
                }
            }
            None if message.reactions.len() < MAX_CHAT_MESSAGE_REACTIONS => {
                message.reactions.push(ChatMessageReaction {
                    emoji: emoji.to_string(),
                    participant_ids: vec![participant_id.to_string()],
                });
            }
            None => return None,
        }
        Some(message.reactions.clone())
    }

    pub fn chat_history(&self) -> Vec<ChatMessagePayload> {
        self.chat_history.iter().cloned().collect()
    }

    /// Broadcast a message to all participants in the room
    pub fn broadcast(&self, message: SignalingMessage) {
        for (id, participant) in &self.participants {
            if let Err(e) = participant.send(message.clone()) {
                warn!("Failed to send message to participant {}: {}", id, e);
            }
        }
    }

    /// Broadcast a message to all participants except one
    pub fn broadcast_except(&self, exclude_id: &str, message: SignalingMessage) {
        for (id, participant) in &self.participants {
            if id != exclude_id {
                if let Err(e) = participant.send(message.clone()) {
                    warn!("Failed to send message to participant {}: {}", id, e);
                }
            }
        }
    }

    /// Send a message to a specific participant
    pub fn send_to(&self, target_id: &str, message: SignalingMessage) -> Result<(), String> {
        self.participants
            .get(target_id)
            .ok_or_else(|| format!("Participant {} not found", target_id))?
            .send(message)
    }

    /// Get list of all participant IDs and names
    pub fn get_participants_info(&self) -> Vec<(String, String)> {
        self.participants
            .iter()
            .map(|(id, conn)| (id.clone(), conn.participant.name.clone()))
            .collect()
    }

    /// Get list of all participants with their media states
    pub fn get_participants_with_media_state(
        &self,
    ) -> Vec<(String, String, bool, bool, Option<String>)> {
        self.participants
            .iter()
            .map(|(id, conn)| {
                (
                    id.clone(),
                    conn.participant.name.clone(),
                    conn.participant.audio_enabled,
                    conn.participant.video_enabled,
                    conn.participant.screen_share_of.clone(),
                )
            })
            .collect()
    }

    /// Whether media from `sender_id` goes to `receiver_id`. Screen shares only send, and a presenter
    /// already sees their own screen locally, so neither receives those forwards.
    pub fn should_forward(&self, sender_id: &str, receiver_id: &str) -> bool {
        if sender_id == receiver_id {
            return false;
        }
        let screen_share_of = |id: &str| {
            self.participants
                .get(id)
                .and_then(|conn| conn.participant.screen_share_of.as_deref())
        };
        screen_share_of(receiver_id).is_none() && screen_share_of(sender_id) != Some(receiver_id)
    }

    /// Screen shares a presenter started, which end when the presenter leaves.
    pub fn screen_shares_of(&self, owner_id: &str) -> Vec<String> {
        self.participants
            .iter()
            .filter(|(_, conn)| conn.participant.screen_share_of.as_deref() == Some(owner_id))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Register a track from a participant. Returns the work that forwards it to the other participants, which
    /// the caller runs after releasing the room lock; a later simulcast layer of a known track returns nothing.
    pub fn handle_incoming_track(
        &mut self,
        participant_id: &str,
        track: Arc<TrackRemote>,
        _receiver: Arc<RTCRtpReceiver>,
        sender_peer_connection: Arc<RTCPeerConnection>,
    ) -> Option<TrackForwarding> {
        let track_kind = track.kind();
        let track_id = track.stream_id();
        let sender_ssrc = track.ssrc();
        let layer = SimulcastLayer {
            layer: Layer::from_rid(track.rid()),
            rid: track.rid().to_string(),
            ssrc: sender_ssrc,
        };

        info!(
            "Room {}: Participant {} sent {} track (stream_id: {}, ssrc: {}, rid: {:?})",
            self.id, participant_id, track_kind, track_id, sender_ssrc, layer.rid
        );

        // Later simulcast layers of a track join its broadcast; receivers already have the track, so
        // nothing is negotiated again.
        if let Some(existing) = self
            .participant_tracks
            .get_mut(participant_id)
            .and_then(|tracks| {
                tracks
                    .iter_mut()
                    .find(|info| info.track.id() == track.id() && info.track.kind() == track_kind)
            })
        {
            Self::spawn_layer_reader(
                track,
                layer.layer,
                existing.packet_broadcaster.clone(),
                participant_id.to_string(),
            );
            existing.layers.push(layer);
            return None;
        }

        // Create broadcast channel for this track - ONE reader per layer broadcasts to ALL receivers
        let (packet_tx, _) = broadcast::channel::<LayerPacket>(RTP_BROADCAST_CAPACITY);

        // Store the track info including broadcaster for late joiners
        let first_layer = layer.layer;
        let track_info = SenderTrackInfo {
            track: Arc::clone(&track),
            sender_peer_connection: Arc::clone(&sender_peer_connection),
            sender_ssrc,
            layers: vec![layer],
            packet_broadcaster: packet_tx.clone(),
        };

        self.participant_tracks
            .entry(participant_id.to_string())
            .or_insert_with(Vec::new)
            .push(track_info);

        // ALWAYS spawn the reader task - even if there are no receivers yet
        // Late joiners will subscribe to the broadcast channel
        Self::spawn_layer_reader(
            Arc::clone(&track),
            first_layer,
            packet_tx.clone(),
            participant_id.to_string(),
        );

        Some(self.plan_forwarding(participant_id, track, sender_peer_connection, packet_tx))
    }

    /// Reads one layer of a published track and broadcasts its packets to every receiver's writer. The
    /// sender's MID and RID header extensions are removed: a receiver's m-section has its own MID, and a stale
    /// RID would make the browser look for a simulcast stream it does not receive.
    fn spawn_layer_reader(
        track: Arc<TrackRemote>,
        layer: Layer,
        packet_tx: broadcast::Sender<LayerPacket>,
        from_id: String,
    ) {
        let track_kind = track.kind();
        let is_video = track_kind == webrtc::rtp_transceiver::rtp_codec::RTPCodecType::Video;
        let mime_type = track.codec().capability.mime_type;
        let ssrc = track.ssrc();
        let sender_extension_ids: Vec<u8> = track
            .params()
            .header_extensions
            .iter()
            .filter(|extension| {
                extension.uri == webrtc::sdp::extmap::SDES_MID_URI
                    || extension.uri == webrtc::sdp::extmap::SDES_RTP_STREAM_ID_URI
                    || extension.uri == webrtc::sdp::extmap::SDES_REPAIR_RTP_STREAM_ID_URI
            })
            .filter_map(|extension| u8::try_from(extension.id).ok())
            .collect();

        tokio::spawn(async move {
            let mut packet_count = 0u64;

            loop {
                match track.read_rtp().await {
                    Ok((mut rtp_packet, _)) => {
                        packet_count += 1;

                        if packet_count % 500 == 0 {
                            info!(
                                "Read {} {} packets FROM {} ({:?})",
                                packet_count, track_kind, from_id, layer
                            );
                        }

                        for id in &sender_extension_ids {
                            let _ = rtp_packet.header.del_extension(*id);
                        }
                        let keyframe = !is_video || is_keyframe(&mime_type, &rtp_packet.payload);

                        // Broadcast to all receivers (including future late joiners)
                        // With broadcast channel, this will succeed even with 0 receivers
                        let _ = packet_tx.send(LayerPacket {
                            layer,
                            ssrc,
                            keyframe,
                            packet: rtp_packet,
                        });
                    }
                    Err(_) => {
                        if packet_count == 0 {
                            warn!(
                                "✗ No packets for {} FROM {} ({:?})",
                                track_kind, from_id, layer
                            );
                        }
                        break;
                    }
                }
            }

            info!(
                "Reader task ended: {} {} packets FROM {} ({:?})",
                packet_count, track_kind, from_id, layer
            );
        });
    }

    /// Collects what forwarding a new track needs while the room lock is held: the receivers, their peer
    /// connections, and the shared negotiation state. The WebRTC calls run later in `TrackForwarding::run`.
    fn plan_forwarding(
        &self,
        sender_id: &str,
        track: Arc<TrackRemote>,
        sender_peer_connection: Arc<RTCPeerConnection>,
        packet_tx: broadcast::Sender<LayerPacket>,
    ) -> TrackForwarding {
        let stream_id = track.stream_id();
        let sender_name = self
            .participants
            .get(sender_id)
            .map(|p| p.participant.name.clone())
            .unwrap_or_else(|| "Unknown".to_string());

        let mut receivers = Vec::new();
        for (participant_id, participant_conn) in &self.participants {
            if !self.should_forward(sender_id, participant_id) {
                continue;
            }

            // Send StreamOwner message BEFORE adding track so client knows the mapping
            let _ = participant_conn.send(SignalingMessage::StreamOwner {
                stream_id: stream_id.clone(),
                participant_id: sender_id.to_string(),
                participant_name: sender_name.clone(),
            });

            if let Some(peer_conn) = participant_conn.get_peer_connection() {
                receivers.push(ForwardingReceiver {
                    participant_id: participant_id.clone(),
                    peer_conn,
                    signaling: participant_conn.sender.clone(),
                    // Stops writer tasks when the receiver disconnects
                    shutdown_rx: participant_conn.get_shutdown_receiver(),
                });
            }
        }

        TrackForwarding {
            sender_id: sender_id.to_string(),
            publisher_shutdown_rx: self
                .participants
                .get(sender_id)
                .map(ParticipantConnection::get_shutdown_receiver),
            track,
            sender_peer_connection,
            packet_tx,
            receivers,
            forwarded_tracks: Arc::clone(&self.forwarded_tracks),
            forwarded_senders: Arc::clone(&self.forwarded_senders),
            pending_negotiated_tracks: Arc::clone(&self.pending_negotiated_tracks),
            negotiated_tracks: Arc::clone(&self.negotiated_tracks),
        }
    }

    /// Create a local track for forwarding a remote track
    pub async fn create_forwarding_track(
        remote_track: &Arc<TrackRemote>,
        source_participant_id: &str,
    ) -> Result<Arc<TrackLocalStaticRTP>, String> {
        let codec = remote_track.codec();
        // A participant who rejoins with the same camera keeps its track IDs, and departed m-sections keep
        // their msid, so the source session is part of the ID to avoid duplicate a=msid lines. The prefix
        // keeps the ID within the 64-character msid limit.
        let source_tag = &source_participant_id[..source_participant_id.len().min(8)];

        let local_track = TrackLocalStaticRTP::new(
            codec.capability,
            format!("forwarded-{}-{}", source_tag, remote_track.id()),
            remote_track.stream_id(),
        );

        Ok(Arc::new(local_track))
    }

    /// Subscribe a participant to a track's broadcast: spawns the writer that forwards one layer into the
    /// participant's local track, and the RTCP handler for that forwarding path.
    /// shutdown_rx is used to detect when the receiver disconnects
    pub fn subscribe_new_participant_to_track(
        local_track: Arc<TrackLocalStaticRTP>,
        rtp_sender: Arc<RTCRtpSender>,
        packet_broadcaster: &broadcast::Sender<LayerPacket>,
        sender_peer_connection: Arc<RTCPeerConnection>,
        sender_ssrc: u32,
        local_ssrc: u32,
        clock_rate: u32,
        from_participant: String,
        to_participant: String,
        track_kind: webrtc::rtp_transceiver::rtp_codec::RTPCodecType,
        mut shutdown_rx: tokio::sync::watch::Receiver<()>,
    ) {
        let mut packet_rx = packet_broadcaster.subscribe();
        let from_id = from_participant.clone();
        let to_id = to_participant.clone();
        let kind = track_kind;
        // SSRC of the layer this path forwards now; the receiver's keyframe requests go to it.
        let source_ssrc = Arc::new(AtomicU32::new(sender_ssrc));

        // Create packet buffer for this receiver
        let packet_buffer = Arc::new(RtpPacketBuffer::new());
        let buffer_for_rtcp = Arc::clone(&packet_buffer);
        let local_track_for_rtcp = Arc::clone(&local_track);

        // Spawn RTCP feedback handler with shutdown signal
        let rtp_sender_clone = Arc::clone(&rtp_sender);
        let sender_pc_clone = Arc::clone(&sender_peer_connection);
        let source_ssrc_for_rtcp = Arc::clone(&source_ssrc);
        let from_id_clone = from_id.clone();
        let to_id_clone = to_id.clone();
        let rtcp_shutdown_rx = shutdown_rx.clone();

        tokio::spawn(async move {
            Self::handle_rtcp_feedback(
                rtp_sender_clone,
                sender_pc_clone,
                source_ssrc_for_rtcp,
                from_id_clone,
                to_id_clone,
                kind,
                local_track_for_rtcp,
                buffer_for_rtcp,
                local_ssrc,
                rtcp_shutdown_rx,
            )
            .await;
        });

        // Writer task: receives every layer from the broadcast, forwards the selected one to the local track
        // Uses select! to also listen for receiver disconnect signal
        tokio::spawn(async move {
            let mut forwarder = LayerForwarder::new(clock_rate);
            let mut packet_count = 0u64;
            let mut write_error_count = 0u64;
            let exit_reason: &str;

            loop {
                tokio::select! {
                    // Check if the receiver has disconnected
                    _ = shutdown_rx.changed() => {
                        exit_reason = "receiver disconnected";
                        break;
                    }
                    // Receive packet from broadcast channel
                    result = packet_rx.recv() => {
                        match result {
                            Ok(layer_packet) => {
                                let forwarding = forwarder.forward(&layer_packet, std::time::Instant::now());
                                if let Some(ssrc) = forwarding.keyframe_request {
                                    Self::send_pli_to_sender(
                                        &sender_peer_connection,
                                        ssrc,
                                        &from_id,
                                        &to_id,
                                        "layer-switch",
                                    )
                                    .await;
                                }
                                let Some(mut rtp_packet) = forwarding.packet else {
                                    continue;
                                };
                                if let Some(ssrc) = forwarder.source_ssrc() {
                                    source_ssrc.store(ssrc, Ordering::Relaxed);
                                }
                                packet_count += 1;

                                if packet_count % 500 == 0 {
                                    info!("Forwarded {} {} packets {} → {} ({:?})", packet_count, kind, from_id, to_id, layer_packet.layer);
                                }

                                // Rewrite SSRC for this receiver
                                rtp_packet.header.ssrc = local_ssrc;

                                // Store in buffer for NACK retransmission
                                packet_buffer.store(&rtp_packet).await;

                                // Write to local track
                                if let Err(e) = local_track.write_rtp(&rtp_packet).await {
                                    write_error_count += 1;
                                    // Log first error and then every 100th
                                    if write_error_count == 1 || write_error_count % 100 == 0 {
                                        warn!("Write error #{} {} → {}: {}", write_error_count, from_id, to_id, e);
                                    }
                                    // Break after 10 consecutive errors
                                    if write_error_count >= 10 {
                                        exit_reason = "write_rtp errors";
                                        break;
                                    }
                                } else {
                                    // Reset error count on successful write
                                    write_error_count = 0;
                                }
                            }
                            Err(broadcast::error::RecvError::Closed) => {
                                exit_reason = "broadcast channel closed (sender disconnected)";
                                break;
                            }
                            Err(broadcast::error::RecvError::Lagged(n)) => {
                                counter!("sfu_rtp_forwarding_lagged_packets_total", "media_kind" => kind.to_string()).increment(n);
                                warn!("Receiver {} lagged {} packets from {}", to_id, n, from_id);
                                // Skip stale media. The receiver's NACK/PLI path requests a fresh keyframe.
                                packet_rx = packet_rx.resubscribe();
                            }
                        }
                    }
                }
            }

            info!(
                "Writer task ended: {} {} packets {} → {} [reason: {}]",
                packet_count, kind, from_id, to_id, exit_reason
            );
        });
    }

    /// Handle RTCP feedback from receivers and forward PLI/NACK to the original sender
    async fn send_pli_to_sender(
        sender_peer_connection: &Arc<RTCPeerConnection>,
        sender_ssrc: u32,
        from_participant: &str,
        to_participant: &str,
        reason: &str,
    ) -> bool {
        let pli = PictureLossIndication {
            sender_ssrc: 0,
            media_ssrc: sender_ssrc,
        };

        if let Err(e) = sender_peer_connection.write_rtcp(&[Box::new(pli)]).await {
            error!(
                "Failed to send {} PLI to sender {} for receiver {}: {}",
                reason, from_participant, to_participant, e
            );
            false
        } else {
            true
        }
    }

    async fn handle_rtcp_feedback(
        rtp_sender: Arc<RTCRtpSender>,
        sender_peer_connection: Arc<RTCPeerConnection>,
        source_ssrc: Arc<AtomicU32>,
        from_participant: String,
        to_participant: String,
        track_kind: webrtc::rtp_transceiver::rtp_codec::RTPCodecType,
        local_track: Arc<TrackLocalStaticRTP>,
        packet_buffer: Arc<RtpPacketBuffer>,
        local_ssrc: u32,
        mut shutdown_rx: tokio::sync::watch::Receiver<()>,
    ) {
        let mut pli_count = 0u64;
        let mut nack_count = 0u64;
        let mut retransmit_count = 0u64;
        let mut nack_miss_count = 0u64;
        let mut last_receiver_pli: Option<Instant> = None;
        let mut last_loss_recovery_pli: Option<Instant> = None;
        let exit_reason: &str;

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    exit_reason = "receiver disconnected";
                    break;
                }
                result = rtp_sender.read_rtcp() => {
                    match result {
                        Ok((rtcp_packets, _)) => {
                            for packet in rtcp_packets {
                                if packet.as_any().downcast_ref::<PictureLossIndication>().is_some() {
                                    pli_count += 1;
                                    if pli_count == 1 || pli_count % 50 == 0 {
                                        info!(
                                            "Received PLI #{} for {} track FROM {} (forwarding to sender {})",
                                            pli_count, track_kind, to_participant, from_participant
                                        );
                                    }

                                    let should_forward_pli = last_receiver_pli
                                        .map(|last_sent| last_sent.elapsed() >= LOSS_RECOVERY_PLI_INTERVAL)
                                        .unwrap_or(true);

                                    if should_forward_pli
                                        && Self::send_pli_to_sender(
                                            &sender_peer_connection,
                                            source_ssrc.load(Ordering::Relaxed),
                                            &from_participant,
                                            &to_participant,
                                            "receiver-requested",
                                        ).await
                                    {
                                        last_receiver_pli = Some(Instant::now());
                                    }
                                }
                                else if let Some(nack) = packet.as_any().downcast_ref::<TransportLayerNack>() {
                                    nack_count += 1;

                                    let mut requested_seqs = Vec::new();
                                    for nack_pair in &nack.nacks {
                                        requested_seqs.push(nack_pair.packet_id);

                                        let mut bitmask = nack_pair.lost_packets;
                                        for i in 1..=16u16 {
                                            if bitmask & 1 == 1 {
                                                requested_seqs.push(nack_pair.packet_id.wrapping_add(i));
                                            }
                                            bitmask >>= 1;
                                        }
                                    }

                                    if nack_count == 1 || nack_count % 50 == 0 {
                                        info!(
                                            "Received NACK #{} for {} packets ({:?}) FROM {} - retransmitting",
                                            nack_count,
                                            requested_seqs.len(),
                                            &requested_seqs[..requested_seqs.len().min(5)],
                                            to_participant
                                        );
                                    }

                                    for seq in requested_seqs {
                                        if let Some(packet) = packet_buffer.get(seq).await {
                                            if packet.header.ssrc == local_ssrc {
                                                if let Err(e) = local_track.write_rtp(&packet).await {
                                                    error!("Failed to retransmit packet {}: {}", seq, e);
                                                } else {
                                                    retransmit_count += 1;
                                                }
                                            }
                                        } else {
                                            nack_miss_count += 1;
                                            if nack_miss_count == 1 || nack_miss_count % 50 == 0 {
                                                warn!(
                                                    "NACK miss #{} for packet {} on {} track {} → {}",
                                                    nack_miss_count, seq, track_kind, from_participant, to_participant
                                                );
                                            }

                                            if track_kind == webrtc::rtp_transceiver::rtp_codec::RTPCodecType::Video {
                                                let should_send_pli = last_loss_recovery_pli
                                                    .map(|last_sent| last_sent.elapsed() >= LOSS_RECOVERY_PLI_INTERVAL)
                                                    .unwrap_or(true);

                                                if should_send_pli
                                                    && Self::send_pli_to_sender(
                                                        &sender_peer_connection,
                                                        source_ssrc.load(Ordering::Relaxed),
                                                        &from_participant,
                                                        &to_participant,
                                                        "nack-miss",
                                                    ).await
                                                {
                                                    last_loss_recovery_pli = Some(Instant::now());
                                                    info!(
                                                        "Requested video keyframe after unrecoverable packet loss {} → {}",
                                                        from_participant, to_participant
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            exit_reason = "read_rtcp error";
                            break;
                        }
                    }
                }
            }
        }

        info!(
            "RTCP handler ended: {} PLIs, {} NACKs, {} retransmissions {} → {} [reason: {}]",
            pli_count, nack_count, retransmit_count, to_participant, from_participant, exit_reason
        );
    }

    /// Remove all tracks for a participant (called when they leave)
    /// This drops the broadcast::Sender for each track, which causes all
    /// receiver tasks (writer tasks) to get a Closed error and terminate.
    pub fn remove_participant_tracks(&mut self, participant_id: &str) {
        if let Some(tracks) = self.participant_tracks.remove(participant_id) {
            let track_count = tracks.len();

            // Explicitly drop each track info to release broadcast senders
            // When the last sender is dropped, all receivers will get Closed error
            for track_info in tracks {
                // Log before dropping
                debug!(
                    "Room {}: Dropping track (ssrc: {}) for participant {}",
                    self.id, track_info.sender_ssrc, participant_id
                );
                // track_info is dropped here, including packet_broadcaster (broadcast::Sender)
                drop(track_info);
            }

            info!(
                "Room {}: Removed {} tracks for participant {} (broadcast channels closed)",
                self.id, track_count, participant_id
            );
        }
    }
}

/// A receiver of a newly published track, captured under the room lock.
pub struct ForwardingReceiver {
    participant_id: String,
    peer_conn: Arc<Mutex<SfuPeerConnection>>,
    signaling: mpsc::UnboundedSender<SignalingMessage>,
    shutdown_rx: tokio::sync::watch::Receiver<()>,
}

impl ForwardingReceiver {
    fn has_left(&self) -> bool {
        self.shutdown_rx.has_changed().is_err()
    }
}

/// Forwarding of a newly published track to the receivers in the room when it arrived. `Room::handle_incoming_track`
/// returns it so the caller can release the room lock before these WebRTC calls run.
pub struct TrackForwarding {
    sender_id: String,
    /// Fires when the publisher leaves; `None` when it had already left.
    publisher_shutdown_rx: Option<tokio::sync::watch::Receiver<()>>,
    track: Arc<TrackRemote>,
    sender_peer_connection: Arc<RTCPeerConnection>,
    packet_tx: broadcast::Sender<LayerPacket>,
    receivers: Vec<ForwardingReceiver>,
    forwarded_tracks: Arc<RwLock<HashMap<String, HashSet<String>>>>,
    forwarded_senders: ForwardedSenders,
    pending_negotiated_tracks: Arc<RwLock<HashMap<String, HashSet<String>>>>,
    negotiated_tracks: Arc<RwLock<HashMap<String, HashSet<String>>>>,
}

impl TrackForwarding {
    /// Whether the publisher or this receiver left the room; the room then clears their forwarding state, so
    /// this run must not add to it.
    fn either_left(&self, receiver: &ForwardingReceiver) -> bool {
        receiver.has_left()
            || self
                .publisher_shutdown_rx
                .as_ref()
                .is_none_or(|shutdown_rx| shutdown_rx.has_changed().is_err())
    }

    /// Adds the track to each receiver's peer connection, renegotiates, and starts one writer per receiver.
    /// A receiver that left meanwhile has a closed peer connection and a fired shutdown signal, so its add or
    /// writer fails and stops.
    pub async fn run(self) {
        let track_kind = self.track.kind();
        let sender_ssrc = self.track.ssrc();
        let original_track_id = self.track.id().to_string();
        let mut subscriptions: Vec<(
            String,
            Arc<TrackLocalStaticRTP>,
            Arc<RTCRtpSender>,
            u32,
            tokio::sync::watch::Receiver<()>,
        )> = Vec::new();

        for receiver in &self.receivers {
            let participant_id = &receiver.participant_id;
            let peer_conn = &receiver.peer_conn;
            // The room drops a departed participant's shutdown sender; its bookkeeping is already cleared.
            if self.either_left(receiver) {
                continue;
            }
            if !Room::reserve_forwarded_track(
                &self.forwarded_tracks,
                participant_id,
                &original_track_id,
            )
            .await
            {
                info!(
                    "Skipping duplicate forwarding subscription for {} track {} {} → {}",
                    track_kind, original_track_id, self.sender_id, participant_id
                );
                continue;
            }

            let peer_conn_lock = peer_conn.lock().await;
            let pc = peer_conn_lock.get_peer_connection();

            match Room::create_forwarding_track(&self.track, &self.sender_id).await {
                Ok(local_track) => {
                    match pc
                        .add_track(Arc::clone(&local_track) as Arc<dyn TrackLocal + Send + Sync>)
                        .await
                    {
                        Ok(rtp_sender) => {
                            // Get the local SSRC for this sender
                            let local_ssrc =
                                match rtp_sender.get_parameters().await.encodings.first() {
                                    Some(encoding) => encoding.ssrc,
                                    None => {
                                        error!(
                                            "No SSRC found for RTP sender to {}",
                                            participant_id
                                        );
                                        continue;
                                    }
                                };

                            info!(
                                "Created forwarding subscription: {} track={} ssrc={} local_ssrc={} {} → {}",
                                track_kind,
                                original_track_id,
                                sender_ssrc,
                                local_ssrc,
                                self.sender_id,
                                participant_id
                            );

                            Room::record_forwarded_sender(
                                &self.forwarded_senders,
                                participant_id,
                                &self.sender_id,
                                Arc::clone(&rtp_sender),
                            )
                            .await;
                            // Recorded first, so either the room's cleanup or this check sees the sender.
                            if self.either_left(receiver) {
                                let must_retire = Room::withdraw_subscription(
                                    &self.forwarded_tracks,
                                    &self.forwarded_senders,
                                    participant_id,
                                    &original_track_id,
                                    &rtp_sender,
                                )
                                .await;
                                if must_retire && !receiver.has_left() {
                                    tokio::spawn(Room::retire_forwarded_senders(
                                        Arc::clone(peer_conn),
                                        receiver.signaling.clone(),
                                        participant_id.clone(),
                                        vec![rtp_sender],
                                    ));
                                }
                                continue;
                            }
                            subscriptions.push((
                                participant_id.clone(),
                                local_track,
                                rtp_sender,
                                local_ssrc,
                                receiver.shutdown_rx.clone(),
                            ));

                            // Send PLI for video tracks to ensure immediate keyframe delivery
                            if track_kind == webrtc::rtp_transceiver::rtp_codec::RTPCodecType::Video
                            {
                                let pli = PictureLossIndication {
                                    sender_ssrc: 0,
                                    media_ssrc: sender_ssrc,
                                };
                                if let Err(e) = self
                                    .sender_peer_connection
                                    .write_rtcp(&[Box::new(pli)])
                                    .await
                                {
                                    error!(
                                        "Failed to send PLI to {} for {}: {}",
                                        self.sender_id, participant_id, e
                                    );
                                } else {
                                    info!(
                                        "Sent PLI to {} for receiver {}",
                                        self.sender_id, participant_id
                                    );
                                }
                            }

                            // Renegotiate
                            let peer_conn_for_renego = Arc::clone(&peer_conn);
                            let participant_conn_sender = receiver.signaling.clone();
                            let participant_id_for_renego = participant_id.clone();
                            let track_id = original_track_id.clone();
                            let pending_negotiated_tracks =
                                Arc::clone(&self.pending_negotiated_tracks);
                            let negotiated_tracks = Arc::clone(&self.negotiated_tracks);

                            tokio::spawn(async move {
                                let mut offer_result = None;
                                for attempt in 1..=5 {
                                    if Room::track_is_negotiated_or_pending(
                                        &negotiated_tracks,
                                        &pending_negotiated_tracks,
                                        &participant_id_for_renego,
                                        &track_id,
                                    )
                                    .await
                                    {
                                        info!(
                                            "Skipping stale renegotiation retry for {} track {} to {}; already pending or negotiated",
                                            track_kind, track_id, participant_id_for_renego
                                        );
                                        return;
                                    }

                                    let peer_conn_lock = peer_conn_for_renego.lock().await;
                                    let result = peer_conn_lock.create_offer_if_stable().await;
                                    drop(peer_conn_lock);

                                    match result {
                                        Ok(Some(offer)) => {
                                            offer_result = Some(Ok(offer));
                                            break;
                                        }
                                        Ok(None) => {
                                            info!(
                                                "Collision for {} track to {} - retry attempt {}",
                                                track_kind, participant_id_for_renego, attempt
                                            );
                                            tokio::time::sleep(std::time::Duration::from_millis(
                                                250 * attempt,
                                            ))
                                            .await;
                                        }
                                        Err(e) => {
                                            offer_result = Some(Err(e));
                                            break;
                                        }
                                    }
                                }

                                match offer_result {
                                    Some(Ok(offer)) => {
                                        if let Err(e) =
                                            participant_conn_sender.send(SignalingMessage::Offer {
                                                target_id: participant_id_for_renego.clone(),
                                                sdp: offer.sdp,
                                            })
                                        {
                                            warn!(
                                                "Failed to queue renegotiation offer to {}: {}",
                                                participant_id_for_renego, e
                                            );
                                            return;
                                        }
                                        let mut pending = pending_negotiated_tracks.write().await;
                                        pending
                                            .entry(participant_id_for_renego.clone())
                                            .or_insert_with(HashSet::new)
                                            .insert(track_id.clone());
                                        info!(
                                            "Sent renegotiation offer for {} track {} to {}",
                                            track_kind, track_id, participant_id_for_renego
                                        );
                                    }
                                    None => {
                                        warn!(
                                            "Failed to send renegotiation offer for {} track {} to {} after collision retries",
                                            track_kind, track_id, participant_id_for_renego
                                        );
                                    }
                                    Some(Err(e)) => {
                                        error!(
                                            "Renegotiation failed for {}: {}",
                                            participant_id_for_renego, e
                                        );
                                    }
                                }
                            });
                        }
                        Err(e) => {
                            Room::release_forwarded_track(
                                &self.forwarded_tracks,
                                participant_id,
                                &original_track_id,
                            )
                            .await;
                            error!("Failed to add track to {}: {}", participant_id, e);
                        }
                    }
                }
                Err(e) => {
                    Room::release_forwarded_track(
                        &self.forwarded_tracks,
                        participant_id,
                        &original_track_id,
                    )
                    .await;
                    error!("Failed to create forwarding track: {}", e);
                }
            }
        }

        // Spawn writer tasks for each current receiver (late joiners use subscribe_new_participant_to_track)
        let clock_rate = self.track.codec().capability.clock_rate;
        for (to_id, local_track, rtp_sender, local_ssrc, shutdown_rx) in subscriptions {
            Room::subscribe_new_participant_to_track(
                local_track,
                rtp_sender,
                &self.packet_tx,
                Arc::clone(&self.sender_peer_connection),
                sender_ssrc,
                local_ssrc,
                clock_rate,
                self.sender_id.clone(),
                to_id,
                track_kind,
                shutdown_rx,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sfu::participant::Participant;
    use tokio::sync::mpsc;

    /// A real RTP sender, as a receiver's peer connection creates for a forwarded track.
    async fn forwarded_sender() -> (Arc<RTCPeerConnection>, Arc<RTCRtpSender>) {
        let mut media_engine = webrtc::api::media_engine::MediaEngine::default();
        media_engine.register_default_codecs().unwrap();
        let api = webrtc::api::APIBuilder::new()
            .with_media_engine(media_engine)
            .build();
        let pc = Arc::new(api.new_peer_connection(Default::default()).await.unwrap());
        let track = Arc::new(TrackLocalStaticRTP::new(
            webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability {
                mime_type: "video/VP8".to_string(),
                ..Default::default()
            },
            "camera".to_string(),
            "stream".to_string(),
        ));
        let sender = pc
            .add_track(track as Arc<dyn TrackLocal + Send + Sync>)
            .await
            .unwrap();
        (pc, sender)
    }

    fn room_with(ids: &[&str]) -> Room {
        let mut room = Room::new("room-1".to_string());
        for id in ids {
            let (tx, _rx) = mpsc::unbounded_channel();
            room.participants.insert(
                id.to_string(),
                ParticipantConnection::new(Participant::new(id.to_string(), id.to_string()), tx),
            );
        }
        room
    }

    #[tokio::test]
    async fn a_subscription_made_after_its_publisher_left_is_withdrawn_for_retirement() {
        let room = room_with(&["bob"]);
        let (_pc, sender) = forwarded_sender().await;
        // The publisher already left: its tracks are gone from the room, but forwarding to bob was still running.
        Room::reserve_forwarded_track(&room.forwarded_tracks, "bob", "camera").await;
        Room::record_forwarded_sender(&room.forwarded_senders, "bob", "alice", Arc::clone(&sender))
            .await;

        let must_retire = Room::withdraw_subscription(
            &room.forwarded_tracks,
            &room.forwarded_senders,
            "bob",
            "camera",
            &sender,
        )
        .await;

        assert!(must_retire);
        // A rejoin with the same track IDs is forwarded to bob again.
        assert!(Room::reserve_forwarded_track(&room.forwarded_tracks, "bob", "camera").await);
        assert!(
            room.forwarded_senders
                .read()
                .await
                .get("bob")
                .is_none_or(Vec::is_empty)
        );
    }

    #[tokio::test]
    async fn a_subscription_the_room_already_retired_is_not_retired_twice() {
        let mut room = room_with(&["alice", "bob"]);
        let (_pc, sender) = forwarded_sender().await;
        Room::reserve_forwarded_track(&room.forwarded_tracks, "bob", "camera").await;
        Room::record_forwarded_sender(&room.forwarded_senders, "bob", "alice", Arc::clone(&sender))
            .await;
        room.remove_participant("alice").await;

        let must_retire = Room::withdraw_subscription(
            &room.forwarded_tracks,
            &room.forwarded_senders,
            "bob",
            "camera",
            &sender,
        )
        .await;

        assert!(!must_retire);
        assert!(Room::reserve_forwarded_track(&room.forwarded_tracks, "bob", "camera").await);
    }

    #[test]
    fn chat_history_keeps_latest_messages_in_order() {
        let mut room = Room::new("room-1".to_string());

        for timestamp in 0..=CHAT_HISTORY_CAPACITY as u64 {
            room.record_chat_message(ChatMessagePayload {
                participant_id: "peer-1".to_string(),
                participant_name: "Alice".to_string(),
                message: format!("Message {timestamp}"),
                timestamp,
                ..ChatMessagePayload::default()
            });
        }

        let history = room.chat_history();
        assert_eq!(history.len(), CHAT_HISTORY_CAPACITY);
        assert_eq!(history.first().unwrap().timestamp, 1);
        assert_eq!(
            history.last().unwrap().timestamp,
            CHAT_HISTORY_CAPACITY as u64
        );
    }

    #[test]
    fn chat_messages_get_increasing_ids_and_reply_quotes() {
        let mut room = Room::new("room-1".to_string());
        let first = room.record_chat_message(ChatMessagePayload {
            participant_id: "peer-1".to_string(),
            participant_name: "Alice".to_string(),
            message: "a".repeat(200),
            ..ChatMessagePayload::default()
        });
        let second = room.record_chat_message(ChatMessagePayload::default());

        assert_eq!((first.id, second.id), (1, 2));
        let quote = room.chat_reply_preview(first.id).unwrap();
        assert_eq!(quote.participant_name, "Alice");
        assert!(quote.message.ends_with('…'));
        assert!(room.chat_reply_preview(99).is_none());
    }

    #[test]
    fn chat_reactions_toggle_per_participant() {
        let mut room = Room::new("room-1".to_string());
        let message = room.record_chat_message(ChatMessagePayload::default());

        room.toggle_chat_reaction(message.id, "peer-1", "👍");
        let reactions = room
            .toggle_chat_reaction(message.id, "peer-2", "👍")
            .unwrap();
        assert_eq!(reactions[0].participant_ids, ["peer-1", "peer-2"]);

        room.toggle_chat_reaction(message.id, "peer-1", "👍");
        let reactions = room
            .toggle_chat_reaction(message.id, "peer-2", "👍")
            .unwrap();
        assert!(reactions.is_empty());
        assert!(room.chat_history()[0].reactions.is_empty());
        assert!(room.toggle_chat_reaction(99, "peer-1", "👍").is_none());
    }

    #[test]
    fn screen_shares_only_send_and_skip_their_presenter() {
        let mut room = Room::new("room-1".to_string());
        for (id, screen_share_of) in [
            ("alice", None),
            ("bob", None),
            ("alice-screen", Some("alice".to_string())),
        ] {
            let mut participant = Participant::new(id.to_string(), id.to_string());
            participant.screen_share_of = screen_share_of;
            let (tx, _rx) = mpsc::unbounded_channel();
            room.participants
                .insert(id.to_string(), ParticipantConnection::new(participant, tx));
        }

        assert!(room.should_forward("alice-screen", "bob"));
        assert!(!room.should_forward("alice-screen", "alice"));
        assert!(!room.should_forward("bob", "alice-screen"));
        assert!(!room.should_forward("alice", "alice"));
        assert!(room.should_forward("alice", "bob"));
        assert_eq!(room.screen_shares_of("alice"), ["alice-screen"]);
        assert!(room.screen_shares_of("bob").is_empty());
    }

    #[test]
    fn people_mute_others_whose_microphone_is_on() {
        let mut room = Room::new("room-1".to_string());
        for (id, screen_share_of, audio_enabled) in [
            ("alice", None, true),
            ("bob", None, true),
            ("carol", None, false),
            ("alice-screen", Some("alice".to_string()), true),
        ] {
            let mut participant = Participant::new(id.to_string(), id.to_string());
            participant.screen_share_of = screen_share_of;
            participant.audio_enabled = audio_enabled;
            let (tx, _rx) = mpsc::unbounded_channel();
            room.participants
                .insert(id.to_string(), ParticipantConnection::new(participant, tx));
        }

        assert!(room.can_mute("alice", "bob"));
        assert!(!room.can_mute("alice", "alice"));
        assert!(!room.can_mute("alice", "carol"));
        assert!(!room.can_mute("alice", "alice-screen"));
        assert!(!room.can_mute("alice-screen", "bob"));
        assert!(!room.can_mute("alice", "nobody"));
    }

    #[test]
    fn chat_rate_limit_applies_across_room_participants() {
        let mut room = Room::new("room-1".to_string());

        for _ in 0..ROOM_CHAT_RATE_LIMIT {
            assert!(room.allow_chat_message());
        }
        assert!(!room.allow_chat_message());
    }

    #[test]
    fn denied_users_are_recorded_per_room() {
        let room = Room::new("room-1".to_string());
        let other_room = Room::new("room-2".to_string());
        let denied_user_id = Uuid::new_v4();
        let other_user_id = Uuid::new_v4();

        assert!(!room.is_user_denied(denied_user_id));
        room.deny_user(denied_user_id);

        assert!(room.is_user_denied(denied_user_id));
        assert!(!room.is_user_denied(other_user_id));
        assert!(!other_room.is_user_denied(denied_user_id));
    }

    #[test]
    fn denied_user_is_not_an_active_participant() {
        let mut room = Room::new("room-1".to_string());
        let user_id = Uuid::new_v4();
        let participant_id = "participant-1";
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut participant = Participant::new(participant_id.to_string(), "Alice".to_string());
        participant.user_id = Some(user_id);
        room.add_participant(ParticipantConnection::new(participant, tx));

        assert!(room.has_active_participant(participant_id, Some(user_id)));
        room.deny_user(user_id);
        assert!(!room.has_active_participant(participant_id, Some(user_id)));
    }
}
