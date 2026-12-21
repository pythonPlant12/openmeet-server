//! Guest passes: what lets a guest, who has no account, use the meeting chat of the room they are connected
//! to. Signaling issues one when a guest joins a meeting room and revokes it when their connection ends, so
//! a pass lives exactly as long as one connected session. Passes are kept only in memory: a server restart
//! ends them all.
//!
//! A pass is a random secret, not a JWT. Clients send it as `Authorization: Guest <token>`, a scheme that the
//! signed-in user extractors reject before they read the token, so a pass is never mistaken for an access
//! token. Only [`super::extractors::ChatActor`] accepts it, and only the meeting chat routes take that.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Messages one guest may send within [`MESSAGE_RATE_WINDOW`]. Guests are anonymous and any guest connection
/// gets a pass, so each pass and each room has a budget, as the chat over signaling had.
const MESSAGE_RATE_LIMIT: usize = 10;
/// Messages all guests of one room may send together within [`MESSAGE_RATE_WINDOW`].
const ROOM_MESSAGE_LIMIT: usize = 50;
const MESSAGE_RATE_WINDOW: Duration = Duration::from_secs(5);
/// Attachment bytes one guest, and all guests of one room together, may upload within [`UPLOAD_WINDOW`].
const PASS_UPLOAD_BYTES: u64 = 50 * 1024 * 1024;
const ROOM_UPLOAD_BYTES: u64 = 150 * 1024 * 1024;
const UPLOAD_WINDOW: Duration = Duration::from_secs(10 * 60);

type TokenHash = [u8; 32];

/// The live guest passes of this process. Cloning shares them.
#[derive(Clone, Default)]
pub struct GuestPasses {
    passes: Arc<Mutex<Passes>>,
}

#[derive(Default)]
struct Passes {
    by_token: HashMap<TokenHash, GuestPass>,
    token_by_participant: HashMap<String, TokenHash>,
    /// Per room, so leaving and rejoining does not reset it. A room's entry goes once its windows are empty.
    rooms: HashMap<String, RoomBudgets>,
}

struct GuestPass {
    guest: MeetingChatGuest,
    last_read_sequence: i64,
    messages: Budget,
    uploads: Budget,
}

struct RoomBudgets {
    messages: Budget,
    uploads: Budget,
}

impl Default for RoomBudgets {
    fn default() -> Self {
        Self {
            messages: Budget::new(ROOM_MESSAGE_LIMIT as u64, MESSAGE_RATE_WINDOW),
            uploads: Budget::new(ROOM_UPLOAD_BYTES, UPLOAD_WINDOW),
        }
    }
}

/// A sliding-window allowance: at most `limit` in total within `window`.
struct Budget {
    limit: u64,
    window: Duration,
    spent: VecDeque<(Instant, u64)>,
}

impl Budget {
    fn new(limit: u64, window: Duration) -> Self {
        Self {
            limit,
            window,
            spent: VecDeque::new(),
        }
    }

    fn forget_expired(&mut self, now: Instant) {
        while self
            .spent
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) >= self.window)
        {
            self.spent.pop_front();
        }
    }

    fn fits(&mut self, now: Instant, amount: u64) -> bool {
        self.forget_expired(now);
        let used: u64 = self.spent.iter().map(|(_, amount)| amount).sum();
        used.saturating_add(amount) <= self.limit
    }

    fn spend(&mut self, now: Instant, amount: u64) {
        self.spent.push_back((now, amount));
    }

    fn is_empty(&mut self, now: Instant) -> bool {
        self.forget_expired(now);
        self.spent.is_empty()
    }
}

/// A connected guest whose pass the request carries: the room they are in, their in-room identity (the SFU
/// participant ID of their connection), and their display name. Only this module constructs it, so a
/// function that takes one has proof that a live pass was presented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MeetingChatGuest {
    room_id: String,
    guest_id: Uuid,
    name: String,
}

