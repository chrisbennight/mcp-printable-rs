//! Bounded, typed access to public 3D model repositories.
//!
//! Each site is reached only at its fixed API origin. A download follows at
//! most [`MAXIMUM_REDIRECTS`] redirects, and every hop must stay on the site's
//! allowed file hosts over HTTPS. Access tokens are sent only to the site's API
//! origin, never to file hosts. Errors carry the site's own reason.

mod bambu;
mod client;
mod makerworld;
mod printables;
mod prusa;
mod reference;
mod text;
mod thingiverse;
mod types;
mod wire;

use std::fmt;

use thiserror::Error;
use zeroize::Zeroizing;

pub use bambu::{
    AuthenticatorSecret, BambuAccount, Challenge, CodeSource, Password, Session, SignIn,
};
pub use client::{Client, Credentials, FileStream, MAXIMUM_REDIRECTS};
pub use prusa::{PrusaPasskey, PrusaSession};
pub use reference::model_id;
pub use types::{
    FileKind, License, MAXIMUM_SEARCH_LIMIT, ModelDetail, ModelSummary, RemoteFile, SearchPage,
    SearchQuery, SearchSort, Site,
};

/// One site access token. Debug output is always redacted.
#[derive(Clone)]
pub struct Token(Zeroizing<String>);

impl Token {
    /// Validate and protect a token.
    ///
    /// # Errors
    ///
    /// Returns an error for an empty value or one containing whitespace or
    /// control characters, which cannot be sent in an HTTP header.
    pub fn new(value: String) -> Result<Self, LibraryError> {
        let value = Zeroizing::new(value);
        if value.is_empty()
            || value
                .chars()
                .any(|character| character.is_whitespace() || character.is_control())
        {
            return Err(LibraryError::InvalidConfiguration("access token"));
        }
        Ok(Self(value))
    }

    pub(crate) fn expose(&self) -> &str {
        self.0.as_str()
    }

    /// The token text, for storing a session where only the server can read
    /// it. Never log or return it.
    pub fn expose_secret(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Token([REDACTED])")
    }
}

/// The site's own answer, appended to an error, when a site gave one.
fn answered(answer: &Option<String>) -> String {
    answer
        .as_ref()
        .map(|answer| format!("; the site answered {answer}"))
        .unwrap_or_default()
}

/// Errors expose typed details and the site's own answer. `said` is its HTTP
/// status and the answer as it was sent, or `None` when no site was asked.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum LibraryError {
    #[error("invalid model library configuration: {0}")]
    InvalidConfiguration(&'static str),
    #[error("{0}")]
    InvalidRequest(String),
    #[error("{site} requires an access token for this operation; none is configured{}", answered(.said))]
    CredentialsRequired { site: Site, said: Option<String> },
    #[error("{site} rejected the configured access token; it may have expired{}", answered(.said))]
    Authentication { site: Site, said: Option<String> },
    #[error("{site} refused access: {reason}")]
    Forbidden { site: Site, reason: String },
    #[error("{site} has no such model or file{}", answered(.said))]
    NotFound { site: Site, said: Option<String> },
    #[error(
        "{site} is asking this server to solve a CAPTCHA; wait, then try again, or download the file in a browser and upload it{}", answered(.said)
    )]
    Challenged { site: Site, said: Option<String> },
    #[error("{site} is limiting request rates; wait before trying again{}", answered(.said))]
    RateLimited { site: Site, said: Option<String> },
    #[error("{site} is temporarily unavailable: {reason}")]
    Unavailable { site: Site, reason: String },
    #[error("{site} returned a response this client does not understand")]
    IncompatibleResponse { site: Site },
    #[error("{site} {detail}")]
    UnexpectedReply { site: Site, detail: String },
    #[error("{site} rejected this client's request: {reason}")]
    RequestRejected { site: Site, reason: String },
    #[error("{site} returned a response larger than this client accepts")]
    ResponseTooLarge { site: Site },
    #[error("the file is larger than the configured limit of {limit} bytes")]
    FileTooLarge { limit: u64 },
    #[error("{site} sent the download to a host outside its allowed file hosts")]
    DisallowedHost { site: Site },
    #[error("the download from {site} was interrupted: {reason}")]
    Interrupted { site: Site, reason: String },
    #[error("{site} sign-in failed: {reason}")]
    SignInRejected { site: Site, reason: String },
    #[error("the {site} sign-in code expired; Bambu Lab has emailed a new one{}", answered(.said))]
    SignInCodeExpired { site: Site, said: Option<String> },
}
