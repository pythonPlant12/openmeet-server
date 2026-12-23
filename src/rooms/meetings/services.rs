//! Meeting admission, which signaling and the meeting-room handlers share, the meeting chat rules (for signed-in
//! people and for guests), guests' meeting chat updates, and the meeting-room queries and writes other
//! features call.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use diesel::{
    deserialize::QueryableByName,
    prelude::*,
    sql_query,
    sql_types::{Bool, Uuid as SqlUuid},
};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::models::MeetingRoom;
use crate::{
    AppState,
    auth::{ChatActor, guest_passes::MeetingChatGuest},
    common::{ApiError, ApiResult},
    db::DbPool,
    rooms::history::services::has_joined,
    schema::{meeting_room_invitations, meeting_rooms},
    sfu::{participant::Participant, repository::RoomRepository},
    signaling::message::SignalingMessage,
    social::{
        conversations::services::ConversationAccess,
        groups::services::{GroupAccessPolicy, verify_group_password},
    },
};

/// Wrong passwords allowed per room within the window, so a room password cannot be guessed quickly.
const PASSWORD_ATTEMPT_LIMIT: usize = 10;
const PASSWORD_ATTEMPT_WINDOW: Duration = Duration::from_secs(60);

/// The result of checking whether someone may enter a meeting room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MeetingRoomAdmission {
    Allowed,
    PasswordRequired,
    WrongPassword,
    Denied(&'static str),
}

impl MeetingRoomAdmission {
    /// The message clients show; it is also how they tell the cases apart.
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Allowed => "",
            Self::PasswordRequired => "Meeting password required",
            Self::WrongPassword => "Incorrect meeting password",
            Self::Denied(reason) => reason,
        }
    }
}

