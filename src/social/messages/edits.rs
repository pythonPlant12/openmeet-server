//! Edited messages that a reader has not seen yet. Read progress is one sequence per conversation, so a message
//! someone had already read becomes unread again through a row of its own in `message_edit_unreads`.

use std::collections::{HashMap, HashSet};

use diesel::{
    QueryResult, QueryableByName, sql_query,
    sql_types::{Array, BigInt, Uuid as SqlUuid},
};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::models::ConversationMessage;
use crate::social::conversations::services::MessageReceipts;

#[derive(QueryableByName)]
struct Reader {
    #[diesel(sql_type = SqlUuid)]
    user_id: Uuid,
}

#[derive(QueryableByName)]
struct EditedMessage {
    #[diesel(sql_type = BigInt)]
    message_sequence: i64,
}

/// Makes the edited message unread again for everyone among `participants`, and among a meeting chat message's
/// recipients, who had read it. Returns only the readers it became unread for now: someone who has not read an
/// earlier edit yet, or never read the message, is not told again.
pub(super) async fn mark_edit_unread(
    conn: &mut AsyncPgConnection,
    message: &ConversationMessage,
    participants: &[Uuid],
) -> QueryResult<Vec<Uuid>> {
    let readers: Vec<Reader> = sql_query(
        "INSERT INTO message_edit_unreads (message_sequence, user_id)
         SELECT $1, reads.user_id
         FROM conversation_read_states AS reads
         WHERE reads.conversation_id = $2
           AND reads.last_read_sequence >= $1
           AND reads.user_id IS DISTINCT FROM $4
           AND (reads.user_id = ANY($3) OR EXISTS (
                SELECT 1 FROM meeting_message_recipients AS recipients
                WHERE recipients.message_sequence = $1 AND recipients.user_id = reads.user_id))
         ON CONFLICT DO NOTHING
         RETURNING user_id",
    )
    .bind::<BigInt, _>(message.sequence)
    .bind::<SqlUuid, _>(message.conversation_id)
    .bind::<Array<SqlUuid>, _>(participants)
    .bind::<diesel::sql_types::Nullable<SqlUuid>, _>(message.sender_id)
    .load(conn)
    .await?;
    Ok(readers.into_iter().map(|reader| reader.user_id).collect())
}

/// Records that the user saw the edited message. Returns whether it was unread for them.
pub(super) async fn mark_edit_read(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    sequence: i64,
    user_id: Uuid,
) -> QueryResult<bool> {
    let deleted = sql_query(
        "DELETE FROM message_edit_unreads AS unreads
         USING conversation_messages AS messages
         WHERE unreads.message_sequence = $1 AND unreads.user_id = $2
           AND messages.sequence = unreads.message_sequence AND messages.conversation_id = $3",
    )
    .bind::<BigInt, _>(sequence)
    .bind::<SqlUuid, _>(user_id)
    .bind::<SqlUuid, _>(conversation_id)
    .execute(conn)
    .await?;
    Ok(deleted > 0)
}

/// The conversation's edited messages the user has not seen yet, oldest first.
pub(super) async fn unread_edits(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    user_id: Uuid,
) -> QueryResult<Vec<i64>> {
    let edited: Vec<EditedMessage> = sql_query(
        "SELECT unreads.message_sequence
         FROM message_edit_unreads AS unreads
         JOIN conversation_messages AS messages ON messages.sequence = unreads.message_sequence
         WHERE unreads.user_id = $1 AND messages.conversation_id = $2
         ORDER BY unreads.message_sequence",
    )
    .bind::<SqlUuid, _>(user_id)
    .bind::<SqlUuid, _>(conversation_id)
    .load(conn)
    .await?;
    Ok(edited
        .into_iter()
        .map(|edited| edited.message_sequence)
        .collect())
}

/// The receipts of the sender's own messages whose new text someone has not seen: still delivered as far as
/// before, but no longer read. They replace the conversation's receipts for those messages.
pub(super) async fn hold_back_unread_edits(
    conn: &mut AsyncPgConnection,
    own_sequences: &[i64],
    conversation: MessageReceipts,
    receipts: &mut HashMap<i64, MessageReceipts>,
) -> QueryResult<()> {
    if own_sequences.is_empty() {
        return Ok(());
    }
    let unread: Vec<EditedMessage> = sql_query(
        "SELECT DISTINCT message_sequence FROM message_edit_unreads WHERE message_sequence = ANY($1)",
    )
    .bind::<Array<BigInt>, _>(own_sequences)
    .load(conn)
    .await?;
    let unread = unread.into_iter().map(|edited| edited.message_sequence);
    apply_unread_edits(&unread.collect(), conversation, receipts);
    Ok(())
}

fn apply_unread_edits(
    unread: &HashSet<i64>,
    conversation: MessageReceipts,
    receipts: &mut HashMap<i64, MessageReceipts>,
) {
    for &sequence in unread {
        let current = receipts.entry(sequence).or_insert(conversation);
        current.read_through_sequence = current.read_through_sequence.min(sequence - 1);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use super::apply_unread_edits;
    use crate::social::conversations::services::MessageReceipts;

    fn receipts(delivered: i64, read: i64) -> MessageReceipts {
        MessageReceipts {
            delivered_through_sequence: delivered,
            read_through_sequence: read,
        }
    }

    #[test]
    fn an_unread_edit_goes_back_from_read_to_delivered() {
        let mut own = HashMap::new();
        apply_unread_edits(&HashSet::from([5]), receipts(9, 9), &mut own);
        assert_eq!(own, HashMap::from([(5, receipts(9, 4))]));
    }

    #[test]
    fn a_meeting_chat_message_keeps_its_own_recipients_delivery() {
        let mut own = HashMap::from([(5, receipts(7, 7)), (6, receipts(7, 7))]);
        apply_unread_edits(&HashSet::from([5]), receipts(0, 0), &mut own);
        assert_eq!(own[&5], receipts(7, 4));
        assert_eq!(own[&6], receipts(7, 7));
    }
}
