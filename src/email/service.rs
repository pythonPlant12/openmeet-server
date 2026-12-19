//! The email queue. Handlers enqueue and return at once; a worker delivers with a bounded number of
//! concurrent sends and retries failed attempts with backoff. Queued emails live in memory, so a restart
//! drops the ones not yet sent. Every email the server sends today can be requested again by the user
//! (resend verification, forgot password), so a durable outbox is not needed yet.

use std::{sync::Arc, time::Duration};

use lettre::message::Mailbox;
use tokio::sync::{Semaphore, mpsc};

use super::{
    templates::{Email, EmailRenderer},
    transport::{EmailTransport, LogTransport, OutgoingEmail, SmtpSecurity, SmtpTransport},
};

/// Emails waiting for a worker. A full queue drops new emails rather than slowing requests down.
const QUEUE_CAPACITY: usize = 1_024;
/// Concurrent deliveries. SMTP providers throttle connections, so a few parallel sends are enough.
const MAX_CONCURRENT_DELIVERIES: usize = 4;
/// Waits before each retry. The number of entries sets the number of retries.
const RETRY_DELAYS: &[Duration] = &[
    Duration::from_secs(2),
    Duration::from_secs(10),
    Duration::from_secs(60),
];

const DEFAULT_APP_NAME: &str = "OpenMeet";
const DEFAULT_APP_URL: &str = "http://localhost:5174";
const DEFAULT_FROM: &str = "OpenMeet <no-reply@localhost>";

/// Renders emails and queues them for delivery. Cheap to clone.
#[derive(Clone)]
pub struct EmailService {
    renderer: Arc<EmailRenderer>,
    sender: mpsc::Sender<OutgoingEmail>,
}

impl EmailService {
    /// Starts the delivery worker. Needs a Tokio runtime.
    pub fn start(renderer: EmailRenderer, transport: Arc<dyn EmailTransport>) -> Self {
        let (sender, receiver) = mpsc::channel(QUEUE_CAPACITY);
        tokio::spawn(run_worker(receiver, transport));
        Self {
            renderer: Arc::new(renderer),
            sender,
        }
    }

    /// Reads `APP_NAME`, `APP_URL`, `EMAIL_FROM`, and the `SMTP_*` settings. Without `SMTP_HOST`, emails
    /// are logged instead of sent, so development works without a mail server.
    pub fn from_env() -> anyhow::Result<Self> {
        let app_name = env_or("APP_NAME", DEFAULT_APP_NAME);
        let app_url = env_or("APP_URL", DEFAULT_APP_URL)
            .trim_end_matches('/')
            .to_string();
        let renderer = EmailRenderer::new(app_name, app_url)?;

        let host = env_or("SMTP_HOST", "");
        let transport: Arc<dyn EmailTransport> = if host.is_empty() {
            tracing::warn!("SMTP_HOST is not set; emails are logged instead of sent");
            Arc::new(LogTransport)
        } else {
            let security = SmtpSecurity::parse(&env_or("SMTP_SECURITY", ""))
                .ok_or_else(|| anyhow::anyhow!("SMTP_SECURITY must be starttls, tls, or none"))?;
            let port = match env_or("SMTP_PORT", "").as_str() {
                "" => security.default_port(),
                port => port.parse()?,
            };
            let username = env_or("SMTP_USERNAME", "");
            let credentials =
                (!username.is_empty()).then(|| (username, env_or("SMTP_PASSWORD", "")));
            let from: Mailbox = env_or("EMAIL_FROM", DEFAULT_FROM).parse()?;
            tracing::info!(%host, port, ?security, "SMTP email delivery configured");
            Arc::new(SmtpTransport::new(
                &host,
                port,
                security,
                credentials,
                from,
            )?)
        };

        Ok(Self::start(renderer, transport))
    }

    /// The public app URL followed by `path`, for links in emails.
    pub fn link(&self, path: &str) -> String {
        self.renderer.link(path)
    }

    /// Renders `email` and queues it for `to`. Never fails the caller: a render failure or a full queue
    /// is logged and counted, and the user can ask for the email again.
    pub fn send(&self, to: &str, email: Email) {
        let rendered = match self.renderer.render(to, &email) {
            Ok(rendered) => rendered,
            Err(error) => {
                tracing::error!(%error, ?email, "Failed to render email");
                metrics::counter!("emails_failed_total").increment(1);
                return;
            }
        };
        let outgoing = OutgoingEmail {
            to: to.to_string(),
            subject: rendered.subject,
            html: rendered.html,
            text: rendered.text,
        };
        if let Err(error) = self.sender.try_send(outgoing) {
            tracing::error!(%error, "Email queue is full or closed; email dropped");
            metrics::counter!("emails_failed_total").increment(1);
        }
    }
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name)
        .map(|value| value.trim().to_string())
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_string())
}

