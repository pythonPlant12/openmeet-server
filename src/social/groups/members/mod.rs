//! A group's members: the member list, the people an admin may add, adding and removing members,
//! leaving, and the admin role. Owns no tables; memberships are written through
//! `social::conversations::services`.

mod handlers;
mod routes;
mod serializers;

pub(crate) use routes::routes;
