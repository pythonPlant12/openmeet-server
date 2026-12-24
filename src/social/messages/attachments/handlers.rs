use axum::{
    Json,
    body::Body,
    extract::{Multipart, Path, State, multipart::Field},
    http::{StatusCode, header},
    response::Response,
};
use diesel::prelude::*;
use diesel_async::{AsyncConnection, RunQueryDsl};
use uuid::Uuid;

use super::super::{
    models::{
        ConversationMessage, ConversationMessageAttachment, NewConversationMessageAttachment,
    },
    services::{
        ConversationMessageResponse, MessageAlertKind, MessageAttachmentResponse, MessageText,
        Recipients, VoiceMessageDetails, alert_message, attachment_url, authorize_sender,
        conversation_participants, ensure_message_in_conversation, insert_message,
        message_response, publish_conversation_change, reply_preview,
    },
};
use crate::{
    AppState,
    auth::ChatActor,
    common::{ApiError, ApiResult},
    schema::{conversation_message_attachments, conversation_messages},
    social::conversations::services::{
        ConversationAccess, authorize_chat_actor, bump_for_new_message, conversation_live_room,
    },
    storage::ObjectStorage,
};

const MAX_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;
const INVALID_UPLOAD: &str = "Invalid message attachment upload";
const STORAGE_UNAVAILABLE: &str = "Attachment storage is unavailable";
const MAX_ATTACHMENT_TOTAL_BYTES: usize = 25 * 1024 * 1024;
const MAX_ATTACHMENTS_PER_MESSAGE: usize = 10;
const MAX_FILE_NAME_BYTES: usize = 255;
const MAX_CONTENT_TYPE_BYTES: usize = 255;
const MAX_REPLY_TO_SEQUENCE_BYTES: usize = 64;
const MAX_FORMATTED_BYTES: usize = 8;
const MAX_MESSAGE_CONTENT_BYTES: usize = 8_000;
const MAX_VOICE_DETAILS_BYTES: usize = 1024;
const MAX_VOICE_WAVEFORM_BARS: usize = 64;
const MAX_VOICE_DURATION_MS: i32 = 60 * 60 * 1000;
pub(super) const MAX_ATTACHMENT_REQUEST_BYTES: usize = MAX_ATTACHMENT_TOTAL_BYTES + 1024 * 1024;

struct PendingAttachment {
    id: Uuid,
    storage_key: String,
    file_name: String,
    content_type: String,
    bytes: Vec<u8>,
    voice: Option<VoiceMessageDetails>,
}

#[derive(Clone)]
struct UploadedAttachment {
    id: Uuid,
    storage_key: String,
    file_name: String,
    content_type: String,
    byte_size: i64,
    voice: Option<VoiceMessageDetails>,
}