/// Whether a room ID is safe to use as an SFU room and a meeting-room key.
pub(crate) fn is_valid_room_id(room_id: &str) -> bool {
    !room_id.is_empty()
        && room_id.len() <= 128
        && room_id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

/// Admission check for signaling joins. Rooms without an owner are open.
pub(crate) async fn admit_to_meeting_room(
    pool: &DbPool,
    room_id: &str,
    user_id: Option<Uuid>,
    password: Option<&str>,
) -> anyhow::Result<MeetingRoomAdmission> {
    let mut conn = pool.get().await?;
    let Some(room) = find_room(&mut conn, room_id).await? else {
        return Ok(MeetingRoomAdmission::Allowed);
    };
    let admission = admission_for(&mut conn, &room, user_id).await?;
    if admission != MeetingRoomAdmission::PasswordRequired {
        return Ok(admission);
    }
    let Some(password) = password.filter(|password| !password.is_empty()) else {
        return Ok(admission);
    };
    Ok(check_password(&room, password).await)
}

/// Who is in a meeting room's live SFU session at one moment. It is the one answer to "in the room" for the
/// meeting chat: who may write it, who a message goes to, and who hears of its changes. Reading it takes the
/// room lock, which can be busy while someone joins, so read it before opening a transaction and pass it in.
#[derive(Debug, Clone, Default)]
pub(crate) struct LiveRoom {
    room_id: String,
    participants: Vec<Participant>,
}

impl LiveRoom {
    /// The room's participants now, holding the room lock only to copy them. A closed room has nobody in it,
    /// and neither counts a signed-in user the room denies.
    pub(crate) async fn read(room_repo: &Arc<dyn RoomRepository>, room_id: &str) -> Self {
        let participants = match room_repo.get_room(room_id).await {
            Some(room) => {
                let room = room.read().await;
                if room.is_revoked() {
                    Vec::new()
                } else {
                    room.participants
                        .values()
                        .map(|connection| connection.participant.clone())
                        .filter(|participant| {
                            !participant
                                .user_id
                                .is_some_and(|user_id| room.is_user_denied(user_id))
                        })
                        .collect()
                }
            }
            None => Vec::new(),
        };
        Self {
            room_id: room_id.to_string(),
            participants,
        }
    }

    #[cfg(test)]
    fn of(room_id: &str, participants: Vec<Participant>) -> Self {
        Self {
            room_id: room_id.to_string(),
            participants,
        }
    }

    /// Whether the signed-in user has a connection in this room, which must be `room_id`.
    pub(crate) fn has_user(&self, room_id: &str, user_id: Uuid) -> bool {
        self.room_id == room_id
            && self
                .participants
                .iter()
                .any(|participant| participant.user_id == Some(user_id))
    }

    /// Whether the guest's connection is in the room their pass is for.
    pub(crate) fn has_guest(&self, guest: &MeetingChatGuest) -> bool {
        let guest_id = guest.guest_id().to_string();
        self.room_id == guest.room_id()
            && self
                .participants
                .iter()
                .any(|participant| participant.user_id.is_none() && participant.id == guest_id)
    }

    /// The signed-in people in the room, each once.
    pub(crate) fn users(&self) -> Vec<Uuid> {
        let mut seen = HashSet::new();
        self.participants
            .iter()
            .filter_map(|participant| participant.user_id)
            .filter(|user_id| seen.insert(*user_id))
            .collect()
    }

    /// Who a meeting chat message sent now by `sender` goes to: everyone else in the room.
    pub(crate) fn recipients(&self, sender: MeetingChatPerson) -> Vec<MeetingChatPerson> {
        recipients_in_room(&self.participants, sender)
    }
}

/// The one place that decides who may use a meeting chat: every check of a meeting chat conversation,
/// its messages, attachments, and read state comes here. Signed-in people may read and write while they are
/// in the room's live session (`live`, read for `room_id`). People who joined the room at least once may read
/// it afterwards, so meeting history can show it, but only people in the room may write. Fails with 403
/// otherwise.
pub(crate) async fn authorize_meeting_chat(
    conn: &mut AsyncPgConnection,
    live: &LiveRoom,
    room_id: &str,
    user_id: Uuid,
    access: ConversationAccess,
) -> ApiResult<()> {
    let is_connected = live.has_user(room_id, user_id);
    let joined_before = is_connected || has_joined(conn, room_id, user_id).await?;
    if meeting_chat_allows(access, is_connected, joined_before) {
        Ok(())
    } else {
        Err(ApiError::forbidden("Join the meeting to use its chat"))
    }
}

/// Who creates a room's meeting chat when someone opens it and it has none yet: only a signed-in person
/// (`opener`, `None` for a guest) who is in the live room. Guests never create one, so a guest pass cannot
/// make conversations for rooms nobody signed in uses, and a history reader does not create one either.
pub(crate) fn meeting_chat_creator(opener: Option<Uuid>, in_live_room: bool) -> Option<Uuid> {
    opener.filter(|_| in_live_room)
}

/// The guest side of [`authorize_meeting_chat`]: a guest pass is for the meeting chat of one room, and the
/// pass extractor has checked that the guest is still connected to it. They may read and write that meeting
/// chat only. Fails with 403 for any other room.
pub(crate) fn authorize_meeting_chat_guest(
    room_id: &str,
    guest: &MeetingChatGuest,
) -> ApiResult<()> {
    if guest.room_id() == room_id {
        Ok(())
    } else {
        Err(ApiError::forbidden("Join the meeting to use its chat"))
    }
}

/// How long a meeting chat change waits before guests hear of it, so a burst of changes reaches each guest as
/// one reload.
const GUEST_UPDATE_DELAY: Duration = Duration::from_millis(500);

/// Rooms with a guest update waiting to go out, shared by every request through `AppState`.
#[derive(Clone, Default)]
pub struct MeetingChatGuestUpdates {
    rooms: Arc<Mutex<HashSet<String>>>,
}

impl MeetingChatGuestUpdates {
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks the room as waiting. Returns `false` when it already was, so the waiting update covers this change.
    fn claim(&self, room_id: &str) -> bool {
        self.rooms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(room_id.to_string())
    }

    fn release(&self, room_id: &str) {
        self.rooms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(room_id);
    }
}

/// Tells the guests in the room that its meeting chat changed, so they reload it. Guests have no social
/// events connection; signed-in people learn it there. Changes within [`GUEST_UPDATE_DELAY`] share one update,
/// so a busy chat does not make every guest reload on every message. Runs in the background: the room lock can
/// be busy while someone joins, and the caller's response must not wait for it.
pub(crate) fn notify_meeting_chat_guests(state: &AppState, room_id: &str, conversation_id: Uuid) {
    let pending = state.meeting_chat_guest_updates.clone();
    if !pending.claim(room_id) {
        return;
    }
    let room_repo = Arc::clone(&state.room_repo);
    let room_id = room_id.to_string();
    tokio::spawn(async move {
        tokio::time::sleep(GUEST_UPDATE_DELAY).await;
        // Released before sending: a change after this point gets its own update.
        pending.release(&room_id);
        let Some(room) = room_repo.get_room(&room_id).await else {
            return;
        };
        let room = room.read().await;
        for participant in room.participants.values() {
            let is_guest = participant.participant.user_id.is_none()
                && participant.participant.screen_share_of.is_none();
            if is_guest {
                let _ = participant.send(SignalingMessage::MeetingChatChanged { conversation_id });
            }
        }
    });
}

/// Someone in a meeting room who takes part in its meeting chat: a signed-in user, or a guest by their in-room
/// identity, the SFU participant ID of their connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum MeetingChatPerson {
    User(Uuid),
    Guest(Uuid),
}

