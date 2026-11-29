//! Rooms: where people meet. Meetings are joined by link; their URLs stay under `/social`.

pub(crate) mod meetings;
mod routes;

pub(crate) use routes::routes;
