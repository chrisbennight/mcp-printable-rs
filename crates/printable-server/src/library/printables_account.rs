//! Printables sign-in using a Prusa Account WebAuthn passkey and OAuth 2.0
//! token refresh.
//!
//! Printables search and model details need no account, but file downloads
//! require a signed-in Prusa Account Bearer token. When `PRINTABLE_PRUSA_PASSKEY`
//! is configured, the server signs in automatically on the first download,
//! renews the short-lived access token with its OAuth refresh token, and falls
//! back to a fresh passkey sign-in if the refresh token is rejected. Sessions
//! can be kept in `PRINTABLE_LIBRARY_STATE_DIR` so restarts reuse them.

use std::{
    fs,
    io::{Read as _, Write as _},
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use model_library::{Client, LibraryError, PrusaPasskey, PrusaSession, Site, Token};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use crate::{config::SettingsError, error::ToolError};

const PASSKEY_SETTING: &str = "PRINTABLE_PRUSA_PASSKEY";
const TOKEN_SETTING: &str = "PRINTABLE_PRINTABLES_TOKEN";
const STATE_DIR_SETTING: &str = "PRINTABLE_LIBRARY_STATE_DIR";
const SESSION_FILE: &str = "printables-session.json";
const MAXIMUM_SESSION_FILE_BYTES: u64 = 64 * 1024;
/// A Printables access token lasts ~2 hours; refresh it when within 2 minutes
/// of expiry so in-flight downloads do not race the clock.
const EXPIRY_MARGIN_SECONDS: u64 = 120;

/// Printables sign-in settings and the current OAuth session.
pub(crate) struct PrintablesAccount {
    passkey: Option<PrusaPasskey>,
    store: Option<SessionStore>,
    /// SHA-256 of `PRINTABLE_PRINTABLES_TOKEN`, stored with each session so a
    /// newly configured token takes precedence over an older stored session.
    seed_sha256: Option<String>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    session: Option<PrusaSession>,
    /// Changes whenever a new session is kept, so a request that failed with
    /// an older token cannot discard a newer one.
    generation: u64,
    /// The last session could not be written to the state directory.
    store_failed: bool,
}

impl std::fmt::Debug for PrintablesAccount {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PrintablesAccount")
            .field("passkey", &self.passkey.is_some())
            .field("persistent", &self.store.is_some())
            .finish_non_exhaustive()
    }
}

impl PrintablesAccount {
    /// Read Printables sign-in settings and any stored session. Makes no
    /// network request; validates a configured state directory is writable.
    pub(crate) fn configure(get: &impl Fn(&str) -> Option<String>) -> Result<Self, SettingsError> {
        let value = |key: &str| get(key).filter(|value| !value.is_empty());
        let passkey = value(PASSKEY_SETTING)
            .map(|raw| {
                let raw = Zeroizing::new(raw);
                PrusaPasskey::parse(&raw).map_err(|_| SettingsError::Library(PASSKEY_SETTING))
            })
            .transpose()?;
        let store = value(STATE_DIR_SETTING)
            .map(|directory| {
                let directory = PathBuf::from(directory);
                let writable = directory.is_absolute()
                    && directory.is_dir()
                    && tempfile::Builder::new()
                        .prefix(".printable-write-check.")
                        .tempfile_in(&directory)
                        .is_ok();
                writable
                    .then(|| SessionStore {
                        file: directory.join(SESSION_FILE),
                    })
                    .ok_or(SettingsError::Library(STATE_DIR_SETTING))
            })
            .transpose()?;
        let token = value(TOKEN_SETTING)
            .map(|token| Token::new(token).map_err(|_| SettingsError::Library(TOKEN_SETTING)))
            .transpose()?;
        let seed_sha256 = token
            .as_ref()
            .map(|token| sha256_hex(token.expose_secret()));
        let stored = store
            .as_ref()
            .zip(passkey.as_ref())
            .and_then(|(store, passkey)| store.load(passkey.fingerprint()));
        let session = match (stored, token) {
            (Some(stored), Some(_))
                if stored.seed_sha256 == seed_sha256
                    && (!expired(&stored.session) || stored.session.refresh_token.is_some()) =>
            {
                Some(stored.session)
            }
            (_, Some(token)) => Some(PrusaSession::from_token(token)),
            (Some(stored), None) => Some(stored.session),
            (None, None) => None,
        };
        Ok(Self {
            passkey,
            store,
            seed_sha256,
            state: Mutex::new(State {
                session,
                ..State::default()
            }),
        })
    }

