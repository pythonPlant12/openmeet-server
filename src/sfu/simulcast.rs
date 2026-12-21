//! Simulcast layer forwarding. A sender publishes each video as several layers (ADR 0003); the SFU forwards one
//! layer per receiver as a single continuous RTP stream.

use std::time::{Duration, Instant};
use webrtc::rtp::packet::Packet as RtpPacket;

/// One simulcast layer of a published video. Audio and a video sent without simulcast are one `High` layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Layer {
    Low,
    Medium,
    High,
}

impl Layer {
    /// The layer a sender's RTP stream ID names. The client sends `f` (full size), `h` (half height), and
    /// `q` (quarter height); a stream without a RID is the only layer.
    pub fn from_rid(rid: &str) -> Self {
        match rid {
            "q" => Self::Low,
            "h" => Self::Medium,
            _ => Self::High,
        }
    }
}

/// An RTP packet from one layer of a published track, as the track's reader broadcasts it to every receiver.
#[derive(Clone, Debug)]
pub struct LayerPacket {
    pub layer: Layer,
    /// SSRC the sender uses for this layer, which a keyframe request names.
    pub ssrc: u32,
    /// Whether a receiver can start decoding at this packet. Always true for audio.
    pub keyframe: bool,
    pub packet: RtpPacket,
}

/// What a receiver's forwarder does with one packet.
#[derive(Debug, Default)]
pub struct Forwarding {
    /// The packet to send, rewritten into the receiver's continuous sequence and timestamp space.
    pub packet: Option<RtpPacket>,
    /// SSRC of a layer the forwarder waits to switch to; the caller asks the sender for its keyframe.
    pub keyframe_request: Option<u32>,
}

/// A layer that sent no packet for this long counts as stopped. A sender pauses its top layer when its upload is
/// congested; a still screen share still sends a frame about every second, so this is well above that.
const LAYER_STALL: Duration = Duration::from_secs(3);
/// While the forwarder waits for a keyframe, it asks the sender again at most this often.
const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_secs(1);

/// Last packet sent to the receiver, which the next switch continues from.
#[derive(Clone, Copy)]
struct LastSent {
    sequence_number: u16,
    timestamp: u32,
    at: Instant,
}

/// Per-receiver state for one published track: which layer it forwards, and the offsets that turn the
/// forwarded layers into one continuous stream. Pure, so the forwarding rules are testable without WebRTC.
pub struct LayerForwarder {
    clock_rate: u32,
    /// The layer the receiver wants, or `None` for video off.
    target: Option<Layer>,
    /// Layer and SSRC currently forwarded.
    current: Option<(Layer, u32)>,
    /// First sequence number of the current layer after the last switch; older packets of it are dropped.
    switched_at: u16,
    sequence_offset: u16,
    timestamp_offset: u32,
    last_sent: Option<LastSent>,
    last_seen: [Option<Instant>; 3],
    last_keyframe_request: Option<Instant>,
}

impl LayerForwarder {
    /// A forwarder that sends the top layer the sender publishes.
    pub fn new(clock_rate: u32) -> Self {
        Self {
            clock_rate,
            target: Some(Layer::High),
            current: None,
            switched_at: 0,
            sequence_offset: 0,
            timestamp_offset: 0,
            last_sent: None,
            last_seen: [None; 3],
            last_keyframe_request: None,
        }
    }

    /// Selects the layer to forward; `None` stops the video. A new layer starts at its next keyframe.
    pub fn set_target(&mut self, target: Option<Layer>) {
        self.target = target;
        if target.is_none() {
            self.current = None;
        }
    }

    /// SSRC of the layer forwarded now, which the receiver's keyframe requests go to.
    pub fn source_ssrc(&self) -> Option<u32> {
        self.current.map(|(_, ssrc)| ssrc)
    }

