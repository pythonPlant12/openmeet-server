//! Meeting rooms owned by signed-in users, with the same access policies groups have, and invitations to
//! them. Signaling admits people through `services::admit_to_meeting_room`; rooms without a row stay
//! open, as guest meetings always were. Also serves the admin live-rooms API. Owns the `meeting_rooms`
//! and `meeting_room_invitations` tables.

mod admin;
mod handlers;
pub(crate) mod models;
mod routes;
mod serializers;
pub(crate) mod services;

pub(crate) use admin::admin_routes;
pub(crate) use routes::routes;