impl From<&ChatActor> for MeetingChatPerson {
    fn from(actor: &ChatActor) -> Self {
        match actor {
            ChatActor::User(user) => Self::User(user.id()),
            ChatActor::Guest(guest) => Self::Guest(guest.guest_id()),
        }
    }
}

/// Everyone in the room except the sender, each person once: a signed-in user with several connections counts
/// once, and screen shares are no one.
fn recipients_in_room(
    participants: &[Participant],
    sender: MeetingChatPerson,
) -> Vec<MeetingChatPerson> {
    let mut seen = HashSet::new();
    participants
        .iter()
        .filter(|participant| participant.screen_share_of.is_none())
        .filter_map(|participant| match participant.user_id {
            Some(user_id) => Some(MeetingChatPerson::User(user_id)),
            None => Uuid::parse_str(&participant.id)
                .ok()
                .map(MeetingChatPerson::Guest),
        })
        .filter(|person| *person != sender && seen.insert(*person))
        .collect()
}

fn meeting_chat_allows(
    access: ConversationAccess,
    is_connected: bool,
    joined_before: bool,
) -> bool {
    match access {
        ConversationAccess::Read => is_connected || joined_before,
        ConversationAccess::Write => is_connected,
    }
}

/// Access policies of the given rooms, for history lists.
pub(crate) async fn room_policies(
    conn: &mut AsyncPgConnection,
    room_ids: &[String],
) -> QueryResult<HashMap<String, GroupAccessPolicy>> {
    Ok(meeting_rooms::table
        .filter(meeting_rooms::room_id.eq_any(room_ids))
        .select((meeting_rooms::room_id, meeting_rooms::access_policy))
        .load::<(String, String)>(conn)
        .await?
        .into_iter()
        .filter_map(|(room_id, policy)| {
            GroupAccessPolicy::from_db_value(&policy).map(|policy| (room_id, policy))
        })
        .collect())
}

/// Deletes the user's meeting rooms, with their invitations, and every invitation the user sent or
/// received, for account deletion. The links of deleted rooms stay usable as open rooms, as rooms
/// without an owner always were. The caller has authorized the deletion and runs this inside its
/// transaction.
pub(crate) async fn delete_user_data(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
) -> QueryResult<()> {
    diesel::delete(
        meeting_room_invitations::table.filter(
            meeting_room_invitations::user_id
                .eq(user_id)
                .or(meeting_room_invitations::invited_by.eq(user_id)),
        ),
    )
    .execute(conn)
    .await?;
    diesel::delete(meeting_rooms::table.filter(meeting_rooms::owner_id.eq(user_id)))
        .execute(conn)
        .await?;
    Ok(())
}

pub(super) async fn find_room(
    conn: &mut AsyncPgConnection,
    room_id: &str,
) -> QueryResult<Option<MeetingRoom>> {
    meeting_rooms::table
        .find(room_id)
        .select(MeetingRoom::as_select())
        .first(conn)
        .await
        .optional()
}

pub(super) async fn admission_for(
    conn: &mut AsyncPgConnection,
    room: &MeetingRoom,
    user_id: Option<Uuid>,
) -> QueryResult<MeetingRoomAdmission> {
    let policy = room.policy();
    let (is_invited, is_eligible) = match user_id {
        Some(user_id) => (
            is_invited(conn, &room.room_id, user_id).await?,
            is_eligible(conn, policy, room.owner_id, user_id).await?,
        ),
        None => (false, false),
    };
    Ok(admission_without_password(
        policy,
        user_id == Some(room.owner_id),
        is_invited,
        is_eligible,
        user_id.is_some(),
    ))
}