    pub fn forward(&mut self, packet: &LayerPacket, now: Instant) -> Forwarding {
        self.last_seen[packet.layer as usize] = Some(now);
        let Some(target) = self.target else {
            return Forwarding::default();
        };
        let wanted = self.wanted_layer(target, now).unwrap_or(packet.layer);
        let current = self.current.map(|(layer, _)| layer);

        if wanted != packet.layer || current == Some(packet.layer) {
            return Forwarding {
                packet: (current == Some(packet.layer))
                    .then(|| self.rewrite(packet, now))
                    .flatten(),
                keyframe_request: None,
            };
        }
        if packet.keyframe {
            self.switch_to(packet, now);
            return Forwarding {
                packet: self.rewrite(packet, now),
                keyframe_request: None,
            };
        }
        let due = self
            .last_keyframe_request
            .is_none_or(|sent| now.duration_since(sent) >= KEYFRAME_REQUEST_INTERVAL);
        if due {
            self.last_keyframe_request = Some(now);
        }
        Forwarding {
            packet: None,
            keyframe_request: due.then_some(packet.ssrc),
        }
    }

    /// The highest live layer at or below the target, else the lowest live one above it.
    fn wanted_layer(&self, target: Layer, now: Instant) -> Option<Layer> {
        let live = |layer: &Layer| {
            self.last_seen[*layer as usize]
                .is_some_and(|seen| now.duration_since(seen) < LAYER_STALL)
        };
        let layers = [Layer::Low, Layer::Medium, Layer::High];
        layers
            .iter()
            .rev()
            .filter(|layer| **layer <= target)
            .find(|layer| live(layer))
            .or_else(|| {
                layers
                    .iter()
                    .filter(|layer| **layer > target)
                    .find(|layer| live(layer))
            })
            .copied()
    }

    fn switch_to(&mut self, packet: &LayerPacket, now: Instant) {
        let header = &packet.packet.header;
        if let Some(last) = self.last_sent {
            // The new layer has its own sequence and timestamp spaces; continue the receiver's stream from the
            // last packet sent, with the timestamp advanced by the time that passed.
            let elapsed = now.duration_since(last.at).as_secs_f64();
            let gap = ((elapsed * self.clock_rate as f64) as u32).max(1);
            self.sequence_offset = last
                .sequence_number
                .wrapping_add(1)
                .wrapping_sub(header.sequence_number);
            self.timestamp_offset = last
                .timestamp
                .wrapping_add(gap)
                .wrapping_sub(header.timestamp);
        }
        self.current = Some((packet.layer, packet.ssrc));
        self.switched_at = header.sequence_number;
        self.last_keyframe_request = None;
    }

    fn rewrite(&mut self, packet: &LayerPacket, now: Instant) -> Option<RtpPacket> {
        let mut forwarded = packet.packet.clone();
        let header = &mut forwarded.header;
        if (header.sequence_number.wrapping_sub(self.switched_at) as i16) < 0 {
            return None;
        }
        header.sequence_number = header.sequence_number.wrapping_add(self.sequence_offset);
        header.timestamp = header.timestamp.wrapping_add(self.timestamp_offset);
        let newer = self.last_sent.is_none_or(|last| {
            (header.sequence_number.wrapping_sub(last.sequence_number) as i16) > 0
        });
        if newer {
            self.last_sent = Some(LastSent {
                sequence_number: header.sequence_number,
                timestamp: header.timestamp,
                at: now,
            });
        }
        Some(forwarded)
    }
}

/// Whether a receiver can start decoding a video at this RTP payload. Audio callers do not ask. A codec this
/// does not parse can switch at any packet, and the receiver's own keyframe request repairs the picture.
pub fn is_keyframe(mime_type: &str, payload: &[u8]) -> bool {
    match mime_type.to_ascii_lowercase().as_str() {
        "video/vp8" => vp8_keyframe(payload),
        "video/vp9" => payload
            .first()
            .is_some_and(|b| b & 0x40 == 0 && b & 0x08 != 0),
        "video/h264" => h264_keyframe(payload),
        "video/av1" => payload.first().is_some_and(|b| b & 0x08 != 0),
        _ => true,
    }
}

