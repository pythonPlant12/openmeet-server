//! Simulcast layer forwarding. A sender publishes each video as several layers (ADR 0003); the SFU forwards one
//! layer per receiver as a single continuous RTP stream.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;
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

/// A layer that sent nothing for this long is not offered at all.
const LAYER_GONE: Duration = Duration::from_secs(3);
/// The forwarded layer counts as stopped after this much silence while another layer keeps sending frames. A
/// sender pauses its top layer when its upload is congested.
const CURRENT_LAYER_STALL: Duration = Duration::from_millis(750);
/// Frames another layer must send during that silence. A still screen share sends a frame about every second on
/// all layers at once, so its quiet top layer never counts as stopped.
const STALL_FRAMES: u32 = 10;
/// Frames in a row a stopped layer must send before the forwarder returns to it, so a layer that the sender
/// keeps pausing and resuming does not make the picture switch back and forth.
const RECOVER_FRAMES: u32 = 30;
/// While the forwarder waits for a keyframe of one layer, it asks the sender again at most this often.
const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_secs(1);
/// A keyframe request for a newly wanted layer goes out at once, up to this many within
/// [`KEYFRAME_SWITCH_WINDOW`]: enough for the layers of a new stream arriving one after another, while a receiver
/// switching layers quickly cannot flood the sender with keyframe requests.
const KEYFRAME_SWITCH_BURST: usize = 3;
const KEYFRAME_SWITCH_WINDOW: Duration = Duration::from_secs(1);
/// Packets of the current layer this far before the switch keyframe are late duplicates and are dropped; past
/// this window the check stops, so sequence numbers can wrap.
const REORDER_WINDOW: i16 = 512;

/// Last packet sent to the receiver, which the next switch continues from.
#[derive(Clone, Copy)]
struct LastSent {
    sequence_number: u16,
    timestamp: u32,
    at: Instant,
}

/// What the forwarder has seen of one layer.
#[derive(Clone, Copy, Default)]
struct LayerActivity {
    last_seen: Option<Instant>,
    last_timestamp: Option<u32>,
    /// Frames since the layer resumed after a silence of `CURRENT_LAYER_STALL` or more.
    streak: u32,
    /// Frames since the forwarded layer last sent a packet.
    frames_since_current: u32,
    /// The forwarder left this layer because it stopped; it returns after `RECOVER_FRAMES` in a row.
    stopped: bool,
}

/// Per-receiver state for one published track: which layer it forwards, and the offsets that turn the
/// forwarded layers into one continuous stream. Pure, so the forwarding rules are testable without WebRTC.
pub struct LayerForwarder {
    clock_rate: u32,
    /// The layer the receiver wants, or `None` for video off.
    target: Option<Layer>,
    /// Layer and SSRC currently forwarded.
    current: Option<(Layer, u32)>,
    /// Sequence number of the switch keyframe while late packets from before it can still arrive.
    drop_before: Option<u16>,
    sequence_offset: u16,
    timestamp_offset: u32,
    last_sent: Option<LastSent>,
    activity: [LayerActivity; 3],
    /// The layer whose keyframe was last requested, and when.
    keyframe_requested: Option<(Layer, Instant)>,
    /// When the last keyframe requests went out, oldest first.
    recent_requests: [Option<Instant>; KEYFRAME_SWITCH_BURST],
}

