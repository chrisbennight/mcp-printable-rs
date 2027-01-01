//! Caller check for the agentgateway endpoint: the shared bearer, or a token
//! that agentgateway signs for one caller and this server.

use std::{sync::Arc, time::Duration};

use anyhow::{Context as _, ensure};
use axum::{
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header::AUTHORIZATION},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jsonwebtoken::{
    Algorithm, AlgorithmFamily, DecodingKey, Validation, decode, decode_header, jwk::JwkSet,
};
use reqwest::Url;
use serde::Deserialize;
use tokio::{sync::Mutex, time::Instant};

use crate::config::{BearerSecret, SettingsError};

const CACHE_TTL: Duration = Duration::from_mins(1);
/// A failed refresh is retried after this delay, with or without known keys.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(5);

/// Who signs the tokens, for whom, and where the public keys are.
#[derive(Clone, Debug)]
pub struct SignedTokenSettings {
    /// Accepted `iss`.
    pub issuer: String,
    /// Address of the issuer's public keys.
    pub jwks_url: Url,
    /// Accepted `aud`.
    pub audience: String,
    /// Accepted `act.sub`, the gateway that signed for the caller.
    pub actor: String,
}

impl SignedTokenSettings {
    /// Read the signed-token settings, which are set together or not at all.
    pub(crate) fn configure(
        get: &impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, SettingsError> {
        let values = ["ISSUER", "JWKS_URL", "AUDIENCE", "ACTOR"].map(|name| {
            get(&format!("PRINTABLE_AUTHENTIK_{name}")).filter(|value| !value.trim().is_empty())
        });
        match values {
            [None, None, None, None] => Ok(None),
            [Some(issuer), Some(jwks_url), Some(audience), Some(actor)] => Ok(Some(Self {
                issuer,
                jwks_url: jwks_url.parse().map_err(|error| {
                    SettingsError::InvalidKeyAddress(format!("{jwks_url}: {error}"))
                })?,
                audience,
                actor,
            })),
            _ => Err(SettingsError::IncompleteSignedToken),
        }
    }
}

/// What one MCP endpoint accepts.
#[derive(Clone)]
pub(crate) struct CallerAuth {
    bearer: BearerSecret,
    verifier: Option<TokenVerifier>,
}

impl CallerAuth {
    /// Accept the shared bearer, and signed tokens when they are configured.
    pub(crate) fn new(
        bearer: BearerSecret,
        signed: Option<SignedTokenSettings>,
    ) -> reqwest::Result<Self> {
        Ok(Self {
            bearer,
            verifier: signed.map(TokenVerifier::new).transpose()?,
        })
    }
}

fn refuse(reason: String) -> Response {
    tracing::warn!("{reason}");
    (StatusCode::UNAUTHORIZED, reason).into_response()
}

/// Let a request with the shared bearer through unchanged. Otherwise require a
/// signed token and replace `x-forwarded-user` with the user it names.
pub(crate) async fn authenticate(
    State(auth): State<CallerAuth>,
    mut request: Request,
    next: Next,
) -> Response {
    let mut values = request.headers().get_all(AUTHORIZATION).iter();
    let token = values
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    let (Some(token), None) = (token, values.next()) else {
        return refuse("one Authorization header with a Bearer credential is required".into());
    };
    if !auth.bearer.matches(token) {
        let Some(verifier) = &auth.verifier else {
            return refuse("the bearer does not match this endpoint's key".into());
        };
        let caller = async {
            let claims = verifier.verify(token).await?;
            anyhow::Ok((HeaderValue::from_str(&claims.sub)?, claims))
        };
        let (user, claims) = match caller.await {
            Ok(caller) => caller,
            Err(error) => return refuse(format!("signed token refused: {error:#}")),
        };
        tracing::info!(
            user = %claims.sub,
            program = claims.act.act.as_ref().map(|program| program.sub.as_str()),
            "signed caller"
        );
        request.headers_mut().insert("x-forwarded-user", user);
    }
    next.run(request).await
}

#[derive(Deserialize)]
struct Claims {
    sub: String,
    act: Actor,
}

/// The gateway that signed the token, and the program that called it.
#[derive(Deserialize)]
struct Actor {
    sub: String,
    act: Option<Program>,
}

#[derive(Deserialize)]
struct Program {
    sub: String,
}

#[derive(Clone)]
struct TokenVerifier {
    settings: SignedTokenSettings,
    client: reqwest::Client,
    cache: Arc<Mutex<Option<CachedKeys>>>,
}

struct CachedKeys {
    /// The last successfully fetched key set, used until the next one.
    keys: Option<JwkSet>,
    /// Why the last refresh failed.
    error: String,
    /// The key service is not contacted again before this time.
    next_refresh: Instant,
}

impl TokenVerifier {
    fn new(settings: SignedTokenSettings) -> reqwest::Result<Self> {
        Ok(Self {
            settings,
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(5))
                .build()?,
            cache: Arc::new(Mutex::new(None)),
        })
    }