    /// The token to start with, from a stored session or the token setting.
    pub(crate) fn initial_token(&self) -> Option<Token> {
        self.state
            .try_lock()
            .ok()
            .and_then(|state| state.session.as_ref().map(|session| session.token.clone()))
    }

    /// Whether Printables downloads can obtain a token, now or by signing in.
    pub(crate) fn downloads_available(&self) -> bool {
        self.passkey.is_some()
            || self.state.try_lock().map_or(true, |state| {
                state.session.as_ref().is_some_and(|session| {
                    !hard_expired(session) || session.refresh_token.is_some()
                })
            })
    }

    pub(crate) fn can_sign_in(&self) -> bool {
        self.passkey.is_some()
            || self.state.try_lock().is_ok_and(|state| {
                state
                    .session
                    .as_ref()
                    .is_some_and(|session| session.refresh_token.is_some())
            })
    }

    /// Sign-in state for `status`. Reports presence and timing, never values.
    pub(crate) fn report(&self) -> Value {
        let mut report = json!({
            "passkey_configured": self.passkey.is_some(),
            "persistent": self.store.is_some(),
        });
        let Ok(state) = self.state.try_lock() else {
            report["state"] = json!("signing_in");
            return report;
        };
        if state.store_failed {
            report["persistence_failed"] = json!(true);
        }
        match &state.session {
            Some(session) if !hard_expired(session) => {
                report["state"] = json!("signed_in");
            }
            Some(_) => {
                report["state"] = json!("expired");
            }
            None => {
                report["state"] = json!("signed_out");
            }
        }
        if let Some(expires) = state
            .session
            .as_ref()
            .and_then(|session| session.expires_at_unix)
        {
            report["expires_unix_ms"] = json!(expires.saturating_mul(1000));
        }
        report
    }

    /// Make sure the client holds a usable Printables token, refreshing with
    /// the OAuth refresh token or signing in with the configured passkey when
    /// none is held or it has expired.
    pub(crate) async fn ensure(&self, client: &Client) -> Result<u64, ToolError> {
        let mut state = self.state.lock().await;
        let mut expired_token = false;
        let mut refresh_token = None;
        if let Some(session) = &state.session {
            let usable = if self.passkey.is_some() || session.refresh_token.is_some() {
                !expired(session)
            } else {
                !hard_expired(session)
            };
            if usable {
                return Ok(state.generation);
            }
            expired_token = true;
            refresh_token = session.refresh_token.clone();
        }

        if let Some(refresh) = refresh_token {
            match client.prusa_refresh(&refresh).await {
                Ok(session) => {
                    self.keep(client, &mut state, session);
                    return Ok(state.generation);
                }
                Err(LibraryError::Authentication { .. }) if self.passkey.is_some() => {
                    tracing::info!(
                        "Printables refresh token was rejected; falling back to passkey sign-in"
                    );
                }
                Err(error @ LibraryError::Authentication { .. }) => {
                    self.forget(client, &mut state);
                    return Err(error.into());
                }
                Err(error) => {
                    return Err(error.into());
                }
            }
        }

        let Some(passkey) = &self.passkey else {
            if expired_token {
                self.forget(client, &mut state);
                return Err(LibraryError::Authentication {
                    site: Site::Printables,
                    said: None,
                }
                .into());
            }
            return Err(LibraryError::CredentialsRequired {
                site: Site::Printables,
                said: None,
            }
            .into());
        };

        let session = client.prusa_sign_in(passkey).await?;
        self.keep(client, &mut state, session);
        Ok(state.generation)
    }