/// Whether the policy's friendship rule admits the user. Open and password rooms admit everyone here;
/// the password is checked separately.
pub(super) async fn is_eligible(
    conn: &mut AsyncPgConnection,
    policy: GroupAccessPolicy,
    owner_id: Uuid,
    user_id: Uuid,
) -> QueryResult<bool> {
    #[derive(QueryableByName)]
    struct Eligibility {
        #[diesel(sql_type = Bool)]
        eligible: bool,
    }
    let query = match policy {
        GroupAccessPolicy::Open | GroupAccessPolicy::Password => return Ok(true),
        GroupAccessPolicy::FriendsOnly => {
            "SELECT EXISTS (
                SELECT 1 FROM friendships
                WHERE status = 'accepted'
                  AND ((requester_id = $1 AND addressee_id = $2) OR (requester_id = $2 AND addressee_id = $1))
            ) AS eligible"
        }
        GroupAccessPolicy::FriendsOfFriends => {
            "WITH owner_friends AS (
                SELECT CASE WHEN requester_id = $1 THEN addressee_id ELSE requester_id END AS id
                FROM friendships
                WHERE status = 'accepted' AND (requester_id = $1 OR addressee_id = $1)
            )
            SELECT $2 IN (SELECT id FROM owner_friends) OR EXISTS (
                SELECT 1 FROM friendships AS link
                WHERE link.status = 'accepted'
                  AND ((link.requester_id = $2 AND link.addressee_id IN (SELECT id FROM owner_friends))
                    OR (link.addressee_id = $2 AND link.requester_id IN (SELECT id FROM owner_friends)))
            ) AS eligible"
        }
    };
    Ok(sql_query(query)
        .bind::<SqlUuid, _>(owner_id)
        .bind::<SqlUuid, _>(user_id)
        .get_result::<Eligibility>(conn)
        .await?
        .eligible)
}

/// Decides admission without the password: `PasswordRequired` means only a correct password is missing.
fn admission_without_password(
    policy: GroupAccessPolicy,
    is_owner: bool,
    is_invited: bool,
    is_eligible: bool,
    is_signed_in: bool,
) -> MeetingRoomAdmission {
    if is_owner || is_invited {
        return MeetingRoomAdmission::Allowed;
    }
    match policy {
        GroupAccessPolicy::Open => MeetingRoomAdmission::Allowed,
        GroupAccessPolicy::Password => MeetingRoomAdmission::PasswordRequired,
        GroupAccessPolicy::FriendsOnly | GroupAccessPolicy::FriendsOfFriends if !is_signed_in => {
            MeetingRoomAdmission::Denied("Sign in to join this meeting")
        }
        GroupAccessPolicy::FriendsOnly if !is_eligible => {
            MeetingRoomAdmission::Denied("This meeting is limited to the host's friends")
        }
        GroupAccessPolicy::FriendsOfFriends if !is_eligible => MeetingRoomAdmission::Denied(
            "This meeting is limited to the host's friends and their friends",
        ),
        _ => MeetingRoomAdmission::Allowed,
    }
}

async fn check_password(room: &MeetingRoom, password: &str) -> MeetingRoomAdmission {
    if !failed_password_attempts(&room.room_id, false) {
        return MeetingRoomAdmission::Denied("Too many password attempts. Try again in a minute.");
    }
    let matches = verify_group_password(room.password_hash.clone(), Some(password.to_string()))
        .await
        .unwrap_or(false);
    if matches {
        MeetingRoomAdmission::Allowed
    } else {
        failed_password_attempts(&room.room_id, true);
        MeetingRoomAdmission::WrongPassword
    }
}