// POST /social/conversations/{id}/messages/attachments
/// Sends a message with files, as multipart: optional `content`, `formatted`, and
/// `replyToSequence`, and up to 10 `file`
/// fields, each audio file optionally followed by its `voice` details. A guest may send one only in the
/// meeting chat of the room they are in.
pub(super) async fn create_message_with_attachments(
    State(state): State<AppState>,
    actor: ChatActor,
    Path(conversation_id): Path<Uuid>,
    multipart: Multipart,
) -> ApiResult<(StatusCode, Json<ConversationMessageResponse>)> {
    // Check membership before accepting or writing attachment data.
    {
        let mut conn = state.pool.get().await?;
        authorize_sender(&state, &mut conn, &actor).await?;
        let live = conversation_live_room(&mut conn, &state.room_repo, conversation_id).await?;
        authorize_chat_actor(
            &mut conn,
            &live,
            conversation_id,
            &actor,
            ConversationAccess::Write,
        )
        .await?;
    }
    let (text, reply_to_sequence, pending_attachments) =
        parse_attachment_message(multipart, conversation_id).await?;
    if let ChatActor::Guest(guest) = &actor {
        let bytes = pending_attachments
            .iter()
            .map(|attachment| attachment.bytes.len() as u64)
            .sum();
        if !state.guest_passes.allow_upload(guest, bytes) {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many uploads. Try again later.",
            ));
        }
    }

    let storage = state.object_storage.clone();
    let uploaded_attachments = upload_attachments(storage.as_ref(), pending_attachments).await?;
    let uploaded_keys = uploaded_attachments
        .iter()
        .map(|attachment| attachment.storage_key.clone())
        .collect::<Vec<_>>();
    let attachment_responses = uploaded_attachments
        .iter()
        .map(|attachment| attachment_response(conversation_id, attachment))
        .collect::<Vec<_>>();
    let mut conn = match state.pool.get().await {
        Ok(conn) => conn,
        Err(error) => {
            delete_uploaded_attachments(storage.as_ref(), &uploaded_keys).await;
            return Err(error.into());
        }
    };
    // Who is in the room now, after the upload: the transaction re-checks access against it.
    let live = match conversation_live_room(&mut conn, &state.room_repo, conversation_id).await {
        Ok(live) => live,
        Err(error) => {
            delete_uploaded_attachments(storage.as_ref(), &uploaded_keys).await;
            return Err(error.into());
        }
    };

    let attachments = &uploaded_attachments;
    let sender = &actor;
    let app = &state;
    let live = &live;
    let result: ApiResult<(ConversationMessage, String, Recipients)> = conn
        .transaction(async move |conn| {
            // Membership and reply target can change while multipart data is being received, and a guest
            // may have left the room.
            authorize_chat_actor(
                conn,
                live,
                conversation_id,
                sender,
                ConversationAccess::Write,
            )
            .await?;
            sender.ensure_still_connected(app, live)?;
            if let Some(sequence) = reply_to_sequence {
                ensure_message_in_conversation(conn, conversation_id, sequence).await?;
            }
            let recipients = conversation_participants(conn, live, conversation_id).await?;
            let (message, sender_nickname) = insert_message(
                conn,
                live,
                conversation_id,
                sender,
                &recipients,
                text,
                reply_to_sequence,
            )
            .await?;
            if !attachments.is_empty() {
                let rows = attachments
                    .iter()
                    .map(|attachment| NewConversationMessageAttachment {
                        id: attachment.id,
                        message_sequence: message.sequence,
                        storage_key: attachment.storage_key.clone(),
                        file_name: attachment.file_name.clone(),
                        content_type: attachment.content_type.clone(),
                        byte_size: attachment.byte_size,
                        voice_duration_ms: attachment.voice.as_ref().map(|voice| voice.duration_ms),
                        voice_waveform: attachment
                            .voice
                            .as_ref()
                            .map(|voice| voice.waveform.clone()),
                    })
                    .collect::<Vec<_>>();
                diesel::insert_into(conversation_message_attachments::table)
                    .values(&rows)
                    .execute(conn)
                    .await?;
            }
            bump_for_new_message(conn, conversation_id, sender.user_id()).await?;

            Ok((message, sender_nickname, recipients))
        })
        .await;
    let (message, sender_nickname, recipients) = match result {
        Ok(result) => result,
        Err(error) => {
            delete_uploaded_attachments(storage.as_ref(), &uploaded_keys).await;
            return Err(error);
        }
    };

    publish_conversation_change(&state, conversation_id, &recipients);
    alert_message(
        &state,
        &mut conn,
        &message,
        &recipients.users,
        MessageAlertKind::New {
            has_attachments: !attachment_responses.is_empty(),
        },
    )
    .await;
    let reply_to = reply_preview(&mut conn, &message).await?;
    Ok((
        StatusCode::CREATED,
        Json(message_response(
            message,
            sender_nickname,
            reply_to,
            Vec::new(),
            attachment_responses,
        )),
    ))
}

