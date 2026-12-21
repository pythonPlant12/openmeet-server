use std::collections::{HashMap, HashSet};

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use diesel::prelude::*;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use uuid::Uuid;

use super::{
    models::{ChatSegment, NewChatSegment},
    serializers::{CreateSegmentRequest, RenameSegmentRequest, SegmentResponse},
};
use crate::{
    AppState,
    auth::CurrentUser,
    common::{ApiError, ApiResult},
    schema::{chat_segment_conversations, chat_segments},
    social::{
        conversations::services::authorize_listed_conversation, events::services::SocialResource,
    },
};

/// Enough for a row of chips that still scrolls comfortably.
const MAX_SEGMENTS: i64 = 20;
const MAX_TITLE_CHARS: usize = 32;
const MAX_INITIAL_CONVERSATIONS: usize = 100;

// GET /social/segments
pub(super) async fn list_segments(
    State(state): State<AppState>,
    user: CurrentUser,
) -> ApiResult<Json<Vec<SegmentResponse>>> {
    let mut conn = state.pool.get().await?;
    let segments: Vec<ChatSegment> = chat_segments::table
        .filter(chat_segments::user_id.eq(user.id()))
        .order((chat_segments::position, chat_segments::created_at))
        .select(ChatSegment::as_select())
        .load(&mut conn)
        .await?;
    let segment_ids: Vec<Uuid> = segments.iter().map(|segment| segment.id).collect();
    let mut members: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for (segment_id, conversation_id) in chat_segment_conversations::table
        .filter(chat_segment_conversations::segment_id.eq_any(&segment_ids))
        .order(chat_segment_conversations::added_at)
        .select((
            chat_segment_conversations::segment_id,
            chat_segment_conversations::conversation_id,
        ))
        .load::<(Uuid, Uuid)>(&mut conn)
        .await?
    {
        members.entry(segment_id).or_default().push(conversation_id);
    }

    Ok(Json(
        segments
            .into_iter()
            .map(|segment| {
                let conversation_ids = members.remove(&segment.id).unwrap_or_default();
                segment_response(segment, conversation_ids)
            })
            .collect(),
    ))
}

// POST /social/segments
/// Creates a segment at the end of the user's segments, holding the given conversations.
pub(super) async fn create_segment(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(req): Json<CreateSegmentRequest>,
) -> ApiResult<Json<SegmentResponse>> {
    let user_id = user.id();
    let title = validate_title(&req.title)?;
    let mut conversation_ids = req.conversation_ids;
    let mut seen = HashSet::new();
    conversation_ids.retain(|id| seen.insert(*id));
    if conversation_ids.len() > MAX_INITIAL_CONVERSATIONS {
        return Err(ApiError::bad_request("Too many conversations"));
    }
    let mut conn = state.pool.get().await?;
    for &conversation_id in &conversation_ids {
        authorize_listed_conversation(&mut conn, conversation_id, user_id).await?;
    }

    let initial_ids = &conversation_ids;
    let segment = conn
        .transaction(async move |conn| -> ApiResult<ChatSegment> {
            let (count, last_position) = chat_segments::table
                .filter(chat_segments::user_id.eq(user_id))
                .select((
                    diesel::dsl::count_star(),
                    diesel::dsl::max(chat_segments::position),
                ))
                .first::<(i64, Option<i32>)>(conn)
                .await?;
            if count >= MAX_SEGMENTS {
                return Err(ApiError::bad_request(format!(
                    "You can have up to {MAX_SEGMENTS} segments"
                )));
            }
            let segment: ChatSegment = diesel::insert_into(chat_segments::table)
                .values(NewChatSegment {
                    id: Uuid::new_v4(),
                    user_id,
                    title,
                    position: last_position.map_or(0, |position| position + 1),
                })
                .returning(ChatSegment::as_returning())
                .get_result(conn)
                .await
                .map_err(ApiError::when_unique_violation(DUPLICATE_TITLE))?;
            for &conversation_id in initial_ids {
                insert_conversation(conn, segment.id, conversation_id).await?;
            }
            Ok(segment)
        })
        .await?;

    publish(&state, user_id);
    Ok(Json(segment_response(segment, conversation_ids)))
}

// PATCH /social/segments/{id}
pub(super) async fn rename_segment(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(segment_id): Path<Uuid>,
    Json(req): Json<RenameSegmentRequest>,
) -> ApiResult<StatusCode> {
    let title = validate_title(&req.title)?;
    let mut conn = state.pool.get().await?;
    let updated = diesel::update(
        chat_segments::table
            .filter(chat_segments::id.eq(segment_id))
            .filter(chat_segments::user_id.eq(user.id())),
    )
    .set(chat_segments::title.eq(title))
    .execute(&mut conn)
    .await
    .map_err(ApiError::when_unique_violation(DUPLICATE_TITLE))?;
    if updated == 0 {
        return Err(segment_not_found());
    }
    publish(&state, user.id());
    Ok(StatusCode::NO_CONTENT)
}

