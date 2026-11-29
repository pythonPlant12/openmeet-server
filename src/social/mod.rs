mod accounts;
mod avatars;
pub(crate) mod badges;
mod call_sessions;
mod conversations;
pub(crate) mod events;
pub(crate) mod friends;
pub(crate) mod gifs;
mod group_invitations;
mod handlers;
pub(crate) mod link_previews;
mod meetings;
mod messages;
mod models;
pub(crate) mod notifications;
pub(crate) mod presence;
mod routes;
mod shared_media;

pub use accounts::delete_account;
pub use call_sessions::{
    SfuRoomAuthorization, authorize_sfu_room, call_session_routes, start_call_session,
};
pub use conversations::conversation_routes;
pub use events::services::SocialEventHub;
pub use meetings::MeetingRecorder;
pub(crate) use messages::{excerpt as message_excerpt, validate_reaction};
pub(crate) use routes::routes;

// Used by rooms/meetings until users, groups, and avatars move to the feature layout.
pub(crate) use avatars::user_avatar_url;
pub(crate) use conversations::{hash_group_password, verify_group_password};
pub(crate) use handlers::{user_search_pattern, validated_user_search_query};
pub(crate) use models::GroupAccessPolicy;