impl MeetingChatGuest {
    /// The SFU room, and so the only meeting chat, the pass is for.
    pub(crate) fn room_id(&self) -> &str {
        &self.room_id
    }

    /// The guest's in-room identity: the SFU participant ID of their connection. It is not a secret.
    pub(crate) fn guest_id(&self) -> Uuid {
        self.guest_id
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    #[cfg(test)]
    pub(crate) fn for_test(room_id: &str, guest_id: Uuid, name: &str) -> Self {
        Self {
            room_id: room_id.to_string(),
            guest_id,
            name: name.to_string(),
        }
    }
}

impl GuestPasses {
    pub fn new() -> Self {
        Self::default()
    }

    /// Issues the pass of a guest who just joined `room_id` as `participant_id`, and returns its token. A
    /// connection has at most one pass, so a new one replaces the old. Returns `None` when the participant ID
    /// is not a UUID, which signaling never assigns.
    pub fn issue(&self, room_id: &str, participant_id: &str, name: &str) -> Option<String> {
        let guest_id = Uuid::parse_str(participant_id).ok()?;
        // Two v4 UUIDs: 244 random bits from the operating system's generator, as refresh tokens use.
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let pass = GuestPass {
            guest: MeetingChatGuest {
                room_id: room_id.to_string(),
                guest_id,
                name: name.to_string(),
            },
            last_read_sequence: 0,
            messages: Budget::new(MESSAGE_RATE_LIMIT as u64, MESSAGE_RATE_WINDOW),
            uploads: Budget::new(PASS_UPLOAD_BYTES, UPLOAD_WINDOW),
        };
        let mut passes = self.lock();
        let hash = hash_token(&token);
        if let Some(old) = passes
            .token_by_participant
            .insert(participant_id.to_string(), hash)
        {
            passes.by_token.remove(&old);
        }
        passes.by_token.insert(hash, pass);
        Some(token)
    }

    /// Ends the pass of the participant's connection, if it has one. Signaling calls it on every exit path of
    /// the connection.
    pub fn revoke(&self, participant_id: &str) {
        let mut passes = self.lock();
        if let Some(hash) = passes.token_by_participant.remove(participant_id) {
            passes.by_token.remove(&hash);
        }
    }

    /// The guest whose live pass has this token.
    pub(crate) fn find(&self, token: &str) -> Option<MeetingChatGuest> {
        self.lock()
            .by_token
            .get(&hash_token(token))
            .map(|pass| pass.guest.clone())
    }

    /// The highest sequence the guest has read in their meeting chat, kept with the pass.
    pub(crate) fn last_read_sequence(&self, guest: &MeetingChatGuest) -> i64 {
        self.with_pass(guest, |pass| pass.last_read_sequence)
            .unwrap_or(0)
    }

    /// Advances the guest's read progress. It never moves back.
    pub(crate) fn mark_read(&self, guest: &MeetingChatGuest, sequence: i64) {
        self.with_pass(guest, |pass| {
            pass.last_read_sequence = pass.last_read_sequence.max(sequence);
        });
    }

    /// Whether the guest's pass is still live: their connection has not left.
    pub(crate) fn is_live(&self, guest: &MeetingChatGuest) -> bool {
        self.with_pass(guest, |pass| pass.guest == *guest)
            .unwrap_or(false)
    }

    /// Records a message the guest sends, unless it would exceed their budget or their room's. Returns whether
    /// to send it.
    pub(crate) fn allow_message(&self, guest: &MeetingChatGuest) -> bool {
        self.spend(
            guest,
            1,
            |pass| &mut pass.messages,
            |room| &mut room.messages,
        )
    }

    /// Records attachment bytes the guest uploads, unless they would exceed their budget or their room's.
    /// Returns whether to store them.
    pub(crate) fn allow_upload(&self, guest: &MeetingChatGuest, bytes: u64) -> bool {
        self.spend(
            guest,
            bytes,
            |pass| &mut pass.uploads,
            |room| &mut room.uploads,
        )
    }