// DELETE /social/segments/{id}
/// Deletes the segment only; its conversations stay in the chat list.
pub(super) async fn delete_segment(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(segment_id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let mut conn = state.pool.get().await?;
    let deleted = diesel::delete(
        chat_segments::table
            .filter(chat_segments::id.eq(segment_id))
            .filter(chat_segments::user_id.eq(user.id())),
    )
    .execute(&mut conn)
    .await?;
    if deleted == 0 {
        return Err(segment_not_found());
    }
    publish(&state, user.id());
    Ok(StatusCode::NO_CONTENT)
}

// POST /social/segments/{id}/conversations/{conversation_id}
/// Adds the conversation; adding it again changes nothing.
pub(super) async fn add_conversation(
    State(state): State<AppState>,
    user: CurrentUser,
    Path((segment_id, conversation_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<StatusCode> {
    let mut conn = state.pool.get().await?;
    ensure_own_segment(&mut conn, segment_id, user.id()).await?;
    authorize_listed_conversation(&mut conn, conversation_id, user.id()).await?;
    insert_conversation(&mut conn, segment_id, conversation_id).await?;
    publish(&state, user.id());
    Ok(StatusCode::NO_CONTENT)
}

// DELETE /social/segments/{id}/conversations/{conversation_id}
pub(super) async fn remove_conversation(
    State(state): State<AppState>,
    user: CurrentUser,
    Path((segment_id, conversation_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<StatusCode> {
    let mut conn = state.pool.get().await?;
    ensure_own_segment(&mut conn, segment_id, user.id()).await?;
    diesel::delete(
        chat_segment_conversations::table
            .filter(chat_segment_conversations::segment_id.eq(segment_id))
            .filter(chat_segment_conversations::conversation_id.eq(conversation_id)),
    )
    .execute(&mut conn)
    .await?;
    publish(&state, user.id());
    Ok(StatusCode::NO_CONTENT)
}

const DUPLICATE_TITLE: &str = "You already have a segment with this name";

fn segment_not_found() -> ApiError {
    ApiError::not_found("Segment not found")
}

/// Trims the title and checks its length in characters, the same rule as the column's check.
fn validate_title(title: &str) -> ApiResult<String> {
    let title = title.trim();
    if title.is_empty() {
        return Err(ApiError::bad_request("Segment name is required"));
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err(ApiError::bad_request(format!(
            "Segment name must be at most {MAX_TITLE_CHARS} characters"
        )));
    }
    Ok(title.to_string())
}

/// Another user's segment is reported as missing, so its ID reveals nothing.
async fn ensure_own_segment(
    conn: &mut AsyncPgConnection,
    segment_id: Uuid,
    user_id: Uuid,
) -> ApiResult<()> {
    chat_segments::table
        .filter(chat_segments::id.eq(segment_id))
        .filter(chat_segments::user_id.eq(user_id))
        .select(chat_segments::id)
        .first::<Uuid>(conn)
        .await
        .map_err(ApiError::when_not_found("Segment not found"))?;
    Ok(())
}

async fn insert_conversation(
    conn: &mut AsyncPgConnection,
    segment_id: Uuid,
    conversation_id: Uuid,
) -> QueryResult<()> {
    diesel::insert_into(chat_segment_conversations::table)
        .values((
            chat_segment_conversations::segment_id.eq(segment_id),
            chat_segment_conversations::conversation_id.eq(conversation_id),
        ))
        .on_conflict_do_nothing()
        .execute(conn)
        .await?;
    Ok(())
}

/// Segments are private, so only the owner's other devices refresh.
fn publish(state: &AppState, user_id: Uuid) {
    state
        .social_events
        .publish([user_id], SocialResource::Segments);
}

fn segment_response(segment: ChatSegment, conversation_ids: Vec<Uuid>) -> SegmentResponse {
    SegmentResponse {
        id: segment.id,
        title: segment.title,
        conversation_ids,
    }
}

#[cfg(test)]
mod tests {
    use super::validate_title;

    #[test]
    fn trims_titles_and_counts_characters() {
        assert_eq!(validate_title("  Work  ").unwrap(), "Work");
        assert!(validate_title("   ").is_err());
        assert!(validate_title(&"é".repeat(32)).is_ok());
        assert!(validate_title(&"é".repeat(33)).is_err());
    }
}
