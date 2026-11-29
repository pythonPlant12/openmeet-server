//! Avatar storage with thumbnails. Lists render avatars at about 48 CSS pixels, so every stored
//! avatar has a small square thumbnail next to the original, and full images load only on demand.
//! The thumbnail key is derived from the original key, so no extra database column is needed.
//! Uploads are checked here before anything is stored. Groups use the same storage for group avatars.

use std::io::Cursor;

use axum::{
    body::Body,
    extract::Multipart,
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use image::{ImageFormat, ImageReader, Limits, imageops::FilterType};
use serde::Deserialize;

use crate::{
    common::{ApiError, ApiResult, http::has_matching_if_none_match},
    storage::AvatarStorage,
};

/// Covers 48px list avatars on high-density screens and the 112px account tile.
const THUMBNAIL_SIZE: u32 = 128;
const MAX_SOURCE_DIMENSION: u32 = 8_192;
const MAX_DECODE_BYTES: u64 = 256 * 1024 * 1024;
const THUMBNAIL_JPEG_QUALITY: u8 = 85;
const CACHE_CONTROL: &str = "private, no-cache, max-age=0, must-revalidate";

const MAX_AVATAR_BYTES: usize = 5 * 1024 * 1024;
/// The request body limit for avatar uploads: the largest avatar plus room for the multipart framing.
pub(crate) const MAX_AVATAR_UPLOAD_BYTES: usize = MAX_AVATAR_BYTES + 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum AvatarSize {
    Thumb,
    #[default]
    Full,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct AvatarQuery {
    #[serde(default)]
    pub(crate) size: AvatarSize,
}

struct Thumbnail {
    content_type: &'static str,
    bytes: Vec<u8>,
}

/// Builds a user avatar URL whose revision changes with every upload, because each upload gets a
/// new random file name. Clients can then cache avatars by URL without showing stale pictures.
pub(crate) fn user_avatar_url(user_id: uuid::Uuid, avatar_key: &str) -> String {
    let revision = avatar_key
        .rsplit('/')
        .next()
        .and_then(|file_name| file_name.split('.').next())
        .unwrap_or(avatar_key);
    format!("/social/users/{user_id}/avatar?v={revision}")
}

fn thumbnail_key(avatar_key: &str) -> String {
    format!("{avatar_key}.thumb")
}

/// Decodes the upload and renders a center-cropped square thumbnail. Opaque images become JPEG;
/// images with transparency become PNG so the transparent areas survive.
fn render_thumbnail(bytes: &[u8]) -> anyhow::Result<Thumbnail> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_DIMENSION);
    limits.max_image_height = Some(MAX_SOURCE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits);

    let thumbnail =
        reader
            .decode()?
            .resize_to_fill(THUMBNAIL_SIZE, THUMBNAIL_SIZE, FilterType::Lanczos3);
    let mut output = Cursor::new(Vec::new());
    let content_type = if thumbnail.color().has_alpha() {
        thumbnail
            .to_rgba8()
            .write_to(&mut output, ImageFormat::Png)?;
        "image/png"
    } else {
        let encoder =
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, THUMBNAIL_JPEG_QUALITY);
        thumbnail.to_rgb8().write_with_encoder(encoder)?;
        "image/jpeg"
    };
    Ok(Thumbnail {
        content_type,
        bytes: output.into_inner(),
    })
}

/// Stores an uploaded avatar and its thumbnail. Undecodable images are rejected before anything
/// is written, and a failed thumbnail write removes the original so no half-stored avatar remains.
pub(crate) async fn store_avatar(
    storage: &dyn AvatarStorage,
    key: &str,
    content_type: &str,
    bytes: Vec<u8>,
) -> ApiResult<()> {
    let source = bytes.clone();
    let thumbnail = tokio::task::spawn_blocking(move || render_thumbnail(&source))
        .await
        .map_err(|error| storage_error(error.into()))?
        .map_err(|error| {
            tracing::warn!(%error, "Rejected undecodable avatar upload");
            ApiError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Avatar image could not be read",
            )
        })?;

    storage
        .upload(key, content_type, bytes)
        .await
        .map_err(storage_error)?;
    if let Err(error) = storage
        .upload(&thumbnail_key(key), thumbnail.content_type, thumbnail.bytes)
        .await
    {
        if let Err(delete_error) = storage.delete(key).await {
            tracing::error!(%delete_error, avatar_key = %key, "Failed to remove avatar without thumbnail");
        }
        return Err(storage_error(error));
    }
    Ok(())
}

