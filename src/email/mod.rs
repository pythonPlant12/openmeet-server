//! Outgoing email: templates rendered from `templates/email/`, a queue that keeps delivery off the request
//! path, and the transports that deliver. Handlers call [`EmailService::send`] and never wait for delivery.

mod service;
mod templates;
mod transport;

pub use service::EmailService;
pub use templates::{Email, EmailRenderer, RenderedEmail};
pub use transport::{EmailTransport, LogTransport, OutgoingEmail, SmtpSecurity, SmtpTransport};
