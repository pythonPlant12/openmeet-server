use anyhow::Result;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};
use webrtc::api::APIBuilder;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::ice::udp_network::{EphemeralUDP, UDPNetwork};
use webrtc::ice_transport::ice_candidate_type::RTCIceCandidateType;
use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp_transceiver::rtp_codec::RTCRtpHeaderExtensionCapability;
use webrtc::rtp_transceiver::rtp_codec::RTPCodecType;
use webrtc::rtp_transceiver::rtp_receiver::RTCRtpReceiver;
use webrtc::track::track_remote::TrackRemote;

/// Configuration for creating peer connections
#[derive(Clone)]
pub struct PeerConnectionConfig {
    pub ice_servers: Vec<RTCIceServer>,
    /// Public IP for NAT traversal (optional, only needed in production behind NAT)
    pub public_ip: Option<String>,
    /// UDP port range for WebRTC media (min, max). If None, uses OS ephemeral ports.
    pub udp_port_range: Option<(u16, u16)>,
}

impl Default for PeerConnectionConfig {
    fn default() -> Self {
        Self {
            ice_servers: vec![RTCIceServer {
                urls: vec!["stun:stun.l.google.com:19302".to_owned()],
                ..Default::default()
            }],
            public_ip: None,
            udp_port_range: None,
        }
    }
}

impl PeerConnectionConfig {
    /// Create config with public IP for NAT traversal (production use)
    pub fn with_public_ip(mut self, public_ip: String) -> Self {
        self.public_ip = Some(public_ip);
        self
    }

    /// Set UDP port range for WebRTC media (production use)
    pub fn with_udp_port_range(mut self, min: u16, max: u16) -> Self {
        self.udp_port_range = Some((min, max));
        self
    }

    /// Add a TURN server for NAT traversal (required for users behind symmetric NAT)
    pub fn with_turn_server(mut self, url: String, username: String, credential: String) -> Self {
        self.ice_servers.push(RTCIceServer {
            urls: vec![url],
            username,
            credential,
            ..Default::default()
        });
        self
    }

    /// Add a STUN server
    pub fn with_stun_server(mut self, url: String) -> Self {
        if self
            .ice_servers
            .iter()
            .any(|server| server.urls.contains(&url))
        {
            return self;
        }

        self.ice_servers.push(RTCIceServer {
            urls: vec![url],
            ..Default::default()
        });
        self
    }
}

/// Wrapper around RTCPeerConnection with SFU-specific logic
pub struct SfuPeerConnection {
    peer_connection: Arc<RTCPeerConnection>,
    participant_id: String,
}

impl SfuPeerConnection {
    /// Create a new peer connection for a participant
    pub async fn new(
        participant_id: String,
        config: PeerConnectionConfig,
    ) -> Result<Arc<Mutex<Self>>> {
        info!(
            "Creating peer connection for participant: {}",
            participant_id
        );

        // Create media engine with default codecs
        let mut media_engine = MediaEngine::default();
        media_engine.register_default_codecs()?;
        // Simulcast layers arrive without a=ssrc lines; the SFU tells them apart by these RTP header extensions.
        for uri in [
            webrtc::sdp::extmap::SDES_MID_URI,
            webrtc::sdp::extmap::SDES_RTP_STREAM_ID_URI,
            webrtc::sdp::extmap::SDES_REPAIR_RTP_STREAM_ID_URI,
        ] {
            media_engine.register_header_extension(
                RTCRtpHeaderExtensionCapability {
                    uri: uri.to_owned(),
                },
                RTPCodecType::Video,
                None,
            )?;
        }

        // Create interceptor registry with default interceptors
        // This enables NACK (retransmission) and PLI (keyframe request) handling
        let mut interceptor_registry = Registry::new();
        interceptor_registry =
            register_default_interceptors(interceptor_registry, &mut media_engine)?;

        // Create setting engine for NAT traversal configuration
        let mut setting_engine = SettingEngine::default();

        // Configure NAT1to1 IP mapping if public IP is provided
        // This tells WebRTC to replace private IPs with the public IP in ICE candidates
        if let Some(ref public_ip) = config.public_ip {
            info!("Configuring NAT1to1 IP mapping: {}", public_ip);
            setting_engine.set_nat_1to1_ips(vec![public_ip.clone()], RTCIceCandidateType::Host);
        }

        // Configure UDP port range if specified
        // This ensures WebRTC uses predictable ports that match firewall rules
        if let Some((min_port, max_port)) = config.udp_port_range {
            info!("Configuring UDP port range: {}-{}", min_port, max_port);
            let ephemeral_udp = EphemeralUDP::new(min_port, max_port)?;
            setting_engine.set_udp_network(UDPNetwork::Ephemeral(ephemeral_udp));
        }

        // Build WebRTC API with interceptors for RTCP feedback handling
        let api = APIBuilder::new()
            .with_setting_engine(setting_engine)
            .with_media_engine(media_engine)
            .with_interceptor_registry(interceptor_registry)
            .build();

        // Configure ICE servers
        let rtc_config = RTCConfiguration {
            ice_servers: config.ice_servers,
            ..Default::default()
        };

        // Create peer connection
        let peer_connection = Arc::new(api.new_peer_connection(rtc_config).await?);

        let sfu_pc = Arc::new(Mutex::new(Self {
            peer_connection: Arc::clone(&peer_connection),
            participant_id: participant_id.clone(),
        }));

        // Set up connection state handlers
        Self::setup_connection_handlers(Arc::clone(&peer_connection), &participant_id).await;

        Ok(sfu_pc)
    }