    /// Return the claims of a valid token, or the reason to refuse one that is
    /// not RS256 from a published RSA key with the configured issuer, audience
    /// and outermost actor, or that has expired.
    async fn verify(&self, token: &str) -> anyhow::Result<Claims> {
        let header = decode_header(token)?;
        ensure!(header.alg == Algorithm::RS256, "the algorithm is not RS256");
        let kid = header.kid.context("the token names no key")?;
        let keys = self.keys().await?;
        let key = DecodingKey::from_jwk(keys.find(&kid).context("unknown signing key")?)?;
        ensure!(
            key.family() == AlgorithmFamily::Rsa,
            "the signing key is not RSA"
        );
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[&self.settings.issuer]);
        validation.set_audience(&[&self.settings.audience]);
        validation.set_required_spec_claims(&["iss", "sub", "aud", "exp"]);
        validation.validate_nbf = true;
        validation.leeway = 30;
        let claims = decode::<Claims>(token, &key, &validation)?.claims;
        ensure!(claims.act.sub == self.settings.actor, "wrong actor");
        ensure!(!claims.sub.trim().is_empty(), "the token names no user");
        Ok(claims)
    }

    async fn keys(&self) -> anyhow::Result<JwkSet> {
        // Serialize refreshes and space out failed ones too. Unknown key IDs
        // and an unavailable key service cannot force unbounded requests to it.
        let mut cache = self.cache.lock().await;
        if cache
            .as_ref()
            .is_none_or(|cached| Instant::now() >= cached.next_refresh)
        {
            // Record the retry delay before fetching, so a caller that is
            // cancelled mid-fetch still spaces out the next attempt. Keep the
            // last good keys.
            let previous = cache.take().and_then(|cached| cached.keys);
            let cached = cache.insert(CachedKeys {
                keys: previous,
                error: "the last fetch did not finish".into(),
                next_refresh: Instant::now() + RETRY_AFTER_FAILURE,
            });
            let fetched = self.fetch_keys().await;
            let now = Instant::now();
            match fetched {
                Ok(keys) => {
                    cached.keys = Some(keys);
                    cached.next_refresh = now + CACHE_TTL;
                }
                // A slow failure waits the full delay from when it ended.
                Err(error) => {
                    cached.error = format!("{:#}", anyhow::Error::from(error));
                    tracing::warn!("signing keys could not be fetched: {}", cached.error);
                    cached.next_refresh = now + RETRY_AFTER_FAILURE;
                }
            }
        }
        let cached = cache.as_ref().context("no signing keys")?;
        cached
            .keys
            .clone()
            .with_context(|| format!("signing keys could not be fetched: {}", cached.error))
    }

    async fn fetch_keys(&self) -> reqwest::Result<JwkSet> {
        let request = self.client.get(self.settings.jwks_url.clone());
        request.send().await?.error_for_status()?.json().await
    }
}