    /// Spends `amount` from the pass's budget and the room's together, or from neither when either is short.
    fn spend(
        &self,
        guest: &MeetingChatGuest,
        amount: u64,
        pass_budget: impl Fn(&mut GuestPass) -> &mut Budget,
        room_budget: impl Fn(&mut RoomBudgets) -> &mut Budget,
    ) -> bool {
        let now = Instant::now();
        let mut passes = self.lock();
        let Passes {
            by_token,
            token_by_participant,
            rooms,
        } = &mut *passes;
        let Some(pass) = token_by_participant
            .get(&guest.guest_id.to_string())
            .and_then(|hash| by_token.get_mut(hash))
        else {
            return false;
        };
        rooms.retain(|_, room| !(room.messages.is_empty(now) && room.uploads.is_empty(now)));
        let room = rooms.entry(pass.guest.room_id.clone()).or_default();
        let fits = pass_budget(pass).fits(now, amount) && room_budget(room).fits(now, amount);
        if fits {
            pass_budget(pass).spend(now, amount);
            room_budget(room).spend(now, amount);
        }
        fits
    }

    fn with_pass<T>(
        &self,
        guest: &MeetingChatGuest,
        f: impl FnOnce(&mut GuestPass) -> T,
    ) -> Option<T> {
        let mut passes = self.lock();
        let hash = *passes
            .token_by_participant
            .get(&guest.guest_id.to_string())?;
        passes.by_token.get_mut(&hash).map(f)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Passes> {
        // A panic while holding the lock leaves only plain maps behind, which stay consistent.
        self.passes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn hash_token(token: &str) -> TokenHash {
    Sha256::digest(token.as_bytes()).into()
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::{
        GuestPasses, MESSAGE_RATE_LIMIT, PASS_UPLOAD_BYTES, ROOM_MESSAGE_LIMIT, ROOM_UPLOAD_BYTES,
    };

    fn participant() -> String {
        Uuid::new_v4().to_string()
    }

    #[test]
    fn a_pass_names_its_guest_room_and_identity() {
        let passes = GuestPasses::new();
        let participant_id = participant();

        let token = passes.issue("room-1", &participant_id, "Ada").unwrap();
        let guest = passes.find(&token).unwrap();

        assert_eq!(guest.room_id(), "room-1");
        assert_eq!(guest.guest_id().to_string(), participant_id);
        assert_eq!(guest.name(), "Ada");
    }

    #[test]
    fn tokens_are_long_random_secrets() {
        let passes = GuestPasses::new();
        let first = passes.issue("room-1", &participant(), "Ada").unwrap();
        let second = passes.issue("room-1", &participant(), "Ada").unwrap();

        assert_eq!(first.len(), 64);
        assert_ne!(first, second);
        assert!(passes.find("not-a-pass").is_none());
        assert!(passes.find("").is_none());
    }

    #[test]
    fn leaving_ends_the_pass() {
        let passes = GuestPasses::new();
        let participant_id = participant();
        let other = participant();
        let token = passes.issue("room-1", &participant_id, "Ada").unwrap();
        let other_token = passes.issue("room-1", &other, "Bob").unwrap();

        passes.revoke(&participant_id);

        assert!(passes.find(&token).is_none());
        assert!(passes.find(&other_token).is_some());
    }

    #[test]
    fn a_new_pass_for_the_same_connection_replaces_the_old() {
        let passes = GuestPasses::new();
        let participant_id = participant();
        let old = passes.issue("room-1", &participant_id, "Ada").unwrap();

        let new = passes.issue("room-1", &participant_id, "Ada").unwrap();

        assert!(passes.find(&old).is_none());
        assert!(passes.find(&new).is_some());
    }

    #[test]
    fn only_signaling_participant_ids_get_a_pass() {
        assert!(
            GuestPasses::new()
                .issue("room-1", "peer-1", "Ada")
                .is_none()
        );
    }

    #[test]
    fn read_progress_stays_with_the_pass_and_never_moves_back() {
        let passes = GuestPasses::new();
        let token = passes.issue("room-1", &participant(), "Ada").unwrap();
        let guest = passes.find(&token).unwrap();

        passes.mark_read(&guest, 12);
        passes.mark_read(&guest, 5);

        assert_eq!(passes.last_read_sequence(&guest), 12);
    }

    #[test]
    fn a_room_has_one_message_budget_for_all_its_guests() {
        let passes = GuestPasses::new();
        let guests: Vec<_> = (0..ROOM_MESSAGE_LIMIT / MESSAGE_RATE_LIMIT + 1)
            .map(|_| {
                let token = passes.issue("room-1", &participant(), "Guest").unwrap();
                passes.find(&token).unwrap()
            })
            .collect();

        let sent = guests
            .iter()
            .flat_map(|guest| (0..MESSAGE_RATE_LIMIT).map(move |_| guest))
            .filter(|guest| passes.allow_message(guest))
            .count();

        assert_eq!(sent, ROOM_MESSAGE_LIMIT);
        let elsewhere = passes.find(&passes.issue("room-2", &participant(), "Bob").unwrap());
        assert!(passes.allow_message(&elsewhere.unwrap()));
    }

    #[test]
    fn guests_have_an_upload_budget_per_pass_and_per_room() {
        let passes = GuestPasses::new();
        let first = passes
            .find(&passes.issue("room-1", &participant(), "Ada").unwrap())
            .unwrap();

        assert!(passes.allow_upload(&first, PASS_UPLOAD_BYTES));
        assert!(!passes.allow_upload(&first, 1));

        let mut room_total = PASS_UPLOAD_BYTES;
        while room_total + PASS_UPLOAD_BYTES <= ROOM_UPLOAD_BYTES {
            let guest = passes
                .find(&passes.issue("room-1", &participant(), "Guest").unwrap())
                .unwrap();
            assert!(passes.allow_upload(&guest, PASS_UPLOAD_BYTES));
            room_total += PASS_UPLOAD_BYTES;
        }
        let late = passes
            .find(&passes.issue("room-1", &participant(), "Late").unwrap())
            .unwrap();
        assert!(!passes.allow_upload(&late, ROOM_UPLOAD_BYTES - room_total + 1));

        let elsewhere = passes
            .find(&passes.issue("room-2", &participant(), "Bob").unwrap())
            .unwrap();
        assert!(passes.allow_upload(&elsewhere, PASS_UPLOAD_BYTES));
    }

    #[test]
    fn a_guest_is_live_only_while_their_pass_is() {
        let passes = GuestPasses::new();
        let participant_id = participant();
        let guest = passes
            .find(&passes.issue("room-1", &participant_id, "Ada").unwrap())
            .unwrap();
        assert!(passes.is_live(&guest));

        passes.revoke(&participant_id);

        assert!(!passes.is_live(&guest));
    }

    #[test]
    fn guests_have_a_message_budget_and_none_after_leaving() {
        let passes = GuestPasses::new();
        let participant_id = participant();
        let token = passes.issue("room-1", &participant_id, "Ada").unwrap();
        let guest = passes.find(&token).unwrap();

        for _ in 0..MESSAGE_RATE_LIMIT {
            assert!(passes.allow_message(&guest));
        }
        assert!(!passes.allow_message(&guest));

        let other = passes.find(&passes.issue("room-1", &participant(), "Bob").unwrap());
        assert!(passes.allow_message(&other.unwrap()));

        passes.revoke(&participant_id);
        assert_eq!(passes.last_read_sequence(&guest), 0);
        assert!(!passes.allow_message(&guest));
    }
}
