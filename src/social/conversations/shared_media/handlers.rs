use std::collections::HashMap;

use axum::{
    Json,
    extract::{Path, Query, State},
};
use chrono::{DateTime, Utc};
use diesel::{
    dsl::{count_star, sql},
    prelude::*,
    sql_types::Bool,
};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::serializers::{
    SharedMediaCounts, SharedMediaItem, SharedMediaKind, SharedMediaPage, SharedMediaQuery,
};
use crate::{
    AppState,
    auth::CurrentUser,
    common::{ApiError, ApiResult},
    schema::{conversation_message_attachments as attachments, conversation_messages as messages},
    social::{
        conversations::services::{authorize_conversation_read, conversation_live_room},
        messages::{
            models::ConversationMessageAttachment,
            services::{
                MessageAttachmentResponse, VoiceMessageDetails, attachment_url, sender_key,
            },
        },
    },
};

const DEFAULT_PAGE_SIZE: i64 = 30;
const MAX_PAGE_SIZE: i64 = 60;

// The rules are constant SQL with no user input. Every attachment falls in exactly one tab.
const IS_GIF: &str = "conversation_message_attachments.file_name LIKE 'giphy-%'";
const IS_VOICE: &str = "(conversation_message_attachments.file_name LIKE 'voice-message-%' \
    AND conversation_message_attachments.content_type LIKE 'audio/%')";
const IS_VISUAL: &str = "(conversation_message_attachments.content_type LIKE 'image/%' \
    OR conversation_message_attachments.content_type LIKE 'video/%')";
// Matches what the chat shows as a link: http(s), www., and bare openmeets.eu links.
const HAS_LINK: &str = "(conversation_messages.content ILIKE '%http://%' \
    OR conversation_messages.content ILIKE '%https://%' \
    OR conversation_messages.content ILIKE '%www.%' \
    OR conversation_messages.content ILIKE '%openmeets.eu/%')";

/// Which attachments belong to a tab; links come from message text instead.
fn attachment_condition(kind: SharedMediaKind) -> Option<String> {
    match kind {
        SharedMediaKind::Gifs => Some(IS_GIF.to_string()),
        SharedMediaKind::Voice => Some(IS_VOICE.to_string()),
        SharedMediaKind::Media => Some(format!("({IS_VISUAL} AND NOT {IS_GIF})")),
        SharedMediaKind::Files => Some(format!("NOT ({IS_VISUAL} OR {IS_GIF} OR {IS_VOICE})")),
        SharedMediaKind::Links => None,
    }
}

fn validate_page(query: &SharedMediaQuery) -> ApiResult<i64> {
    if query.before.is_some_and(|sequence| sequence <= 0) {
        return Err(ApiError::bad_request(
            "before must be a positive server sequence",
        ));
    }
    let limit = query.limit.unwrap_or(DEFAULT_PAGE_SIZE);
    if !(1..=MAX_PAGE_SIZE).contains(&limit) {
        return Err(ApiError::bad_request(format!(
            "limit must be between 1 and {MAX_PAGE_SIZE}"
        )));
    }
    Ok(limit)
}

// GET /social/conversations/{id}/shared
pub(super) async fn list_shared_media(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(conversation_id): Path<Uuid>,
    Query(query): Query<SharedMediaQuery>,
) -> ApiResult<Json<SharedMediaPage>> {
    let limit = validate_page(&query)?;
    let mut conn = state.pool.get().await?;
    let live = conversation_live_room(&mut conn, &state.room_repo, conversation_id).await?;
    authorize_conversation_read(&mut conn, &live, conversation_id, user.id()).await?;

    let before = query.before.unwrap_or(i64::MAX);
    let page = match attachment_condition(query.kind) {
        Some(condition) => {
            attachment_page(&mut conn, conversation_id, &condition, before, limit).await?
        }
        None => link_page(&mut conn, conversation_id, before, limit).await?,
    };
    Ok(Json(page))
}

/// Pages by message, so a message with several photos is never split across pages.
async fn attachment_page(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    condition: &str,
    before: i64,
    limit: i64,
) -> ApiResult<SharedMediaPage> {
    let mut sequences: Vec<i64> = attachments::table
        .inner_join(messages::table)
        .filter(messages::conversation_id.eq(conversation_id))
        .filter(messages::sequence.lt(before))
        .filter(sql::<Bool>(condition))
        .select(messages::sequence)
        .distinct()
        .order(messages::sequence.desc())
        .limit(limit + 1)
        .load(conn)
        .await?;
    let next_before = page_cursor(&mut sequences, limit);
    if sequences.is_empty() {
        return Ok(SharedMediaPage {
            items: Vec::new(),
            next_before,
        });
    }

    let rows: Vec<(
        ConversationMessageAttachment,
        (Option<Uuid>, Option<Uuid>, String, DateTime<Utc>),
    )> = attachments::table
        .inner_join(messages::table)
        .filter(messages::conversation_id.eq(conversation_id))
        .filter(attachments::message_sequence.eq_any(&sequences))
        .filter(sql::<Bool>(condition))
        .order((
            messages::sequence.desc(),
            attachments::created_at.asc(),
            attachments::id.asc(),
        ))
        .select((
            ConversationMessageAttachment::as_select(),
            (
                messages::sender_id,
                messages::sender_guest_id,
                messages::sender_name,
                messages::created_at,
            ),
        ))
        .load(conn)
        .await?;
    let items = rows
        .into_iter()
        .map(
            |(attachment, (sender_id, sender_guest_id, sender_name, created_at))| SharedMediaItem {
                sequence: attachment.message_sequence,
                sender_id: sender_key(sender_id, sender_guest_id),
                sender_is_guest: sender_id.is_none(),
                sender_name,
                created_at,
                attachment: Some(MessageAttachmentResponse {
                    id: attachment.id,
                    url: attachment_url(conversation_id, attachment.id),
                    file_name: attachment.file_name,
                    content_type: attachment.content_type,
                    byte_size: attachment.byte_size,
                    voice: VoiceMessageDetails::from_columns(
                        attachment.voice_duration_ms,
                        attachment.voice_waveform,
                    ),
                }),
                content: None,
                formatted: None,
            },
        )
        .collect();
    Ok(SharedMediaPage { items, next_before })
}

