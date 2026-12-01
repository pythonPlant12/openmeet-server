use axum::{
    Json,
    extract::{Path, Query},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

use super::{
    giphy::{self, GiphyConfig, ImageSize},
    serializers::{Gif, ImageQuery, SearchQuery},
};
use crate::{
    auth::CurrentUser,
    common::{ApiError, ApiResult},
};

const MAX_QUERY_CHARACTERS: usize = 100;
const MAX_RESULTS: u8 = 24;

// GET /social/gifs
pub(super) async fn search_gifs(
    _user: CurrentUser,
    Query(query): Query<SearchQuery>,
) -> ApiResult<Json<Vec<Gif>>> {
    let config = configured()?;
    let search: String = query.q.trim().chars().take(MAX_QUERY_CHARACTERS).collect();
    if search.is_empty() {
        return Ok(Json(Vec::new()));
    }
    let limit = query.limit.unwrap_or(MAX_RESULTS).clamp(1, MAX_RESULTS);

    Ok(Json(giphy::search(&config, &search, limit).await?))
}

// GET /social/gifs/{id}/image
pub(super) async fn get_gif_image(
    _user: CurrentUser,
    Path(id): Path<String>,
    Query(query): Query<ImageQuery>,
) -> ApiResult<Response> {
    let config = configured()?;
    if !giphy::is_gif_id(&id) {
        return Err(ApiError::bad_request("Unsupported GIF"));
    }
    let size = if query.size.as_deref() == Some("preview") {
        ImageSize::Preview
    } else {
        ImageSize::Full
    };
    let bytes = giphy::fetch_image(&config, &id, size).await?;

    Ok((
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("image/webp")),
            // Giphy media never changes for an ID.
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=86400, immutable"),
            ),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        ],
        bytes,
    )
        .into_response())
}

/// Fails closed: without both URLs and the key, nothing is contacted.
fn configured() -> ApiResult<GiphyConfig> {
    GiphyConfig::from_env().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "GIF search is not configured",
        )
    })
}
