//! Email templates. The files are in `templates/email/` and are compiled into the binary, so a deploy
//! never runs without them.
//!
//! Each email has two files that extend the shared layouts: `<name>.html` and `<name>.txt`. The text
//! file also defines the `subject` block. Text templates are not HTML-escaped, so the subject keeps
//! characters such as `&`. `styles.css` is inlined into the HTML at render time.
//!
//! To add an email: write its two files, list them in `TEMPLATES`, and add an [`Email`] variant.

use css_inline::CssInliner;
use minijinja::{Environment, Value, context, value::merge_maps};

const TEMPLATES: &[(&str, &str)] = &[
    (
        "layout.html",
        include_str!("../../templates/email/layout.html"),
    ),
    (
        "layout.txt",
        include_str!("../../templates/email/layout.txt"),
    ),
    (
        "components.html",
        include_str!("../../templates/email/components.html"),
    ),
    (
        "verify_email.html",
        include_str!("../../templates/email/verify_email.html"),
    ),
    (
        "verify_email.txt",
        include_str!("../../templates/email/verify_email.txt"),
    ),
    (
        "reset_password.html",
        include_str!("../../templates/email/reset_password.html"),
    ),
    (
        "reset_password.txt",
        include_str!("../../templates/email/reset_password.txt"),
    ),
];

const STYLES: &str = include_str!("../../templates/email/styles.css");

/// An email the server sends, with the values its templates need.
#[derive(Debug, Clone)]
pub enum Email {
    /// The link that confirms the address of a new password account.
    VerifyEmail {
        name: String,
        link: String,
        expires_in: &'static str,
    },
    /// The link that sets a new password.
    ResetPassword {
        name: String,
        link: String,
        expires_in: &'static str,
    },
}

impl Email {
    fn template_name(&self) -> &'static str {
        match self {
            Self::VerifyEmail { .. } => "verify_email",
            Self::ResetPassword { .. } => "reset_password",
        }
    }

    fn context(&self) -> Value {
        match self {
            Self::VerifyEmail {
                name,
                link,
                expires_in,
            }
            | Self::ResetPassword {
                name,
                link,
                expires_in,
            } => context! { name, link, expires_in => *expires_in },
        }
    }
}

/// A rendered email, ready for a transport.
#[derive(Debug, Clone)]
pub struct RenderedEmail {
    pub subject: String,
    pub html: String,
    pub text: String,
}

/// Renders [`Email`]s with the app name and the public app URL that every template can use.
pub struct EmailRenderer {
    environment: Environment<'static>,
    inliner: CssInliner<'static>,
    app_name: String,
    app_url: String,
}

impl EmailRenderer {
    pub fn new(app_name: impl Into<String>, app_url: impl Into<String>) -> anyhow::Result<Self> {
        let mut environment = Environment::new();
        for (name, source) in TEMPLATES {
            environment.add_template(name, source)?;
        }
        let inliner = CssInliner::options()
            .extra_css(Some(STYLES.into()))
            .load_remote_stylesheets(false)
            // Media queries cannot be inlined, so they stay in a <style> tag for clients that read it.
            .keep_at_rules(true)
            .build();
        Ok(Self {
            environment,
            inliner,
            app_name: app_name.into(),
            app_url: app_url.into(),
        })
    }

    /// The public app URL followed by `path`, for links in emails.
    pub fn link(&self, path: &str) -> String {
        format!("{}{path}", self.app_url)
    }

    /// Renders `email` for the recipient `to`.
    pub fn render(&self, to: &str, email: &Email) -> anyhow::Result<RenderedEmail> {
        let name = email.template_name();
        let base = context! {
            app_name => &self.app_name,
            app_url => &self.app_url,
            email => to,
        };

        let values = merge_maps([email.context(), base]);

        let text_template = self.environment.get_template(&format!("{name}.txt"))?;
        let mut captured = text_template.render_captured(values.clone())?;
        let subject = captured
            .with_state_mut(|state| state.render_block("subject"))?
            .trim()
            .to_string();
        let text = captured.into_output().trim().to_string();

        let html = self
            .environment
            .get_template(&format!("{name}.html"))?
            .render(merge_maps([context! { subject => &subject }, values]))?;
        let html = self.inliner.inline(&html)?;

        Ok(RenderedEmail {
            subject,
            html,
            text,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn renderer() -> EmailRenderer {
        EmailRenderer::new("OpenMeet", "https://openmeets.eu").unwrap()
    }

    fn every_email() -> Vec<Email> {
        vec![
            Email::VerifyEmail {
                name: "Ada".into(),
                link: "https://openmeets.eu/verify-email?token=abc".into(),
                expires_in: "24 hours",
            },
            Email::ResetPassword {
                name: "Ada".into(),
                link: "https://openmeets.eu/reset-password?token=abc".into(),
                expires_in: "1 hour",
            },
        ]
    }

    #[test]
    fn every_email_renders_a_subject_html_and_text() {
        let renderer = renderer();
        for email in every_email() {
            let rendered = renderer.render("ada@example.com", &email).unwrap();

            assert!(!rendered.subject.is_empty(), "{email:?}");
            assert!(!rendered.subject.contains('\n'), "{email:?}");
            assert!(rendered.html.contains("token=abc"), "{email:?}");
            assert!(rendered.text.contains("token=abc"), "{email:?}");
            assert!(rendered.text.contains("ada@example.com"), "{email:?}");
            assert!(!rendered.text.contains("{%"), "{email:?}");
        }
    }

    #[test]
    fn subjects_name_the_app() {
        let rendered = renderer()
            .render("ada@example.com", &every_email()[0])
            .unwrap();

        assert_eq!(rendered.subject, "Confirm your OpenMeet email address");
    }

    #[test]
    fn styles_are_inlined_and_media_queries_kept() {
        let rendered = renderer()
            .render("ada@example.com", &every_email()[0])
            .unwrap();

        assert!(rendered.html.contains(r#"class="button""#));
        assert!(rendered.html.contains("background-color: #0b7a75"));
        assert!(rendered.html.contains("@media"));
    }

    #[test]
    fn user_values_are_escaped_in_html_but_not_in_text() {
        let email = Email::VerifyEmail {
            name: "<b>Ada</b> & Co".into(),
            link: "https://openmeets.eu/verify-email?token=abc".into(),
            expires_in: "24 hours",
        };

        let rendered = renderer().render("ada@example.com", &email).unwrap();

        assert!(!rendered.html.contains("<b>Ada</b>"));
        assert!(rendered.html.contains("&lt;b&gt;Ada&lt;/b&gt;"));
        assert!(rendered.text.contains("<b>Ada</b> & Co"));
    }

    #[test]
    fn links_join_the_app_url_and_path() {
        assert_eq!(
            renderer().link("/verify-email?token=abc"),
            "https://openmeets.eu/verify-email?token=abc"
        );
    }
}