/// Removes an avatar and its thumbnail. Both deletes run so one failure does not leak the other.
pub(crate) async fn delete_avatar(storage: &dyn AvatarStorage, key: &str) -> anyhow::Result<()> {
    let original = storage.delete(key).await;
    let thumbnail = storage.delete(&thumbnail_key(key)).await;
    original.and(thumbnail)
}

/// Serves an avatar in the requested size with an ETag. Avatars stored before thumbnails existed
/// get their thumbnail rendered and saved on first request.
pub(crate) async fn avatar_response(
    storage: &dyn AvatarStorage,
    headers: &HeaderMap,
    avatar_key: &str,
    size: AvatarSize,
) -> ApiResult<Response> {
    let etag = match size {
        AvatarSize::Full => format!("\"{avatar_key}\""),
        AvatarSize::Thumb => format!("\"{}\"", thumbnail_key(avatar_key)),
    };
    if has_matching_if_none_match(headers, &etag) {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag)
            .header(header::CACHE_CONTROL, CACHE_CONTROL)
            .body(Body::empty())
            .map_err(ApiError::internal);
    }

    let (content_type, bytes) = match size {
        AvatarSize::Full => {
            let avatar = storage.download(avatar_key).await.map_err(storage_error)?;
            (avatar.content_type, avatar.bytes)
        }
        AvatarSize::Thumb => match storage.download(&thumbnail_key(avatar_key)).await {
            Ok(thumbnail) => (thumbnail.content_type, thumbnail.bytes),
            Err(_) => backfill_thumbnail(storage, avatar_key).await?,
        },
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ETAG, etag)
        .header(header::CACHE_CONTROL, CACHE_CONTROL)
        .body(Body::from(bytes))
        .map_err(ApiError::internal)
}

async fn backfill_thumbnail(
    storage: &dyn AvatarStorage,
    avatar_key: &str,
) -> ApiResult<(String, Vec<u8>)> {
    let original = storage.download(avatar_key).await.map_err(storage_error)?;
    let source = original.bytes.clone();
    let rendered = tokio::task::spawn_blocking(move || render_thumbnail(&source))
        .await
        .map_err(|error| storage_error(error.into()))?;
    let thumbnail = match rendered {
        Ok(thumbnail) => thumbnail,
        Err(error) => {
            // An unreadable legacy image still has its original, which the browser may display.
            tracing::warn!(%error, %avatar_key, "Serving original avatar because its thumbnail could not be rendered");
            return Ok((original.content_type, original.bytes));
        }
    };
    if let Err(error) = storage
        .upload(
            &thumbnail_key(avatar_key),
            thumbnail.content_type,
            thumbnail.bytes.clone(),
        )
        .await
    {
        tracing::warn!(%error, %avatar_key, "Failed to save backfilled avatar thumbnail");
    }
    Ok((thumbnail.content_type.to_string(), thumbnail.bytes))
}

/// An avatar upload that passed the type, size, and signature checks.
pub(crate) struct AvatarUpload {
    pub(crate) content_type: String,
    pub(crate) extension: &'static str,
    pub(crate) bytes: Vec<u8>,
}

/// Reads the one `avatar` field of a multipart upload and checks its type, size, and signature before
/// anything is stored.
pub(crate) async fn parse_avatar_upload(mut multipart: Multipart) -> ApiResult<AvatarUpload> {
    let mut avatar = None;

    while let Some(field) = multipart.next_field().await.map_err(multipart_error)? {
        if field.name() != Some("avatar") || avatar.is_some() {
            return Err(ApiError::bad_request("Submit exactly one avatar file"));
        }
        let content_type = field.content_type().map(str::to_owned).ok_or_else(|| {
            ApiError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Avatar content type is required",
            )
        })?;
        let extension = avatar_extension(&content_type).ok_or_else(|| {
            ApiError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Avatar must be a JPEG, PNG, WebP, or GIF image",
            )
        })?;
        let bytes = field.bytes().await.map_err(multipart_error)?;
        if !valid_avatar_size(bytes.len()) {
            return Err(ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Avatar must be between 1 byte and 5 MiB",
            ));
        }
        if !has_image_signature(&content_type, &bytes) {
            return Err(ApiError::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Avatar contents do not match its image type",
            ));
        }
        avatar = Some(AvatarUpload {
            content_type,
            extension,
            bytes: bytes.to_vec(),
        });
    }

    avatar.ok_or_else(|| ApiError::bad_request("Avatar file is required"))
}