    /// Discard an access token Printables rejected, unless a newer session
    /// already replaced it. Keeps any refresh token so `ensure` can try
    /// refreshing before falling back to a full passkey sign-in.
    pub(crate) async fn invalidate(&self, client: &Client, generation: u64) {
        let mut state = self.state.lock().await;
        if state.generation != generation {
            return;
        }
        client.set_token(Site::Printables, None);
        if let Some(session) = state.session.as_mut() {
            if session.refresh_token.is_some() {
                session.expires_at_unix = Some(0);
            } else {
                self.forget(client, &mut state);
            }
        }
    }

    fn keep(&self, client: &Client, state: &mut State, session: PrusaSession) {
        client.set_token(Site::Printables, Some(session.token.clone()));
        if let (Some(store), Some(passkey)) = (&self.store, &self.passkey) {
            let saved = store.save(passkey.fingerprint(), &session, self.seed_sha256.as_deref());
            if let Err(error) = &saved {
                tracing::warn!(%error, "Printables session could not be stored");
            }
            state.store_failed = saved.is_err();
        }
        state.generation = state.generation.wrapping_add(1);
        state.session = Some(session);
    }

    fn forget(&self, client: &Client, state: &mut State) {
        client.set_token(Site::Printables, None);
        state.session = None;
        if let Some(store) = &self.store {
            store.remove();
        }
    }
}

fn sha256_hex(value: &str) -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;
    Sha256::digest(value.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

fn expired(session: &PrusaSession) -> bool {
    session
        .expires_at_unix
        .is_some_and(|expires| expires <= unix_seconds() + EXPIRY_MARGIN_SECONDS)
}

fn hard_expired(session: &PrusaSession) -> bool {
    session
        .expires_at_unix
        .is_some_and(|expires| expires <= unix_seconds())
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

struct SessionStore {
    file: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct StoredSession {
    format_version: u32,
    passkey_fingerprint: String,
    token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    expires_at_unix: Option<u64>,
    #[serde(default)]
    seed_sha256: Option<String>,
}

struct Loaded {
    session: PrusaSession,
    seed_sha256: Option<String>,
}

impl SessionStore {
    fn load(&self, fingerprint: &str) -> Option<Loaded> {
        let mut bytes = Zeroizing::new(Vec::new());
        fs::File::open(&self.file)
            .ok()?
            .take(MAXIMUM_SESSION_FILE_BYTES)
            .read_to_end(&mut bytes)
            .ok()?;
        let stored: StoredSession = serde_json::from_slice(&bytes).ok()?;
        if stored.format_version != 1 || stored.passkey_fingerprint != fingerprint {
            return None;
        }
        let refresh_token = stored
            .refresh_token
            .and_then(|value| Token::new(value).ok());
        Some(Loaded {
            session: PrusaSession {
                token: Token::new(stored.token).ok()?,
                refresh_token,
                expires_at_unix: stored.expires_at_unix,
            },
            seed_sha256: stored.seed_sha256,
        })
    }

    fn save(
        &self,
        fingerprint: &str,
        session: &PrusaSession,
        seed_sha256: Option<&str>,
    ) -> std::io::Result<()> {
        let directory = self
            .file
            .parent()
            .ok_or_else(|| std::io::Error::other("session file has no directory"))?;
        let bytes = Zeroizing::new(serde_json::to_vec(&StoredSession {
            format_version: 1,
            passkey_fingerprint: fingerprint.to_owned(),
            token: session.token.expose_secret().to_owned(),
            refresh_token: session
                .refresh_token
                .as_ref()
                .map(|token| token.expose_secret().to_owned()),
            expires_at_unix: session.expires_at_unix,
            seed_sha256: seed_sha256.map(str::to_owned),
        })?);
        let mut temporary = tempfile::Builder::new()
            .prefix(".printables-session.")
            .permissions(fs::Permissions::from_mode(0o600))
            .tempfile_in(directory)?;
        temporary.write_all(&bytes)?;
        temporary.as_file().sync_all()?;
        temporary.persist(&self.file).map_err(|error| error.error)?;
        fs::File::open(directory)?.sync_all()
    }

    fn remove(&self) {
        match fs::remove_file(&self.file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(%error, "Printables session could not be removed"),
        }
    }
}
