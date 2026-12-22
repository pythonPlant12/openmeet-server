//! Meeting chat message recipients. A meeting chat has no members, so each of its messages keeps who it went
//! to: everyone else in the room when it was sent, a guest by their in-room identity. Its message status
//! counts only those recipients, so people who join later never change it.

use std::{collections::HashMap, sync::Arc};

use diesel::{
    QueryResult, QueryableByName, sql_query,
    sql_types::{Array, BigInt, Uuid as SqlUuid},
};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::models::ConversationMessage;
use crate::{
    auth::ChatActor,
    rooms::meetings::services::{MeetingChatPerson, meeting_message_recipients},
    sfu::repository::RoomRepository,
    social::conversations::services::{MessageReceipts, ParticipantProgress, message_receipts},
};

/// Stores who the new meeting chat message went to: everyone else in the room now. The caller inserts the
/// message in the same transaction.
pub(super) async fn record_meeting_message_recipients(
    conn: &mut AsyncPgConnection,
    room_repo: &Arc<dyn RoomRepository>,
    room_id: &str,
    message_sequence: i64,
    sender: &ChatActor,
) -> QueryResult<()> {
    let sender = match sender {
        ChatActor::User(user) => MeetingChatPerson::User(user.id()),
        ChatActor::Guest(guest) => MeetingChatPerson::Guest(guest.guest_id()),
    };
    let mut users = Vec::new();
    let mut guests = Vec::new();
    for recipient in meeting_message_recipients(room_repo, room_id, sender).await {
        match recipient {
            MeetingChatPerson::User(user_id) => users.push(user_id),
            MeetingChatPerson::Guest(guest_id) => guests.push(guest_id),
        }
    }
    if users.is_empty() && guests.is_empty() {
        return Ok(());
    }
    // Joining `users` skips an account deleted while its connection was still in the room.
    sql_query(
        "INSERT INTO meeting_message_recipients (message_sequence, user_id, guest_id)
         SELECT $1, users.id, NULL FROM users WHERE users.id = ANY($2)
         UNION ALL
         SELECT $1, NULL, guest_id FROM UNNEST($3) AS guest_id
         ON CONFLICT DO NOTHING",
    )
    .bind::<BigInt, _>(message_sequence)
    .bind::<Array<SqlUuid>, _>(users)
    .bind::<Array<SqlUuid>, _>(guests)
    .execute(conn)
    .await?;
    Ok(())
}

/// The receipts of the reader's own messages among the meeting chat messages shown, each from the delivery
/// and read progress of its own recipients: signed-in users' read states and guests' progress. A meeting chat
/// has no members, so the conversation's receipts never cover them.
pub(super) async fn own_meeting_message_receipts(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    reader: &ChatActor,
    shown: impl Iterator<Item = &ConversationMessage>,
) -> QueryResult<HashMap<i64, MessageReceipts>> {
    let sequences = shown
        .filter(|message| match reader {
            ChatActor::User(user) => message.sender_id == Some(user.id()),
            ChatActor::Guest(guest) => message.sender_guest_id == Some(guest.guest_id()),
        })
        .map(|message| message.sequence)
        .collect::<Vec<_>>();
    if sequences.is_empty() {
        return Ok(HashMap::new());
    }
    let recipients: Vec<RecipientProgress> = sql_query(
        "SELECT recipients.message_sequence,
                COALESCE(user_reads.last_delivered_sequence, guest_reads.last_delivered_sequence, 0)
                    AS delivered,
                COALESCE(user_reads.last_read_sequence, guest_reads.last_read_sequence, 0) AS read
         FROM meeting_message_recipients AS recipients
         LEFT JOIN conversation_read_states AS user_reads
           ON user_reads.conversation_id = $1 AND user_reads.user_id = recipients.user_id
         LEFT JOIN conversation_guest_read_states AS guest_reads
           ON guest_reads.conversation_id = $1 AND guest_reads.guest_id = recipients.guest_id
         WHERE recipients.message_sequence = ANY($2)",
    )
    .bind::<SqlUuid, _>(conversation_id)
    .bind::<Array<BigInt>, _>(&sequences)
    .load(conn)
    .await?;
    Ok(meeting_message_receipts(&sequences, &recipients))
}

/// How far one recipient of one meeting chat message has got in the meeting chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, QueryableByName)]
pub(super) struct RecipientProgress {
    #[diesel(sql_type = BigInt)]
    pub(super) message_sequence: i64,
    #[diesel(sql_type = BigInt)]
    pub(super) delivered: i64,
    #[diesel(sql_type = BigInt)]
    pub(super) read: i64,
}

/// The receipts of each of the messages from the progress of its own recipients only. A message is
/// delivered or read once all of its recipients have received or read it; one that went to nobody never is.
pub(super) fn meeting_message_receipts(
    sequences: &[i64],
    recipients: &[RecipientProgress],
) -> HashMap<i64, MessageReceipts> {
    let mut progress_by_message: HashMap<i64, Vec<ParticipantProgress>> = sequences
        .iter()
        .map(|&sequence| (sequence, Vec::new()))
        .collect();
    for recipient in recipients {
        if let Some(progress) = progress_by_message.get_mut(&recipient.message_sequence) {
            progress.push(ParticipantProgress {
                delivered: recipient.delivered,
                read: recipient.read,
            });
        }
    }
    progress_by_message
        .into_iter()
        .map(|(sequence, progress)| (sequence, message_receipts(&progress)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{RecipientProgress, meeting_message_receipts};
    use crate::social::conversations::services::MessageReceipts;

    fn recipient(message_sequence: i64, delivered: i64, read: i64) -> RecipientProgress {
        RecipientProgress {
            message_sequence,
            delivered,
            read,
        }
    }

    fn receipts(delivered: i64, read: i64) -> MessageReceipts {
        MessageReceipts {
            delivered_through_sequence: delivered,
            read_through_sequence: read,
        }
    }

    #[test]
    fn a_meeting_chat_message_counts_only_the_people_it_went_to() {
        // Message 10 went to two people; message 11 only to the first, because the second joined later.
        let progress = [
            recipient(10, 12, 9),
            recipient(10, 10, 10),
            recipient(11, 12, 11),
        ];

        let by_message = meeting_message_receipts(&[10, 11], &progress);

        // Both received message 10, but one of them has not read it.
        assert_eq!(by_message[&10], receipts(10, 9));
        // The later joiner's progress does not hold message 11 back.
        assert_eq!(by_message[&11], receipts(12, 11));
    }

    #[test]
    fn a_meeting_chat_message_is_read_only_when_every_recipient_read_it() {
        let progress = [
            recipient(20, 25, 25),
            recipient(20, 25, 25),
            recipient(20, 21, 19),
        ];

        assert_eq!(
            meeting_message_receipts(&[20], &progress)[&20],
            receipts(21, 19)
        );
    }

    #[test]
    fn a_meeting_chat_message_sent_to_nobody_is_never_delivered() {
        let by_message = meeting_message_receipts(&[30], &[recipient(31, 40, 40)]);

        assert_eq!(by_message[&30], receipts(0, 0));
    }
}