async fn link_page(
    conn: &mut AsyncPgConnection,
    conversation_id: Uuid,
    before: i64,
    limit: i64,
) -> ApiResult<SharedMediaPage> {
    let mut rows: Vec<(
        i64,
        Option<Uuid>,
        Option<Uuid>,
        String,
        DateTime<Utc>,
        String,
        bool,
    )> = messages::table
        .filter(messages::conversation_id.eq(conversation_id))
        .filter(messages::sequence.lt(before))
        .filter(sql::<Bool>(HAS_LINK))
        .order(messages::sequence.desc())
        .limit(limit + 1)
        .select((
            messages::sequence,
            messages::sender_id,
            messages::sender_guest_id,
            messages::sender_name,
            messages::created_at,
            messages::content,
            messages::formatted,
        ))
        .load(conn)
        .await?;
    let next_before = if rows.len() as i64 > limit {
        rows.truncate(limit as usize);
        rows.last().map(|row| row.0)
    } else {
        None
    };
    let items = rows
        .into_iter()
        .map(
            |(
                sequence,
                sender_id,
                sender_guest_id,
                sender_name,
                created_at,
                content,
                formatted,
            )| {
                SharedMediaItem {
                    sequence,
                    sender_id: sender_key(sender_id, sender_guest_id),
                    sender_is_guest: sender_id.is_none(),
                    sender_name,
                    created_at,
                    attachment: None,
                    content: Some(content),
                    formatted: Some(formatted),
                }
            },
        )
        .collect();
    Ok(SharedMediaPage { items, next_before })
}

/// Drops the extra row fetched to detect another page and returns the cursor for it.
fn page_cursor(sequences: &mut Vec<i64>, limit: i64) -> Option<i64> {
    if sequences.len() as i64 > limit {
        sequences.truncate(limit as usize);
        sequences.last().copied()
    } else {
        None
    }
}

// GET /social/conversations/{id}/shared/counts
pub(super) async fn shared_media_counts(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(conversation_id): Path<Uuid>,
) -> ApiResult<Json<SharedMediaCounts>> {
    let mut conn = state.pool.get().await?;
    let live = conversation_live_room(&mut conn, &state.room_repo, conversation_id).await?;
    authorize_conversation_read(&mut conn, &live, conversation_id, user.id()).await?;

    let mut counts = HashMap::new();
    for kind in [
        SharedMediaKind::Media,
        SharedMediaKind::Files,
        SharedMediaKind::Voice,
        SharedMediaKind::Gifs,
    ] {
        let count: i64 = attachments::table
            .inner_join(messages::table)
            .filter(messages::conversation_id.eq(conversation_id))
            .filter(sql::<Bool>(
                &attachment_condition(kind).expect("attachment kind"),
            ))
            .select(count_star())
            .first(&mut conn)
            .await?;
        counts.insert(kind_key(kind), count);
    }
    let links: i64 = messages::table
        .filter(messages::conversation_id.eq(conversation_id))
        .filter(sql::<Bool>(HAS_LINK))
        .select(count_star())
        .first(&mut conn)
        .await?;

    Ok(Json(SharedMediaCounts {
        media: counts["media"],
        files: counts["files"],
        voice: counts["voice"],
        gifs: counts["gifs"],
        links,
    }))
}

fn kind_key(kind: SharedMediaKind) -> &'static str {
    match kind {
        SharedMediaKind::Media => "media",
        SharedMediaKind::Files => "files",
        SharedMediaKind::Voice => "voice",
        SharedMediaKind::Links => "links",
        SharedMediaKind::Gifs => "gifs",
    }
}

#[cfg(test)]
mod tests {
    use super::{SharedMediaKind, SharedMediaQuery, page_cursor, validate_page};

    #[test]
    fn validates_shared_media_pages() {
        let query = |before, limit| SharedMediaQuery {
            kind: SharedMediaKind::Media,
            before,
            limit,
        };
        assert_eq!(validate_page(&query(None, None)).unwrap(), 30);
        assert_eq!(validate_page(&query(Some(9), Some(60))).unwrap(), 60);
        assert!(validate_page(&query(Some(0), None)).is_err());
        assert!(validate_page(&query(None, Some(0))).is_err());
        assert!(validate_page(&query(None, Some(61))).is_err());
    }

    #[test]
    fn keeps_a_cursor_only_when_more_items_exist() {
        let mut full = vec![9, 7, 4];
        assert_eq!(page_cursor(&mut full, 2), Some(7));
        assert_eq!(full, vec![9, 7]);
        let mut last = vec![9, 7];
        assert_eq!(page_cursor(&mut last, 2), None);
    }
}