    /// Set up handlers for connection state changes
    async fn setup_connection_handlers(
        peer_connection: Arc<RTCPeerConnection>,
        participant_id: &str,
    ) {
        let participant_id_clone = participant_id.to_string();

        // Handle ICE connection state changes
        peer_connection.on_ice_connection_state_change(Box::new(
            move |state: RTCIceConnectionState| {
                let participant_id = participant_id_clone.clone();
                Box::pin(async move {
                    info!(
                        "Participant {} ICE connection state: {:?}",
                        participant_id, state
                    );

                    match state {
                        RTCIceConnectionState::Failed | RTCIceConnectionState::Disconnected => {
                            warn!(
                                "Participant {} connection issues: {:?}",
                                participant_id, state
                            );
                        }
                        RTCIceConnectionState::Connected | RTCIceConnectionState::Completed => {
                            info!("Participant {} successfully connected", participant_id);
                        }
                        _ => {}
                    }
                })
            },
        ));

        let participant_id_clone = participant_id.to_string();

        // Handle peer connection state changes
        peer_connection.on_peer_connection_state_change(Box::new(
            move |state: RTCPeerConnectionState| {
                let participant_id = participant_id_clone.clone();
                Box::pin(async move {
                    debug!(
                        "Participant {} peer connection state: {:?}",
                        participant_id, state
                    );

                    if state == RTCPeerConnectionState::Failed {
                        error!("Participant {} peer connection failed", participant_id);
                    }
                })
            },
        ));
    }

    /// Set remote description (offer or answer from client)
    pub async fn set_remote_description(&self, sdp: String, sdp_type: &str) -> Result<()> {
        debug!(
            "Setting remote description for participant {}: type={}",
            self.participant_id, sdp_type
        );

        let session_description = match sdp_type {
            "offer" => RTCSessionDescription::offer(sdp)?,
            "answer" => RTCSessionDescription::answer(sdp)?,
            _ => return Err(anyhow::anyhow!("Invalid SDP type: {}", sdp_type)),
        };

        self.peer_connection
            .set_remote_description(session_description)
            .await?;

        Ok(())
    }

    /// Create an answer to send back to the client
    pub async fn create_answer(&self) -> Result<RTCSessionDescription> {
        debug!("Creating answer for participant {}", self.participant_id);

        // Note: Transceivers are already set to sendrecv in the Offer handler
        // before adding tracks, so we just create the answer here

        let answer = self.peer_connection.create_answer(None).await?;

        self.peer_connection
            .set_local_description(answer.clone())
            .await?;

        Ok(answer)
    }