/// Wrong passwords per room in a sliding window. Returns whether another attempt is allowed, after
/// recording a failure when `record_failure` is set. Correct passwords are never counted, so many people
/// joining at once are not locked out.
fn failed_password_attempts(room_id: &str, record_failure: bool) -> bool {
    static FAILURES: OnceLock<Mutex<HashMap<String, VecDeque<Instant>>>> = OnceLock::new();
    let Ok(mut failures) = FAILURES.get_or_init(Default::default).lock() else {
        return false;
    };
    let now = Instant::now();
    failures.retain(|_, times| {
        while times
            .front()
            .is_some_and(|time| now.duration_since(*time) >= PASSWORD_ATTEMPT_WINDOW)
        {
            times.pop_front();
        }
        !times.is_empty()
    });
    let times = failures.entry(room_id.to_string()).or_default();
    if record_failure {
        times.push_back(now);
    }
    times.len() < PASSWORD_ATTEMPT_LIMIT
}

async fn is_invited(
    conn: &mut AsyncPgConnection,
    room_id: &str,
    user_id: Uuid,
) -> QueryResult<bool> {
    Ok(meeting_room_invitations::table
        .find((room_id, user_id))
        .select(meeting_room_invitations::user_id)
        .first::<Uuid>(conn)
        .await
        .optional()?
        .is_some())
}

#[cfg(test)]
mod tests {
    use super::{
        LiveRoom, MeetingChatGuestUpdates, MeetingChatPerson, MeetingRoomAdmission,
        admission_without_password, authorize_meeting_chat_guest, failed_password_attempts,
        is_valid_room_id, meeting_chat_allows, meeting_chat_creator, recipients_in_room,
    };
    use crate::{
        auth::guest_passes::MeetingChatGuest,
        sfu::participant::Participant,
        social::{
            conversations::services::ConversationAccess, groups::services::GroupAccessPolicy,
        },
    };
    use uuid::Uuid;

    fn person(id: Uuid, user_id: Option<Uuid>, screen_share_of: Option<Uuid>) -> Participant {
        let mut participant = Participant::new(id.to_string(), "Someone".to_string());
        participant.user_id = user_id;
        participant.screen_share_of = screen_share_of.map(|id| id.to_string());
        participant
    }