async fn run_worker(
    mut receiver: mpsc::Receiver<OutgoingEmail>,
    transport: Arc<dyn EmailTransport>,
) {
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_DELIVERIES));
    while let Some(email) = receiver.recv().await {
        let Ok(permit) = Arc::clone(&permits).acquire_owned().await else {
            return;
        };
        let transport = Arc::clone(&transport);
        tokio::spawn(async move {
            deliver(transport.as_ref(), &email, RETRY_DELAYS).await;
            drop(permit);
        });
    }
}

/// Sends `email`, retrying after each delay in `retry_delays`.
async fn deliver(transport: &dyn EmailTransport, email: &OutgoingEmail, retry_delays: &[Duration]) {
    let mut delays = retry_delays.iter();
    loop {
        match transport.send(email).await {
            Ok(()) => {
                metrics::counter!("emails_sent_total").increment(1);
                return;
            }
            Err(error) => match delays.next() {
                Some(delay) => {
                    tracing::warn!(%error, to = %email.to, retry_in = ?delay, "Email delivery failed; retrying");
                    tokio::time::sleep(*delay).await;
                }
                None => {
                    tracing::error!(%error, to = %email.to, subject = %email.subject, "Email delivery failed; giving up");
                    metrics::counter!("emails_failed_total").increment(1);
                    return;
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;

    /// Fails the first `failures` attempts, then records what it sends.
    struct FakeTransport {
        failures: Mutex<usize>,
        sent: Mutex<Vec<OutgoingEmail>>,
        delivered: mpsc::UnboundedSender<()>,
    }

    #[async_trait]
    impl EmailTransport for FakeTransport {
        async fn send(&self, email: &OutgoingEmail) -> anyhow::Result<()> {
            let mut failures = self.failures.lock().unwrap();
            if *failures > 0 {
                *failures -= 1;
                anyhow::bail!("relay unavailable");
            }
            self.sent.lock().unwrap().push(email.clone());
            let _ = self.delivered.send(());
            Ok(())
        }
    }

    fn fake_transport(failures: usize) -> (Arc<FakeTransport>, mpsc::UnboundedReceiver<()>) {
        let (delivered, receiver) = mpsc::unbounded_channel();
        let transport = Arc::new(FakeTransport {
            failures: Mutex::new(failures),
            sent: Mutex::new(Vec::new()),
            delivered,
        });
        (transport, receiver)
    }

    fn outgoing() -> OutgoingEmail {
        OutgoingEmail {
            to: "ada@example.com".into(),
            subject: "Hello".into(),
            html: "<p>Hello</p>".into(),
            text: "Hello".into(),
        }
    }

    #[tokio::test]
    async fn queued_emails_are_rendered_and_delivered() {
        let (transport, mut delivered) = fake_transport(0);
        let renderer = EmailRenderer::new("OpenMeet", "https://openmeets.eu").unwrap();
        let service = EmailService::start(renderer, transport.clone());

        service.send(
            "ada@example.com",
            Email::ResetPassword {
                name: "Ada".into(),
                link: service.link("/reset-password?token=abc"),
                expires_in: "1 hour",
            },
        );
        delivered.recv().await.unwrap();

        let sent = transport.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].to, "ada@example.com");
        assert_eq!(sent[0].subject, "Reset your OpenMeet password");
        assert!(
            sent[0]
                .text
                .contains("https://openmeets.eu/reset-password?token=abc")
        );
    }

    #[tokio::test]
    async fn failed_attempts_are_retried() {
        let (transport, _delivered) = fake_transport(2);

        deliver(transport.as_ref(), &outgoing(), &[Duration::ZERO; 2]).await;

        assert_eq!(transport.sent.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn delivery_gives_up_after_the_last_retry() {
        let (transport, _delivered) = fake_transport(3);

        deliver(transport.as_ref(), &outgoing(), &[Duration::ZERO; 2]).await;

        assert!(transport.sent.lock().unwrap().is_empty());
    }
}