impl LayerForwarder {
    /// A forwarder that sends the top layer the sender publishes.
    pub fn new(clock_rate: u32) -> Self {
        Self {
            clock_rate,
            target: Some(Layer::High),
            current: None,
            drop_before: None,
            sequence_offset: 0,
            timestamp_offset: 0,
            last_sent: None,
            activity: [LayerActivity::default(); 3],
            keyframe_requested: None,
            recent_requests: [None; KEYFRAME_SWITCH_BURST],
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
        self.record_activity(packet, now);
        let Some(target) = self.target else {
            return Forwarding::default();
        };
        let current = self.current.map(|(layer, _)| layer);
        let wanted = self
            .wanted_layer(target, now)
            .or(current)
            .unwrap_or(packet.layer);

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
        let due = match self.keyframe_requested {
            Some((layer, sent)) if layer == packet.layer => {
                now.duration_since(sent) >= KEYFRAME_REQUEST_INTERVAL
            }
            _ => self.recent_requests[0]
                .is_none_or(|oldest| now.duration_since(oldest) >= KEYFRAME_SWITCH_WINDOW),
        };
        if due {
            self.keyframe_requested = Some((packet.layer, now));
            self.recent_requests.rotate_left(1);
            self.recent_requests[KEYFRAME_SWITCH_BURST - 1] = Some(now);
        }
        Forwarding {
            packet: None,
            keyframe_request: due.then_some(packet.ssrc),
        }
    }

    fn record_activity(&mut self, packet: &LayerPacket, now: Instant) {
        let current = self.current.map(|(layer, _)| layer);
        let activity = &mut self.activity[packet.layer as usize];
        if activity
            .last_seen
            .is_none_or(|seen| now.duration_since(seen) >= CURRENT_LAYER_STALL)
        {
            activity.streak = 0;
        }
        if activity.last_timestamp != Some(packet.packet.header.timestamp) {
            activity.streak += 1;
            activity.frames_since_current += 1;
        }
        activity.last_seen = Some(now);
        activity.last_timestamp = Some(packet.packet.header.timestamp);
        if activity.stopped && activity.streak >= RECOVER_FRAMES {
            activity.stopped = false;
        }

        if current == Some(packet.layer) {
            for activity in &mut self.activity {
                activity.frames_since_current = 0;
            }
        } else if let Some(current) = current {
            let others_play = self
                .activity
                .iter()
                .any(|activity| activity.frames_since_current >= STALL_FRAMES);
            let current = &mut self.activity[current as usize];
            let silent = current
                .last_seen
                .is_none_or(|seen| now.duration_since(seen) >= CURRENT_LAYER_STALL);
            if silent && others_play {
                current.stopped = true;
            }
        }
    }

    /// The highest available layer at or below the target, else the lowest available one above it. A layer is
    /// available when it sent something recently and has not stopped.
    fn wanted_layer(&self, target: Layer, now: Instant) -> Option<Layer> {
        let available = |layer: &Layer| {
            let activity = &self.activity[*layer as usize];
            !activity.stopped
                && activity
                    .last_seen
                    .is_some_and(|seen| now.duration_since(seen) < LAYER_GONE)
        };
        let layers = [Layer::Low, Layer::Medium, Layer::High];
        layers
            .iter()
            .rev()
            .filter(|layer| **layer <= target)
            .find(|layer| available(layer))
            .or_else(|| {
                layers
                    .iter()
                    .filter(|layer| **layer > target)
                    .find(|layer| available(layer))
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
        self.drop_before = Some(header.sequence_number);
        self.keyframe_requested = None;
        for activity in &mut self.activity {
            activity.frames_since_current = 0;
        }
    }

    fn rewrite(&mut self, packet: &LayerPacket, now: Instant) -> Option<RtpPacket> {
        let mut forwarded = packet.packet.clone();
        let header = &mut forwarded.header;
        if let Some(switch_sequence) = self.drop_before {
            let distance = header.sequence_number.wrapping_sub(switch_sequence) as i16;
            if distance < 0 {
                return None;
            }
            if distance > REORDER_WINDOW {
                self.drop_before = None;
            }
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

/// The layer each receiver chose for each publisher's video, which that receiver's video writer follows. Only the
/// receiver's own forwarding changes; until it chooses, it gets the top layer.
#[derive(Clone, Default)]
pub struct ReceiveLayers {
    /// (receiver ID, publisher ID) -> the receiver's choice; `None` is video off.
    choices: Arc<Mutex<HashMap<(String, String), watch::Sender<Option<Layer>>>>>,
}

impl ReceiveLayers {
    /// Follows what `receiver_id` chose for `source_id`'s video. A choice made before the video arrived applies
    /// at once.
    pub fn follow(&self, receiver_id: &str, source_id: &str) -> watch::Receiver<Option<Layer>> {
        self.lock()
            .entry((receiver_id.to_string(), source_id.to_string()))
            .or_insert_with(|| watch::channel(Some(Layer::High)).0)
            .subscribe()
    }

    pub fn set(&self, receiver_id: &str, source_id: &str, target: Option<Layer>) {
        self.lock()
            .entry((receiver_id.to_string(), source_id.to_string()))
            .or_insert_with(|| watch::channel(Some(Layer::High)).0)
            .send_if_modified(|current| std::mem::replace(current, target) != target);
    }

    /// Drops every choice made by or for a participant who left. Their writers stop following.
    pub fn forget(&self, participant_id: &str) {
        self.lock().retain(|(receiver_id, source_id), _| {
            receiver_id != participant_id && source_id != participant_id
        });
    }

    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<(String, String), watch::Sender<Option<Layer>>>> {
        self.choices
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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
    use futures_util::FutureExt;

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
    fn switching_layers_back_and_forth_does_not_flood_the_sender_with_keyframe_requests() {
        let start = Instant::now();
        let mut forwarder = LayerForwarder::new(90_000);
        forwarder.set_target(Some(Layer::Low));
        forwarder.forward(&packet(Layer::Low, 1, 0, true), start);

        // The receiver flips between two layers every 50 ms for a second.
        let mut requests = Vec::new();
        for step in 0..20u16 {
            let (layer, ssrc) = if step % 2 == 0 {
                (Layer::High, HIGH)
            } else {
                (Layer::Medium, MEDIUM)
            };
            forwarder.set_target(Some(layer));
            let at = start + Duration::from_millis(50 * u64::from(step));
            let forwarding = forwarder.forward(&packet(layer, 100 + step, 0, false), at);
            if forwarding.keyframe_request == Some(ssrc) {
                requests.push(step);
            }
        }

        assert_eq!(requests, vec![0, 1, 2]);
        let later = start + Duration::from_millis(1_100);
        assert_eq!(
            forwarder
                .forward(&packet(Layer::Medium, 200, 0, false), later)
                .keyframe_request,
            Some(MEDIUM)
        );
    }

    /// Sends one frame of each layer per step, `step` apart, for `frames` steps starting at `from`.
    fn send_frames(
        forwarder: &mut LayerForwarder,
        layers: &[Layer],
        from: Instant,
        first_frame: u32,
        frames: u32,
        step: Duration,
    ) -> Vec<Forwarding> {
        let mut results = Vec::new();
        for frame in first_frame..first_frame + frames {
            let at = from + step * (frame - first_frame);
            for layer in layers {
                let seq = (frame % 65_536) as u16;
                results.push(forwarder.forward(&packet(*layer, seq, frame * 3_000, false), at));
            }
        }
        results
    }

    const FRAME: Duration = Duration::from_millis(33);

    #[test]
    fn falls_back_soon_after_the_selected_layer_stops_while_a_lower_one_plays() {
        let start = Instant::now();
        let mut forwarder = LayerForwarder::new(90_000);
        forwarder.forward(&packet(Layer::High, 0, 0, true), start);
        send_frames(
            &mut forwarder,
            &[Layer::Medium, Layer::High],
            start,
            1,
            30,
            FRAME,
        );
        assert_eq!(forwarder.source_ssrc(), Some(HIGH));

        // The sender stops the top layer, for example when its upload is congested; the half layer keeps playing.
        let stopped = start + FRAME * 30;
        let half_a_second = send_frames(&mut forwarder, &[Layer::Medium], stopped, 31, 15, FRAME);
        assert!(
            half_a_second
                .iter()
                .all(|forwarding| forwarding.keyframe_request.is_none())
        );
        let requests: Vec<_> = send_frames(
            &mut forwarder,
            &[Layer::Medium],
            stopped + FRAME * 15,
            46,
            15,
            FRAME,
        )
        .into_iter()
        .filter_map(|forwarding| forwarding.keyframe_request)
        .collect();
        assert_eq!(requests.first(), Some(&MEDIUM));

        let at = stopped + FRAME * 30;
        let switched = forwarder.forward(&packet(Layer::Medium, 61, 61 * 3_000, true), at);
        assert!(switched.packet.is_some());
        assert_eq!(forwarder.source_ssrc(), Some(MEDIUM));
        assert!(at.duration_since(stopped) < Duration::from_millis(1_100));
    }

    #[test]
    fn returns_to_a_stopped_layer_only_after_it_plays_steadily_again() {
        let start = Instant::now();
        let mut forwarder = LayerForwarder::new(90_000);
        forwarder.forward(&packet(Layer::High, 0, 0, true), start);
        send_frames(
            &mut forwarder,
            &[Layer::Medium, Layer::High],
            start,
            1,
            30,
            FRAME,
        );
        send_frames(
            &mut forwarder,
            &[Layer::Medium],
            start + FRAME * 30,
            31,
            40,
            FRAME,
        );
        forwarder.forward(
            &packet(Layer::Medium, 71, 71 * 3_000, true),
            start + FRAME * 70,
        );
        assert_eq!(forwarder.source_ssrc(), Some(MEDIUM));

        // The top layer flickers back for a few frames: the forwarder stays on the half layer.
        let flicker = send_frames(
            &mut forwarder,
            &[Layer::Medium, Layer::High],
            start + FRAME * 71,
            72,
            10,
            FRAME,
        );
        assert!(
            flicker
                .iter()
                .all(|forwarding| forwarding.keyframe_request.is_none())
        );
        send_frames(
            &mut forwarder,
            &[Layer::Medium],
            start + FRAME * 81,
            82,
            30,
            FRAME,
        );
        assert_eq!(forwarder.source_ssrc(), Some(MEDIUM));

        // Once it plays steadily for about a second, the forwarder asks for its keyframe and returns to it.
        let steady = send_frames(
            &mut forwarder,
            &[Layer::Medium, Layer::High],
            start + FRAME * 111,
            112,
            40,
            FRAME,
        );
        let first_request = steady
            .iter()
            .position(|forwarding| forwarding.keyframe_request == Some(HIGH));
        assert!(first_request.is_some_and(|index| index >= 2 * 25));
        forwarder.forward(
            &packet(Layer::High, 152, 152 * 3_000, true),
            start + FRAME * 152,
        );
        assert_eq!(forwarder.source_ssrc(), Some(HIGH));
    }

    #[test]
    fn a_still_screen_share_stays_on_the_top_layer() {
        let start = Instant::now();
        let mut forwarder = LayerForwarder::new(90_000);
        forwarder.forward(&packet(Layer::High, 0, 0, true), start);
        // One frame a second, each sent on the half layer just before the full one.
        let results = send_frames(
            &mut forwarder,
            &[Layer::Medium, Layer::High],
            start,
            1,
            20,
            Duration::from_secs(1),
        );
        assert!(
            results
                .iter()
                .all(|forwarding| forwarding.keyframe_request.is_none())
        );
        assert_eq!(forwarder.source_ssrc(), Some(HIGH));
    }

    #[test]
    fn asks_for_the_wanted_layer_at_once_when_it_changes() {
        let start = Instant::now();
        let mut forwarder = LayerForwarder::new(90_000);

        assert_eq!(
            forwarder
                .forward(&packet(Layer::Low, 1, 0, false), start)
                .keyframe_request,
            Some(LOW)
        );
        let soon = start + Duration::from_millis(50);
        assert_eq!(
            forwarder
                .forward(&packet(Layer::High, 1, 0, false), soon)
                .keyframe_request,
            Some(HIGH)
        );
    }

    #[test]
    fn keeps_forwarding_across_sequence_number_wraps() {
        let start = Instant::now();
        let mut audio = LayerForwarder::new(48_000);
        for index in 0..70_000u32 {
            let seq = 60_000u16.wrapping_add(index as u16);
            let forwarding = audio.forward(&packet(Layer::High, seq, index * 960, true), start);
            assert_eq!(
                out(&forwarding).map(|(_, out_seq, _)| out_seq),
                Some(seq),
                "audio packet {index}"
            );
        }

        let mut video = LayerForwarder::new(90_000);
        video.forward(&packet(Layer::Low, 10, 0, true), start);
        video.forward(&packet(Layer::High, 64_999, 0, false), start);
        let switched = video.forward(&packet(Layer::High, 65_000, 3_000, true), start);
        let first = out(&switched).unwrap().1;
        for index in 1..70_000u32 {
            let seq = 65_000u16.wrapping_add(index as u16);
            let forwarding =
                video.forward(&packet(Layer::High, seq, 3_000 + index * 30, false), start);
            assert_eq!(
                out(&forwarding).map(|(_, out_seq, _)| out_seq),
                Some(first.wrapping_add(index as u16)),
                "video packet {index}"
            );
        }
    }

    #[test]
    fn drops_late_packets_from_before_a_switch() {
        let start = Instant::now();
        let mut forwarder = LayerForwarder::new(90_000);
        forwarder.forward(&packet(Layer::Low, 10, 0, true), start);
        forwarder.forward(&packet(Layer::High, 400, 0, true), start);
        assert!(
            forwarder
                .forward(&packet(Layer::High, 401, 0, false), start)
                .packet
                .is_some()
        );
        assert!(
            forwarder
                .forward(&packet(Layer::High, 399, 0, false), start)
                .packet
                .is_none()
        );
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

    #[test]
    fn a_receivers_choice_reaches_only_its_own_forwarding() {
        let choices = ReceiveLayers::default();
        let mut ada = choices.follow("ada", "bob");
        let mut cy = choices.follow("cy", "bob");
        assert_eq!(*ada.borrow(), Some(Layer::High));

        choices.set("ada", "bob", Some(Layer::Low));

        assert!(ada.has_changed().unwrap());
        assert_eq!(*ada.borrow_and_update(), Some(Layer::Low));
        assert!(!cy.has_changed().unwrap());
        assert_eq!(*cy.borrow_and_update(), Some(Layer::High));
        assert_eq!(*choices.follow("ada", "dee").borrow(), Some(Layer::High));
    }

    #[test]
    fn video_off_and_back_reach_the_forwarding() {
        let choices = ReceiveLayers::default();
        let mut ada = choices.follow("ada", "bob");

        choices.set("ada", "bob", None);
        assert_eq!(*ada.borrow_and_update(), None);
        choices.set("ada", "bob", None);
        assert!(!ada.has_changed().unwrap());
        choices.set("ada", "bob", Some(Layer::Medium));
        assert_eq!(*ada.borrow_and_update(), Some(Layer::Medium));
    }

    #[test]
    fn a_choice_made_before_the_video_arrives_applies_when_it_does() {
        let choices = ReceiveLayers::default();
        choices.set("ada", "bob", Some(Layer::Low));

        assert_eq!(*choices.follow("ada", "bob").borrow(), Some(Layer::Low));
    }

    #[test]
    fn a_departed_participants_choices_are_forgotten() {
        let choices = ReceiveLayers::default();
        choices.set("ada", "bob", Some(Layer::Low));
        choices.set("bob", "ada", None);
        choices.set("cy", "dee", Some(Layer::Medium));
        let mut following = choices.follow("ada", "bob");

        choices.forget("ada");

        assert!(following.changed().now_or_never().unwrap().is_err());
        assert_eq!(*choices.follow("ada", "bob").borrow(), Some(Layer::High));
        assert_eq!(*choices.follow("bob", "ada").borrow(), Some(Layer::High));
        assert_eq!(*choices.follow("cy", "dee").borrow(), Some(Layer::Medium));
    }
}