// GET /social/conversations/{id}/attachments/{attachment_id}
/// A guest may download only the attachments of the meeting chat of the room they are in.
pub(super) async fn get_message_attachment(
    State(state): State<AppState>,
    actor: ChatActor,
    Path((conversation_id, attachment_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Response> {
    let mut conn = state.pool.get().await?;
    let live = conversation_live_room(&mut conn, &state.room_repo, conversation_id).await?;
    authorize_chat_actor(
        &mut conn,
        &live,
        conversation_id,
        &actor,
        ConversationAccess::Read,
    )
    .await?;

    let attachment = conversation_message_attachments::table
        .inner_join(conversation_messages::table.on(
            conversation_messages::sequence.eq(conversation_message_attachments::message_sequence),
        ))
        .filter(conversation_message_attachments::id.eq(attachment_id))
        .filter(conversation_messages::conversation_id.eq(conversation_id))
        .select(ConversationMessageAttachment::as_select())
        .first(&mut conn)
        .await
        .map_err(ApiError::when_not_found("Attachment not found"))?;
    drop(conn);
    let object = state
        .object_storage
        .download(&attachment.storage_key)
        .await
        .map_err(ApiError::storage_unavailable(STORAGE_UNAVAILABLE))?;
    let content_type = attachment.content_type;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type.clone())
        .header(
            header::CONTENT_DISPOSITION,
            content_disposition(&attachment.file_name, &content_type),
        )
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CACHE_CONTROL, "private, no-store")
        .body(Body::from(object.bytes))
        .map_err(ApiError::internal)
}

fn attachment_response(
    conversation_id: Uuid,
    attachment: &UploadedAttachment,
) -> MessageAttachmentResponse {
    MessageAttachmentResponse {
        id: attachment.id,
        file_name: attachment.file_name.clone(),
        content_type: attachment.content_type.clone(),
        byte_size: attachment.byte_size,
        url: attachment_url(conversation_id, attachment.id),
        voice: attachment.voice.clone(),
    }
}

async fn parse_attachment_message(
    mut multipart: Multipart,
    conversation_id: Uuid,
) -> ApiResult<(MessageText, Option<i64>, Vec<PendingAttachment>)> {
    let mut content = None;
    let mut formatted = false;
    let mut reply_to_sequence = None;
    let mut attachments = Vec::new();
    let mut attachment_bytes = 0;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(ApiError::invalid_upload(INVALID_UPLOAD))?
    {
        let name = field
            .name()
            .map(str::to_owned)
            .ok_or_else(|| ApiError::bad_request("Multipart field name is required"))?;
        match name.as_str() {
            "content" => {
                if content.is_some() {
                    return Err(ApiError::bad_request("content may only be provided once"));
                }
                let bytes = read_multipart_field(field, MAX_MESSAGE_CONTENT_BYTES).await?;
                content = Some(
                    String::from_utf8(bytes)
                        .map_err(|_| ApiError::bad_request("content must be valid UTF-8"))?,
                );
            }
            "formatted" => {
                let bytes = read_multipart_field(field, MAX_FORMATTED_BYTES).await?;
                formatted = match bytes.as_slice() {
                    b"true" => true,
                    b"false" => false,
                    _ => return Err(ApiError::bad_request("formatted must be true or false")),
                };
            }
            "replyToSequence" => {
                if reply_to_sequence.is_some() {
                    return Err(ApiError::bad_request(
                        "replyToSequence may only be provided once",
                    ));
                }
                let bytes = read_multipart_field(field, MAX_REPLY_TO_SEQUENCE_BYTES).await?;
                let value = String::from_utf8(bytes)
                    .map_err(|_| ApiError::bad_request("replyToSequence must be an integer"))?;
                reply_to_sequence = Some(parse_reply_to_sequence(&value)?);
            }
            "file" => {
                if attachments.len() == MAX_ATTACHMENTS_PER_MESSAGE {
                    return Err(ApiError::bad_request(
                        "A message may contain at most 10 attachments",
                    ));
                }
                let file_name = field.file_name().map(str::to_owned);
                let content_type = field.content_type().map(ToString::to_string);
                let bytes = read_multipart_field(field, MAX_ATTACHMENT_BYTES).await?;
                attachment_bytes += bytes.len();
                if attachment_bytes > MAX_ATTACHMENT_TOTAL_BYTES {
                    return Err(ApiError::new(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        format!(
                            "Message attachments must not exceed {MAX_ATTACHMENT_TOTAL_BYTES} bytes"
                        ),
                    ));
                }
                let (file_name, content_type) = validate_attachment_metadata(
                    file_name.as_deref(),
                    content_type.as_deref(),
                    bytes.len(),
                )?;
                let id = Uuid::new_v4();
                attachments.push(PendingAttachment {
                    id,
                    storage_key: format!("message-attachments/{conversation_id}/{id}"),
                    file_name,
                    content_type,
                    bytes,
                    voice: None,
                });
            }
            // Describes the audio `file` sent just before it.
            "voice" => {
                let bytes = read_multipart_field(field, MAX_VOICE_DETAILS_BYTES).await?;
                let attachment = attachments.last_mut().ok_or_else(|| {
                    ApiError::bad_request("voice must follow the file it describes")
                })?;
                if attachment.voice.is_some() {
                    return Err(ApiError::bad_request(
                        "voice may only be provided once per file",
                    ));
                }
                attachment.voice = Some(parse_voice_details(&bytes, &attachment.content_type)?);
            }
            _ => {
                return Err(ApiError::bad_request("Unexpected multipart field"));
            }
        }
    }

    let content = validate_attachment_content(content.as_deref().unwrap_or_default())?;
    if content.is_empty() && attachments.is_empty() {
        return Err(ApiError::bad_request(
            "Message must contain content or an attachment",
        ));
    }
    Ok((
        MessageText { content, formatted },
        reply_to_sequence,
        attachments,
    ))
}

fn parse_voice_details(bytes: &[u8], content_type: &str) -> ApiResult<VoiceMessageDetails> {
    if !content_type.starts_with("audio/") {
        return Err(ApiError::bad_request(
            "voice details are only accepted for audio files",
        ));
    }
    let details: VoiceMessageDetails = serde_json::from_slice(bytes)
        .map_err(|_| ApiError::bad_request("voice must be JSON with durationMs and waveform"))?;
    if !(1..=MAX_VOICE_DURATION_MS).contains(&details.duration_ms) {
        return Err(ApiError::bad_request("voice durationMs is out of range"));
    }
    if details.waveform.is_empty() || details.waveform.len() > MAX_VOICE_WAVEFORM_BARS {
        return Err(ApiError::bad_request(
            "voice waveform must have between 1 and 64 bars",
        ));
    }
    Ok(details)
}

async fn read_multipart_field(mut field: Field<'_>, max_bytes: usize) -> ApiResult<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = field
        .chunk()
        .await
        .map_err(ApiError::invalid_upload(INVALID_UPLOAD))?
    {
        if chunk.len() > max_bytes.saturating_sub(bytes.len()) {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("Attachment must not exceed {MAX_ATTACHMENT_BYTES} bytes"),
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn upload_attachments(
    storage: &dyn ObjectStorage,
    attachments: Vec<PendingAttachment>,
) -> ApiResult<Vec<UploadedAttachment>> {
    let mut uploaded = Vec::with_capacity(attachments.len());
    let mut uploaded_keys = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        uploaded_keys.push(attachment.storage_key.clone());
        let byte_size = attachment.bytes.len() as i64;
        if let Err(error) = storage
            .upload(
                &attachment.storage_key,
                &attachment.content_type,
                attachment.bytes,
            )
            .await
        {
            delete_uploaded_attachments(storage, &uploaded_keys).await;
            return Err(ApiError::storage_unavailable(STORAGE_UNAVAILABLE)(error));
        }
        uploaded.push(UploadedAttachment {
            id: attachment.id,
            storage_key: attachment.storage_key,
            file_name: attachment.file_name,
            content_type: attachment.content_type,
            byte_size,
            voice: attachment.voice,
        });
    }
    Ok(uploaded)
}

async fn delete_uploaded_attachments(storage: &dyn ObjectStorage, keys: &[String]) {
    for key in keys {
        if let Err(error) = storage.delete(key).await {
            tracing::error!(%error, %key, "Failed to remove message attachment after request failure");
        }
    }
}

fn validate_attachment_content(content: &str) -> ApiResult<String> {
    let content = content.trim();
    if content.chars().count() > 2000 {
        return Err(ApiError::bad_request(
            "Message content must not exceed 2000 characters",
        ));
    }
    Ok(content.to_string())
}

fn parse_reply_to_sequence(value: &str) -> ApiResult<i64> {
    value
        .trim()
        .parse::<i64>()
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| ApiError::bad_request("replyToSequence must be a positive integer"))
}

fn validate_attachment_metadata(
    file_name: Option<&str>,
    content_type: Option<&str>,
    byte_size: usize,
) -> ApiResult<(String, String)> {
    if !(1..=MAX_ATTACHMENT_BYTES).contains(&byte_size) {
        return Err(ApiError::bad_request(format!(
            "Attachment must be between 1 and {MAX_ATTACHMENT_BYTES} bytes"
        )));
    }
    let file_name = file_name.unwrap_or_default().trim();
    if file_name.is_empty()
        || file_name.len() > MAX_FILE_NAME_BYTES
        || file_name.chars().any(char::is_control)
    {
        return Err(ApiError::bad_request("Attachment file name is invalid"));
    }
    let content_type = content_type.unwrap_or("application/octet-stream");
    if content_type.is_empty()
        || content_type.len() > MAX_CONTENT_TYPE_BYTES
        || content_type.chars().any(char::is_control)
    {
        return Err(ApiError::bad_request("Attachment content type is invalid"));
    }
    Ok((file_name.to_string(), content_type.to_ascii_lowercase()))
}

fn content_disposition(file_name: &str, content_type: &str) -> String {
    let disposition = if matches!(
        content_type,
        "image/jpeg" | "image/png" | "image/webp" | "image/gif" | "video/mp4" | "video/webm"
    ) {
        "inline"
    } else {
        "attachment"
    };
    let safe_file_name = file_name
        .chars()
        .filter_map(|character| match character {
            'a'..='z' | 'A'..='Z' | '0'..='9' | ' ' | '.' | '-' | '_' | '(' | ')' => {
                Some(character)
            }
            _ => Some('_'),
        })
        .take(180)
        .collect::<String>();
    let safe_file_name = safe_file_name.trim();
    let safe_file_name = (!safe_file_name.is_empty())
        .then_some(safe_file_name)
        .unwrap_or("attachment");
    format!("{disposition}; filename=\"{safe_file_name}\"")
}

#[cfg(test)]
mod tests {
    use axum::{http::StatusCode, response::IntoResponse};

    use super::{
        content_disposition, parse_reply_to_sequence, parse_voice_details,
        validate_attachment_content, validate_attachment_metadata,
    };

    #[test]
    fn accepts_voice_details_for_audio_files_only() {
        let details = parse_voice_details(
            br#"{"durationMs":3200,"waveform":[0,128,255]}"#,
            "audio/webm",
        )
        .unwrap();
        assert_eq!(details.duration_ms, 3200);
        assert_eq!(details.waveform, vec![0, 128, 255]);

        let rejected = [
            (r#"{"durationMs":3200,"waveform":[1]}"#, "image/png"),
            (r#"{"durationMs":0,"waveform":[1]}"#, "audio/webm"),
            (r#"{"durationMs":3600001,"waveform":[1]}"#, "audio/webm"),
            (r#"{"durationMs":3200,"waveform":[]}"#, "audio/webm"),
            (r#"{"durationMs":3200,"waveform":[256]}"#, "audio/webm"),
            (r#"{"durationMs":3200}"#, "audio/webm"),
            ("not json", "audio/webm"),
        ];
        for (body, content_type) in rejected {
            let error = parse_voice_details(body.as_bytes(), content_type).unwrap_err();
            assert_eq!(
                error.into_response().status(),
                StatusCode::BAD_REQUEST,
                "{body} as {content_type}"
            );
        }
        let too_many_bars = format!(
            r#"{{"durationMs":3200,"waveform":[{}]}}"#,
            vec!["1"; 65].join(",")
        );
        assert!(parse_voice_details(too_many_bars.as_bytes(), "audio/mp4").is_err());
    }

    #[test]
    fn validates_attachment_message_fields() {
        assert_eq!(validate_attachment_content("  hello  ").unwrap(), "hello");
        assert!(validate_attachment_content(&"a".repeat(2001)).is_err());
        assert_eq!(parse_reply_to_sequence(" 42 ").unwrap(), 42);
        assert!(parse_reply_to_sequence("0").is_err());
        assert!(parse_reply_to_sequence("nope").is_err());
        assert_eq!(
            validate_attachment_metadata(Some("report.pdf"), None, 1).unwrap(),
            (
                "report.pdf".to_string(),
                "application/octet-stream".to_string()
            )
        );
        assert!(validate_attachment_metadata(Some("\r\n"), Some("text/plain"), 1).is_err());
        assert!(validate_attachment_metadata(Some("file"), Some("text/plain"), 0).is_err());
    }

    #[test]
    fn uses_safe_attachment_dispositions() {
        assert_eq!(
            content_disposition("photo.png", "image/png"),
            "inline; filename=\"photo.png\""
        );
        assert_eq!(
            content_disposition("evil\"\r\n.txt", "text/html"),
            "attachment; filename=\"evil___.txt\""
        );
    }
}