    /// Create an offer for renegotiation (Perfect Negotiation pattern)
    /// Called when negotiationneeded fires (e.g., when add_track() is called after initial negotiation)
    /// Returns None if a negotiation is already in progress
    pub async fn create_offer_if_stable(&self) -> Result<Option<RTCSessionDescription>> {
        // Check signaling state - only create offer if in stable state
        let signaling_state = self.peer_connection.signaling_state();

        if signaling_state != webrtc::peer_connection::signaling_state::RTCSignalingState::Stable {
            info!(
                "Participant {} signaling state is {:?}, skipping renegotiation offer to avoid collision",
                self.participant_id, signaling_state
            );
            return Ok(None);
        }

        debug!("Creating offer for participant {}", self.participant_id);

        let offer = self.peer_connection.create_offer(None).await?;

        self.peer_connection
            .set_local_description(offer.clone())
            .await?;

        Ok(Some(offer))
    }

    /// Add an ICE candidate received from the client
    pub async fn add_ice_candidate(
        &self,
        candidate: String,
        sdp_mid: Option<String>,
        sdp_m_line_index: Option<u16>,
    ) -> Result<()> {
        debug!(
            "Adding ICE candidate for participant {}: {}",
            self.participant_id, candidate
        );

        let ice_candidate = webrtc::ice_transport::ice_candidate::RTCIceCandidateInit {
            candidate,
            sdp_mid,
            sdp_mline_index: sdp_m_line_index,
            username_fragment: None,
        };

        self.peer_connection
            .add_ice_candidate(ice_candidate)
            .await?;

        Ok(())
    }

    /// Get the underlying peer connection for track manipulation
    pub fn get_peer_connection(&self) -> Arc<RTCPeerConnection> {
        Arc::clone(&self.peer_connection)
    }

    /// Set up handler for incoming tracks (media from client). The handler gets the peer connection the
    /// track arrived on. It must not capture that connection itself: the peer connection stores the
    /// handler, so a captured `Arc` is a cycle that keeps the closed connection and its UDP sockets alive.
    pub fn on_track<F>(&self, handler: F)
    where
        F: Fn(Arc<TrackRemote>, Arc<RTCRtpReceiver>, Arc<RTCPeerConnection>)
            + Send
            + Sync
            + 'static,
    {
        let handler = Arc::new(handler);
        let peer_connection = Arc::downgrade(&self.peer_connection);
        self.peer_connection
            .on_track(Box::new(move |track, receiver, _transceiver| {
                let handler = Arc::clone(&handler);
                let peer_connection = peer_connection.upgrade();
                Box::pin(async move {
                    if let Some(peer_connection) = peer_connection {
                        handler(track, receiver, peer_connection);
                    }
                })
            }));
    }

    /// Close the peer connection
    pub async fn close(&self) -> Result<()> {
        info!(
            "Closing peer connection for participant {}",
            self.participant_id
        );
        self.peer_connection.close().await?;
        Ok(())
    }

    /// Get participant ID
    pub fn participant_id(&self) -> &str {
        &self.participant_id
    }
}

