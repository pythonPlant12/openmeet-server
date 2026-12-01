use axum::{
    Json,
    extract::Query,
    http::{HeaderValue, header},
    response::{IntoResponse, Response},
};

use super::{
    fetcher::{fetch_image, parse_public_url, preview_for},
    serializers::{LinkPreview, LinkPreviewQuery},
};
use crate::{
    auth::CurrentUser,
    common::{ApiError, ApiResult},
};

fn unsupported_link() -> ApiError {
    ApiError::bad_request("Unsupported link")
}

// GET /social/link-previews
pub(super) async fn get_link_preview(
    _user: CurrentUser,
    Query(query): Query<LinkPreviewQuery>,
) -> ApiResult<Json<LinkPreview>> {
    let url = parse_public_url(&query.url).ok_or_else(unsupported_link)?;
    preview_for(url)
        .await
        .map(Json)
        .ok_or_else(|| ApiError::not_found("No preview available"))
}

// GET /social/link-previews/image
/// Serves the Open Graph image of a previewed page. It takes the page URL, not an image URL, so it
/// cannot be used to fetch arbitrary files.
pub(super) async fn get_link_preview_image(
    _user: CurrentUser,
    Query(query): Query<LinkPreviewQuery>,
) -> ApiResult<Response> {
    let not_found = || ApiError::not_found("No preview image");
    let url = parse_public_url(&query.url).ok_or_else(unsupported_link)?;
    let image_url = preview_for(url)
        .await
        .and_then(|preview| preview.image_url)
        .ok_or_else(not_found)?;
    let (bytes, content_type) = fetch_image(image_url).await.ok_or_else(not_found)?;

    Ok((
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=3600"),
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