fn avatar_extension(content_type: &str) -> Option<&'static str> {
    match image_media_type(content_type).as_str() {
        "image/jpeg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        _ => None,
    }
}

fn has_image_signature(content_type: &str, bytes: &[u8]) -> bool {
    match image_media_type(content_type).as_str() {
        "image/jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        _ => false,
    }
}

fn valid_avatar_size(size: usize) -> bool {
    (1..=MAX_AVATAR_BYTES).contains(&size)
}

fn image_media_type(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

fn multipart_error(error: axum::extract::multipart::MultipartError) -> ApiError {
    tracing::warn!(%error, "Invalid avatar upload");
    ApiError::bad_request("Invalid avatar upload")
}

fn storage_error(error: anyhow::Error) -> ApiError {
    tracing::error!(%error, "Avatar storage error");
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "Avatar storage is unavailable",
    )
}

#[cfg(test)]
mod tests {
    use image::{DynamicImage, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};

    use super::{
        MAX_AVATAR_BYTES, THUMBNAIL_SIZE, avatar_extension, has_image_signature, render_thumbnail,
        thumbnail_key, valid_avatar_size,
    };

    fn encode(image: DynamicImage, format: ImageFormat) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image.write_to(&mut bytes, format).unwrap();
        bytes.into_inner()
    }

    #[test]
    fn renders_square_jpeg_thumbnails_for_opaque_images() {
        let source = encode(
            DynamicImage::ImageRgb8(RgbImage::from_pixel(640, 320, Rgb([11, 122, 117]))),
            ImageFormat::Png,
        );

        let thumbnail = render_thumbnail(&source).unwrap();
        let decoded = image::load_from_memory(&thumbnail.bytes).unwrap();

        assert_eq!(thumbnail.content_type, "image/jpeg");
        assert_eq!(
            (decoded.width(), decoded.height()),
            (THUMBNAIL_SIZE, THUMBNAIL_SIZE)
        );
    }

    #[test]
    fn keeps_transparency_as_png() {
        let source = encode(
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(200, 200, Rgba([0, 0, 0, 0]))),
            ImageFormat::Png,
        );

        assert_eq!(render_thumbnail(&source).unwrap().content_type, "image/png");
    }

    #[test]
    fn rejects_bytes_that_are_not_an_image() {
        assert!(render_thumbnail(b"\x89PNG\r\n\x1a\nnot really a png").is_err());
    }

    #[test]
    fn user_avatar_urls_change_with_each_upload() {
        let user_id = uuid::Uuid::nil();
        assert_eq!(
            super::user_avatar_url(user_id, "avatars/user/0a1b.png"),
            format!("/social/users/{user_id}/avatar?v=0a1b")
        );
        assert_ne!(
            super::user_avatar_url(user_id, "avatars/user/first.png"),
            super::user_avatar_url(user_id, "avatars/user/second.png")
        );
    }

    #[test]
    fn derives_thumbnail_keys_from_avatar_keys() {
        assert_eq!(
            thumbnail_key("avatars/user/one.png"),
            "avatars/user/one.png.thumb"
        );
    }

    #[test]
    fn limits_avatar_content_types() {
        assert_eq!(avatar_extension("image/png"), Some("png"));
        assert_eq!(avatar_extension("image/svg+xml"), None);
        assert_eq!(avatar_extension("application/octet-stream"), None);
    }

    #[test]
    fn accepts_avatar_files_through_five_mebibytes() {
        assert!(valid_avatar_size(1));
        assert!(valid_avatar_size(MAX_AVATAR_BYTES));
        assert!(!valid_avatar_size(0));
        assert!(!valid_avatar_size(MAX_AVATAR_BYTES + 1));
    }

    #[test]
    fn rejects_mime_declared_images_without_matching_signatures() {
        assert!(has_image_signature("image/png", b"\x89PNG\r\n\x1a\n"));
        assert!(!has_image_signature("image/png", b"not an image"));
        assert!(has_image_signature("image/webp", b"RIFFxxxxWEBP"));
    }

    #[test]
    fn accepts_image_content_type_parameters() {
        assert_eq!(avatar_extension("image/png; charset=binary"), Some("png"));
        assert!(has_image_signature(
            "image/png; charset=binary",
            b"\x89PNG\r\n\x1a\nimage data"
        ));
    }
}