/// Closes the connection when its last owner goes away without `close()`, for example a join task that is
/// aborted before the participant reaches the room. webrtc-rs releases the ICE sockets only after close.
impl Drop for SfuPeerConnection {
    fn drop(&mut self) {
        let peer_connection = Arc::clone(&self.peer_connection);
        if peer_connection.connection_state() == RTCPeerConnectionState::Closed {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = peer_connection.close().await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_create_peer_connection() {
        let config = PeerConnectionConfig::default();
        let result = SfuPeerConnection::new("test-participant".to_string(), config).await;

        assert!(result.is_ok());
        let pc = result.unwrap();
        let pc_lock = pc.lock().await;
        assert_eq!(pc_lock.participant_id(), "test-participant");
    }

    /// Peer connection that binds its ICE sockets in `ports`, with no STUN or TURN server.
    async fn sfu_in_port_range(ports: (u16, u16)) -> Arc<Mutex<SfuPeerConnection>> {
        let config = PeerConnectionConfig {
            ice_servers: vec![],
            public_ip: None,
            udp_port_range: Some(ports),
        };
        SfuPeerConnection::new("test-participant".to_string(), config)
            .await
            .unwrap()
    }

    /// Answers a browser-like offer, so the SFU gathers its candidates and binds their UDP sockets.
    async fn answer_offer(sfu: &Arc<Mutex<SfuPeerConnection>>) -> Arc<RTCPeerConnection> {
        let mut media_engine = MediaEngine::default();
        media_engine.register_default_codecs().unwrap();
        let client = Arc::new(
            APIBuilder::new()
                .with_media_engine(media_engine)
                .build()
                .new_peer_connection(RTCConfiguration::default())
                .await
                .unwrap(),
        );
        client
            .add_transceiver_from_kind(RTPCodecType::Audio, None)
            .await
            .unwrap();
        let offer = client.create_offer(None).await.unwrap();
        client.set_local_description(offer.clone()).await.unwrap();

        let sfu = sfu.lock().await;
        let mut gathered = sfu.get_peer_connection().gathering_complete_promise().await;
        sfu.set_remote_description(offer.sdp, "offer")
            .await
            .unwrap();
        sfu.create_answer().await.unwrap();
        let _ = gathered.recv().await;
        client
    }

    fn bound_ports((min, max): (u16, u16)) -> Vec<u16> {
        (min..=max)
            .filter(|port| std::net::UdpSocket::bind(("0.0.0.0", *port)).is_err())
            .collect()
    }

    async fn wait_until(mut condition: impl FnMut() -> bool) -> bool {
        for _ in 0..100 {
            if condition() {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        condition()
    }

    /// Completes the handshake that `answer_offer` started and waits until the SFU side is connected.
    async fn connect(sfu: &Arc<Mutex<SfuPeerConnection>>, client: &RTCPeerConnection) {
        // DTLS needs a rustls crypto provider; the server installs the same one in main.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let peer_connection = sfu.lock().await.get_peer_connection();
        let answer = peer_connection.local_description().await.unwrap();
        client.set_remote_description(answer).await.unwrap();
        assert!(
            wait_until(|| peer_connection.connection_state() == RTCPeerConnectionState::Connected)
                .await,
            "the SFU peer connection did not connect"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_track_handler_does_not_keep_its_closed_peer_connection_and_sockets() {
        // Below the Linux and macOS ephemeral ranges, so no other test socket lands here.
        let ports = (31700, 31719);
        let sfu = sfu_in_port_range(ports).await;
        sfu.lock()
            .await
            .on_track(|_track, _receiver, _peer_connection| {});
        let client = answer_offer(&sfu).await;
        // A connected peer connection keeps its selected pair's socket after close() until it is dropped.
        connect(&sfu, &client).await;
        assert!(!bound_ports(ports).is_empty(), "gathering binds a socket");

        let peer_connection = Arc::downgrade(&sfu.lock().await.get_peer_connection());
        sfu.lock().await.close().await.unwrap();
        drop(sfu);
        client.close().await.unwrap();

        assert!(
            wait_until(|| peer_connection.upgrade().is_none()).await,
            "the closed peer connection is still referenced"
        );
        assert!(wait_until(|| bound_ports(ports).is_empty()).await);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_the_last_owner_closes_the_peer_connection() {
        let ports = (31720, 31739);
        let sfu = sfu_in_port_range(ports).await;
        let client = answer_offer(&sfu).await;
        let peer_connection = sfu.lock().await.get_peer_connection();

        // A join cancelled before the participant reached the room drops its connection without close().
        drop(sfu);

        assert!(
            wait_until(|| peer_connection.connection_state() == RTCPeerConnectionState::Closed)
                .await
        );
        client.close().await.unwrap();
    }

    #[tokio::test]
    async fn test_peer_connection_config_default() {
        let config = PeerConnectionConfig::default();
        assert_eq!(config.ice_servers.len(), 1);
        assert_eq!(
            config.ice_servers[0].urls[0],
            "stun:stun.l.google.com:19302"
        );
    }

    #[tokio::test]
    async fn test_stun_server_is_not_duplicated() {
        let config = PeerConnectionConfig::default()
            .with_stun_server("stun:stun.l.google.com:19302".to_string());

        assert_eq!(config.ice_servers.len(), 1);
    }
}