/// RFC 7741: the payload descriptor, then the VP8 frame tag whose lowest bit is 0 on a key frame.
fn vp8_keyframe(payload: &[u8]) -> bool {
    let Some(&first) = payload.first() else {
        return false;
    };
    let start_of_partition = first & 0x10 != 0 && first & 0x07 == 0;
    if !start_of_partition {
        return false;
    }
    let mut offset = 1;
    if first & 0x80 != 0 {
        let Some(&extension) = payload.get(1) else {
            return false;
        };
        offset = 2;
        if extension & 0x80 != 0 {
            let Some(&picture_id) = payload.get(offset) else {
                return false;
            };
            offset += if picture_id & 0x80 != 0 { 2 } else { 1 };
        }
        if extension & 0x40 != 0 {
            offset += 1;
        }
        if extension & 0x30 != 0 {
            offset += 1;
        }
    }
    payload.get(offset).is_some_and(|tag| tag & 0x01 == 0)
}

/// RFC 6184: an IDR slice or the SPS that precedes it, alone, in a STAP-A, or at the start of an FU-A.
fn h264_keyframe(payload: &[u8]) -> bool {
    const IDR: u8 = 5;
    const SPS: u8 = 7;
    const STAP_A: u8 = 24;
    const FU_A: u8 = 28;
    let opens_keyframe = |nal_type: u8| nal_type == IDR || nal_type == SPS;
    let Some(&first) = payload.first() else {
        return false;
    };
    match first & 0x1f {
        STAP_A => {
            let mut offset = 1;
            while offset + 2 < payload.len() {
                let size = u16::from_be_bytes([payload[offset], payload[offset + 1]]) as usize;
                if opens_keyframe(payload[offset + 2] & 0x1f) {
                    return true;
                }
                offset += 2 + size;
            }
            false
        }
        FU_A => payload
            .get(1)
            .is_some_and(|fu| fu & 0x80 != 0 && opens_keyframe(fu & 0x1f)),
        nal_type => opens_keyframe(nal_type),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOW: u32 = 1;
    const MEDIUM: u32 = 2;
    const HIGH: u32 = 3;

    fn packet(layer: Layer, seq: u16, timestamp: u32, keyframe: bool) -> LayerPacket {
        let ssrc = match layer {
            Layer::Low => LOW,
            Layer::Medium => MEDIUM,
            Layer::High => HIGH,
        };
        let mut packet = RtpPacket::default();
        packet.header.ssrc = ssrc;
        packet.header.sequence_number = seq;
        packet.header.timestamp = timestamp;
        LayerPacket {
            layer,
            ssrc,
            keyframe,
            packet,
        }
    }

    fn out(forwarding: &Forwarding) -> Option<(u32, u16, u32)> {
        forwarding.packet.as_ref().map(|packet| {
            (
                packet.header.ssrc,
                packet.header.sequence_number,
                packet.header.timestamp,
            )
        })
    }

    #[test]
    fn rids_name_layers() {
        assert_eq!(Layer::from_rid("q"), Layer::Low);
        assert_eq!(Layer::from_rid("h"), Layer::Medium);
        assert_eq!(Layer::from_rid("f"), Layer::High);
        assert_eq!(Layer::from_rid(""), Layer::High);
    }

    #[test]
    fn forwards_the_top_layer_and_drops_the_others() {
        let now = Instant::now();
        let mut forwarder = LayerForwarder::new(90_000);

        assert!(out(&forwarder.forward(&packet(Layer::High, 100, 9_000, true), now)).is_some());
        assert!(out(&forwarder.forward(&packet(Layer::Low, 500, 1_000, true), now)).is_none());
        assert!(out(&forwarder.forward(&packet(Layer::Medium, 700, 2_000, true), now)).is_none());
        assert_eq!(
            out(&forwarder.forward(&packet(Layer::High, 101, 9_000, false), now)),
            Some((HIGH, 101, 9_000))
        );
        assert_eq!(forwarder.source_ssrc(), Some(HIGH));
    }

    #[test]
    fn a_switch_waits_for_a_keyframe_of_the_new_layer() {
        let start = Instant::now();
        let mut forwarder = LayerForwarder::new(90_000);

        // The low layer arrives first, so it plays until the top layer has a keyframe.
        assert!(
            forwarder
                .forward(&packet(Layer::Low, 10, 1_000, true), start)
                .packet
                .is_some()
        );
        let waiting = forwarder.forward(&packet(Layer::High, 400, 50_000, false), start);
        assert!(waiting.packet.is_none());
        assert_eq!(waiting.keyframe_request, Some(HIGH));
        assert!(
            forwarder
                .forward(&packet(Layer::Low, 11, 1_000, false), start)
                .packet
                .is_some()
        );
        assert_eq!(forwarder.source_ssrc(), Some(LOW));

        let later = start + Duration::from_millis(100);
        let switched = forwarder.forward(&packet(Layer::High, 401, 53_000, true), later);
        // The receiver sees one stream: the next sequence number and a timestamp that moved on by the elapsed time.
        assert_eq!(out(&switched), Some((HIGH, 12, 1_000 + 9_000)));
        assert_eq!(
            out(&forwarder.forward(&packet(Layer::High, 402, 56_000, false), later)),
            Some((HIGH, 13, 1_000 + 9_000 + 3_000))
        );
        assert!(
            forwarder
                .forward(&packet(Layer::Low, 12, 4_000, false), later)
                .packet
                .is_none()
        );
        assert_eq!(forwarder.source_ssrc(), Some(HIGH));
    }

    #[test]
    fn keyframe_requests_are_rate_limited_while_waiting() {
        let start = Instant::now();
        let mut forwarder = LayerForwarder::new(90_000);
        forwarder.forward(&packet(Layer::Low, 10, 1_000, true), start);

        assert_eq!(
            forwarder
                .forward(&packet(Layer::High, 1, 0, false), start)
                .keyframe_request,
            Some(HIGH)
        );
        let soon = start + Duration::from_millis(200);
        assert_eq!(
            forwarder
                .forward(&packet(Layer::High, 2, 0, false), soon)
                .keyframe_request,
            None
        );
        let later = start + Duration::from_secs(2);
        assert_eq!(
            forwarder
                .forward(&packet(Layer::High, 3, 0, false), later)
                .keyframe_request,
            Some(HIGH)
        );
    }

    #[test]
    fn falls_back_to_a_lower_layer_when_the_selected_one_stops() {
        let start = Instant::now();
        let mut forwarder = LayerForwarder::new(90_000);
        forwarder.forward(&packet(Layer::High, 100, 9_000, true), start);
        forwarder.forward(&packet(Layer::Medium, 50, 2_000, true), start);

        // The sender stops the top layer, for example when its upload is congested.
        let stalled = start + Duration::from_secs(4);
        let waiting = forwarder.forward(&packet(Layer::Medium, 51, 5_000, false), stalled);
        assert!(waiting.packet.is_none());
        assert_eq!(waiting.keyframe_request, Some(MEDIUM));
        let switched = forwarder.forward(&packet(Layer::Medium, 52, 8_000, true), stalled);
        assert_eq!(
            out(&switched).map(|(ssrc, seq, _)| (ssrc, seq)),
            Some((MEDIUM, 101))
        );

        // When the top layer comes back, the forwarder returns to it at its next keyframe.
        let resumed = stalled + Duration::from_millis(500);
        assert_eq!(
            forwarder
                .forward(&packet(Layer::High, 300, 90_000, false), resumed)
                .keyframe_request,
            Some(HIGH)
        );
        assert!(
            forwarder
                .forward(&packet(Layer::High, 301, 93_000, true), resumed)
                .packet
                .is_some()
        );
        assert_eq!(forwarder.source_ssrc(), Some(HIGH));
    }

    #[test]
    fn a_selected_lower_layer_is_forwarded() {
        let now = Instant::now();
        let mut forwarder = LayerForwarder::new(90_000);
        forwarder.set_target(Some(Layer::Medium));

        assert!(
            forwarder
                .forward(&packet(Layer::Medium, 50, 2_000, true), now)
                .packet
                .is_some()
        );
        assert!(
            forwarder
                .forward(&packet(Layer::High, 100, 9_000, true), now)
                .packet
                .is_none()
        );
        assert!(
            forwarder
                .forward(&packet(Layer::Medium, 51, 2_000, false), now)
                .packet
                .is_some()
        );
        assert_eq!(forwarder.source_ssrc(), Some(MEDIUM));
    }

    #[test]
    fn off_forwards_nothing_and_restarts_at_a_keyframe() {
        let now = Instant::now();
        let mut forwarder = LayerForwarder::new(90_000);
        forwarder.forward(&packet(Layer::High, 100, 9_000, true), now);

        forwarder.set_target(None);
        for (layer, seq) in [(Layer::High, 101), (Layer::Medium, 5), (Layer::Low, 7)] {
            let forwarding = forwarder.forward(&packet(layer, seq, 9_000, true), now);
            assert!(forwarding.packet.is_none());
            assert!(forwarding.keyframe_request.is_none());
        }

        forwarder.set_target(Some(Layer::High));
        assert!(
            forwarder
                .forward(&packet(Layer::High, 102, 12_000, false), now)
                .packet
                .is_none()
        );
        assert_eq!(
            out(&forwarder.forward(&packet(Layer::High, 103, 15_000, true), now))
                .map(|(_, seq, _)| seq),
            Some(101)
        );
    }

    #[test]
    fn a_single_stream_is_forwarded_from_its_first_keyframe() {
        let now = Instant::now();
        let mut forwarder = LayerForwarder::new(48_000);

        for seq in [7, 8, 9] {
            assert_eq!(
                out(&forwarder.forward(&packet(Layer::High, seq, 960 * seq as u32, true), now)),
                Some((HIGH, seq, 960 * seq as u32))
            );
        }
    }

    #[test]
    fn detects_vp8_keyframes() {
        // Payload descriptor with S=1, PID=0, no extensions, then the VP8 frame tag with P=0 (key frame).
        assert!(is_keyframe("video/VP8", &[0x10, 0x50, 0x2a, 0x01]));
        // Inter frame: P=1.
        assert!(!is_keyframe("video/VP8", &[0x10, 0x51, 0x2a, 0x01]));
        // Not the start of the partition.
        assert!(!is_keyframe("video/VP8", &[0x00, 0x50, 0x2a, 0x01]));
        // Extended descriptor with a 15-bit picture ID, TL0PICIDX, and TID/KEYIDX bytes.
        assert!(is_keyframe(
            "video/vp8",
            &[0x90, 0xe0, 0x80, 0x01, 0x05, 0x20, 0x50]
        ));
        assert!(!is_keyframe("video/VP8", &[]));
    }

    #[test]
    fn detects_h264_keyframes() {
        // IDR slice.
        assert!(is_keyframe("video/H264", &[0x65, 0x88]));
        // SPS opens a keyframe.
        assert!(is_keyframe("video/H264", &[0x67, 0x42]));
        // Non-IDR slice.
        assert!(!is_keyframe("video/H264", &[0x41, 0x9a]));
        // STAP-A carrying SPS (2 bytes) and PPS (1 byte).
        assert!(is_keyframe(
            "video/H264",
            &[0x18, 0x00, 0x02, 0x67, 0x42, 0x00, 0x01, 0x68]
        ));
        // FU-A start of an IDR slice, and a middle fragment of one.
        assert!(is_keyframe("video/H264", &[0x7c, 0x85, 0x00]));
        assert!(!is_keyframe("video/H264", &[0x7c, 0x05, 0x00]));
    }

    #[test]
    fn detects_vp9_and_av1_keyframes() {
        // VP9: B=1 and P=0.
        assert!(is_keyframe("video/VP9", &[0x08]));
        assert!(!is_keyframe("video/VP9", &[0x48]));
        // AV1: N=1 starts a coded video sequence.
        assert!(is_keyframe("video/AV1", &[0x18]));
        assert!(!is_keyframe("video/AV1", &[0x10]));
    }

    #[test]
    fn unknown_codecs_can_switch_at_any_packet() {
        assert!(is_keyframe("video/H265", &[0x02, 0x01]));
    }
}