    #[test]
    fn a_meeting_chat_message_goes_to_everyone_else_in_the_room() {
        let (sender, sender_tab, sender_other_tab) =
            (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let (presenter, presenter_tab, presenter_screen) =
            (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let guest = Uuid::new_v4();
        let room = [
            person(sender_tab, Some(sender), None),
            person(sender_other_tab, Some(sender), None),
            person(presenter_tab, Some(presenter), None),
            person(presenter_screen, Some(presenter), Some(presenter_tab)),
            person(guest, None, None),
        ];

        let mut recipients = recipients_in_room(&room, MeetingChatPerson::User(sender));
        recipients.sort_by_key(|recipient| format!("{recipient:?}"));

        let mut expected = vec![
            MeetingChatPerson::User(presenter),
            MeetingChatPerson::Guest(guest),
        ];
        expected.sort_by_key(|recipient| format!("{recipient:?}"));
        assert_eq!(recipients, expected);
    }

    #[test]
    fn a_guests_meeting_chat_message_goes_to_everyone_but_that_guest() {
        let (user, guest, other_guest) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let room = [
            person(Uuid::new_v4(), Some(user), None),
            person(guest, None, None),
            person(other_guest, None, None),
        ];

        let recipients = recipients_in_room(&room, MeetingChatPerson::Guest(guest));

        assert_eq!(recipients.len(), 2);
        assert!(recipients.contains(&MeetingChatPerson::User(user)));
        assert!(recipients.contains(&MeetingChatPerson::Guest(other_guest)));
    }

    #[test]
    fn the_live_room_tells_who_is_in_it() {
        let (user, user_tab, user_screen) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let guest = Uuid::new_v4();
        let room = LiveRoom::of(
            "room-1",
            vec![
                person(user_tab, Some(user), None),
                person(user_screen, Some(user), Some(user_tab)),
                person(guest, None, None),
            ],
        );

        assert!(room.has_user("room-1", user));
        assert!(!room.has_user("room-2", user));
        assert!(!room.has_user("room-1", Uuid::new_v4()));
        assert!(room.has_guest(&MeetingChatGuest::for_test("room-1", guest, "Ada")));
        assert!(!room.has_guest(&MeetingChatGuest::for_test("room-2", guest, "Ada")));
        assert!(!room.has_guest(&MeetingChatGuest::for_test("room-1", Uuid::new_v4(), "Ada")));
        assert_eq!(room.users(), vec![user]);
    }

    #[test]
    fn guests_never_create_a_meeting_chat() {
        assert_eq!(meeting_chat_creator(None, true), None);
        assert_eq!(meeting_chat_creator(None, false), None);
    }

    #[test]
    fn only_a_signed_in_person_in_the_live_room_creates_the_meeting_chat() {
        let user = Uuid::new_v4();

        assert_eq!(meeting_chat_creator(Some(user), true), Some(user));
        assert_eq!(meeting_chat_creator(Some(user), false), None);
    }

    #[test]
    fn people_in_the_room_read_and_write_the_meeting_chat() {
        for access in [ConversationAccess::Read, ConversationAccess::Write] {
            assert!(meeting_chat_allows(access, true, true));
        }
    }

    #[test]
    fn people_who_joined_before_only_read_the_meeting_chat() {
        assert!(meeting_chat_allows(ConversationAccess::Read, false, true));
        assert!(!meeting_chat_allows(ConversationAccess::Write, false, true));
    }

    #[test]
    fn people_who_never_joined_cannot_use_the_meeting_chat() {
        for access in [ConversationAccess::Read, ConversationAccess::Write] {
            assert!(!meeting_chat_allows(access, false, false));
        }
    }

    #[test]
    fn a_guest_pass_opens_only_the_meeting_chat_of_its_room() {
        let guest = MeetingChatGuest::for_test("room-1", uuid::Uuid::new_v4(), "Ada");

        assert!(authorize_meeting_chat_guest("room-1", &guest).is_ok());
        assert!(authorize_meeting_chat_guest("room-2", &guest).is_err());
        assert!(authorize_meeting_chat_guest("room-1-extra", &guest).is_err());
    }

    #[test]
    fn changes_to_a_rooms_meeting_chat_share_one_pending_guest_update() {
        let pending = MeetingChatGuestUpdates::new();

        assert!(pending.claim("room-1"));
        assert!(!pending.claim("room-1"));
        assert!(pending.claim("room-2"));

        pending.release("room-1");
        assert!(pending.claim("room-1"));
    }

    #[test]
    fn validates_room_ids() {
        assert!(is_valid_room_id("abc-123_room"));
        assert!(!is_valid_room_id(""));
        assert!(!is_valid_room_id("room with spaces"));
        assert!(!is_valid_room_id(&"a".repeat(129)));
    }

    #[test]
    fn owners_and_invited_people_always_get_in() {
        for policy in [
            GroupAccessPolicy::Password,
            GroupAccessPolicy::FriendsOnly,
            GroupAccessPolicy::FriendsOfFriends,
        ] {
            assert_eq!(
                admission_without_password(policy, true, false, false, true),
                MeetingRoomAdmission::Allowed
            );
            assert_eq!(
                admission_without_password(policy, false, true, false, true),
                MeetingRoomAdmission::Allowed
            );
        }
    }

    #[test]
    fn policies_admit_the_right_people() {
        use GroupAccessPolicy::*;
        assert_eq!(
            admission_without_password(Open, false, false, false, false),
            MeetingRoomAdmission::Allowed
        );
        assert_eq!(
            admission_without_password(Password, false, false, true, false),
            MeetingRoomAdmission::PasswordRequired
        );
        assert!(matches!(
            admission_without_password(FriendsOnly, false, false, false, false),
            MeetingRoomAdmission::Denied("Sign in to join this meeting")
        ));
        assert!(matches!(
            admission_without_password(FriendsOnly, false, false, false, true),
            MeetingRoomAdmission::Denied(_)
        ));
        assert_eq!(
            admission_without_password(FriendsOfFriends, false, false, true, true),
            MeetingRoomAdmission::Allowed
        );
    }

    #[test]
    fn limits_wrong_password_attempts_per_room() {
        let room = uuid::Uuid::new_v4().to_string();
        for _ in 0..20 {
            assert!(failed_password_attempts(&room, false));
        }
        for attempt in 1..=10 {
            assert_eq!(failed_password_attempts(&room, true), attempt < 10);
        }
        assert!(!failed_password_attempts(&room, false));
        assert!(failed_password_attempts(
            &uuid::Uuid::new_v4().to_string(),
            false
        ));
    }
}
