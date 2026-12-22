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
    auth::guest_passes::MeetingChatGuest,
    common::{ApiError, ApiResult},
    db::DbPool,
    rooms::history::services::{connected_users, has_joined},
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

/// The one place that decides who may use a meeting chat: every check of a meeting chat conversation,
/// its messages, attachments, and read state comes here. Signed-in people may read and write while they are
/// connected to the room's live session. People who joined the room at least once may read it afterwards, so
/// meeting history can show it, but only people in the room may write. Fails with 403 otherwise.
pub(crate) async fn authorize_meeting_chat(
    conn: &mut AsyncPgConnection,
    room_id: &str,
    user_id: Uuid,
    access: ConversationAccess,
) -> ApiResult<()> {
    let is_connected = connected_users(conn, room_id).await?.contains(&user_id);
    let has_joined = is_connected || has_joined(conn, room_id, user_id).await?;
    if meeting_chat_allows(access, is_connected, has_joined) {
        Ok(())
    } else {
        Err(ApiError::forbidden("Join the meeting to use its chat"))
    }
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

/// Rooms with a guest update waiting to go out.
#[derive(Default)]
struct PendingGuestUpdates {
    rooms: Mutex<HashSet<String>>,
}

impl PendingGuestUpdates {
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
pub(crate) fn notify_meeting_chat_guests(
    room_repo: &Arc<dyn RoomRepository>,
    room_id: &str,
    conversation_id: Uuid,
) {
    static PENDING: OnceLock<PendingGuestUpdates> = OnceLock::new();
    let pending = PENDING.get_or_init(Default::default);
    if !pending.claim(room_id) {
        return;
    }
    let room_repo = Arc::clone(room_repo);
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

/// Who a meeting chat message sent now by `sender` goes to: everyone else in the room. Reads the SFU room,
/// which knows who is in it at this moment, and holds its lock only to copy the participants.
pub(crate) async fn meeting_message_recipients(
    room_repo: &Arc<dyn RoomRepository>,
    room_id: &str,
    sender: MeetingChatPerson,
) -> Vec<MeetingChatPerson> {
    let Some(room) = room_repo.get_room(room_id).await else {
        return Vec::new();
    };
    let participants = room
        .read()
        .await
        .participants
        .values()
        .map(|connection| connection.participant.clone())
        .collect::<Vec<_>>();
    recipients_in_room(&participants, sender)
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

/// Who receives the live updates of a meeting chat: the signed-in people connected to the room now.
pub(crate) async fn meeting_chat_recipients(
    conn: &mut AsyncPgConnection,
    room_id: &str,
) -> QueryResult<Vec<Uuid>> {
    connected_users(conn, room_id).await
}

fn meeting_chat_allows(access: ConversationAccess, is_connected: bool, has_joined: bool) -> bool {
    match access {
        ConversationAccess::Read => is_connected || has_joined,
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
        MeetingChatPerson, MeetingRoomAdmission, PendingGuestUpdates, admission_without_password,
        authorize_meeting_chat_guest, failed_password_attempts, is_valid_room_id,
        meeting_chat_allows, recipients_in_room,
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
        let pending = PendingGuestUpdates::default();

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
