//! Paging and the search-text rule that the group search, member, and candidate lists share.

use crate::common::{ApiError, ApiResult};

pub(super) const GROUP_PAGE_SIZE: i64 = 50;

pub(super) fn invalid_search_query() -> ApiError {
    ApiError::bad_request("Query must be 2 to 80 characters")
}

pub(super) fn validated_page_offset(offset: Option<i64>) -> ApiResult<i64> {
    match offset.unwrap_or(0) {
        offset if offset >= 0 => Ok(offset),
        _ => Err(ApiError::bad_request("Offset must not be negative")),
    }
}

/// Trims the extra look-ahead row and returns the offset of the next page, if one exists.
pub(super) fn next_page_offset<T>(rows: &mut Vec<T>, offset: i64) -> Option<i64> {
    let has_more = rows.len() as i64 > GROUP_PAGE_SIZE;
    rows.truncate(GROUP_PAGE_SIZE as usize);
    has_more.then_some(offset + GROUP_PAGE_SIZE)
}
