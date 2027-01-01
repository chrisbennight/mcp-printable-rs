//! Prusa Account WebAuthn passkey sign-in and OAuth 2.0 token refresh for
//! Printables downloads.
//!
//! Printables requires a signed-in Prusa Account Bearer token to issue model
//! download links (`getDownloadLink`). This client authenticates with a
//! configured discoverable P-256 ECDSA passkey via WebAuthn + OAuth 2.0 PKCE
//! against `account.prusa3d.com`, and renews short-lived access tokens with
//! the resulting OAuth refresh token.

use std::{
    collections::BTreeMap,
    fmt,
    fmt::Write as _,
    time::{SystemTime, UNIX_EPOCH},
};

use data_encoding::{BASE64, BASE64URL_NOPAD};
use reqwest::{StatusCode, header};
use ring::{
    rand::{SecureRandom, SystemRandom},
    signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair},
};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use url::Url;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{
    LibraryError, Site, Token,
    client::{Client, Exchange, MAXIMUM_REDIRECTS, first_reason},
};

const SITE: Site = Site::Printables;
const PRUSA_RP_ID: &str = "account.prusa3d.com";
const OAUTH_CLIENT_ID: &str = "oamhmhZez7opFosnwzElIgE2oGgI2iJORSkw587O";
const OAUTH_REDIRECT_URI: &str = "prusaslicer://login";
const OAUTH_SCOPE: &str = "basic_info";
/// WebAuthn authenticator data flags: UP (0x01) | UV (0x04) | BE (0x08) | BS (0x10).
const WEBAUTHN_FLAGS: u8 = 0x1D;

/// A validated discoverable P-256 ECDSA WebAuthn passkey for `account.prusa3d.com`.
/// Debug output is always redacted and the private key bytes are zeroized on drop.
#[derive(Clone)]
pub struct PrusaPasskey {
    credential_id: Vec<u8>,
    user_handle: Vec<u8>,
    private_key_der: Zeroizing<Vec<u8>>,
    rp_id: String,
    counter: u32,
    fingerprint: String,
}

impl fmt::Debug for PrusaPasskey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PrusaPasskey")
            .field("rp_id", &self.rp_id)
            .field("fingerprint", &self.fingerprint)
            .field("private_key", &"[REDACTED]")
            .finish()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPasskey {
    credential_id: String,
    key_value: String,
    user_handle: String,
    rp_id: String,
    #[serde(default)]
    key_algorithm: Option<String>,
    #[serde(default)]
    key_curve: Option<String>,
    #[serde(default)]
    counter: Option<CounterField>,
    #[serde(default)]
    discoverable: Option<DiscoverableField>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CounterField {
    Number(u32),
    Text(String),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum DiscoverableField {
    Bool(bool),
    Text(String),
}

impl DiscoverableField {
    fn is_explicitly_false(&self) -> bool {
        match self {
            Self::Bool(value) => !*value,
            Self::Text(text) => text.trim().eq_ignore_ascii_case("false"),
        }
    }
}

impl PrusaPasskey {
    /// Parse a Prusa Account passkey from Bitwarden JSON (a full export object
    /// containing `fido2Credentials`, a `"fido2Credentials": [...]` fragment, a
    /// JSON array, or a single credential object).
    ///
    /// # Errors
    ///
    /// Returns [`LibraryError::InvalidConfiguration`] if no valid discoverable
    /// P-256 ECDSA credential for `account.prusa3d.com` is found or the PKCS#8
    /// private key cannot be loaded.
    pub fn parse(input: &str) -> Result<Self, LibraryError> {
        let invalid = || LibraryError::InvalidConfiguration("Prusa passkey");
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(invalid());
        }
        let raw_list = parse_raw_list(trimmed).ok_or_else(invalid)?;
        raw_list
            .into_iter()
            .filter(|cred| cred.rp_id.eq_ignore_ascii_case(PRUSA_RP_ID))
            .find_map(Self::from_raw)
            .ok_or_else(invalid)
    }

    fn from_raw(raw: RawPasskey) -> Option<Self> {
        if raw
            .discoverable
            .as_ref()
            .is_some_and(DiscoverableField::is_explicitly_false)
        {
            return None;
        }
        if let Some(alg) = raw.key_algorithm.as_deref()
            && !alg.eq_ignore_ascii_case("ECDSA")
        {
            return None;
        }
        if let Some(curve) = raw.key_curve.as_deref()
            && !curve.eq_ignore_ascii_case("P-256")
        {
            return None;
        }

        let credential_id = decode_credential_id(&raw.credential_id)?;
        let user_handle = decode_base64_any(&raw.user_handle)?;
        let private_key_der = Zeroizing::new(decode_base64_any(&raw.key_value)?);
        if credential_id.is_empty() || user_handle.is_empty() || private_key_der.is_empty() {
            return None;
        }

        let counter = match raw.counter {
            None => 0,
            Some(CounterField::Number(value)) => value,
            Some(CounterField::Text(text)) => text.trim().parse::<u32>().ok()?,
        };

        // Validate the PKCS#8 P-256 private key up front so a malformed key is
        // rejected at configuration time.
        let rng = SystemRandom::new();
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &private_key_der, &rng).ok()?;

        let fingerprint = sha256_hex(&credential_id);
        Some(Self {
            credential_id,
            user_handle,
            private_key_der,
            rp_id: PRUSA_RP_ID.to_owned(),
            counter,
            fingerprint,
        })
    }

    /// A non-secret SHA-256 fingerprint of the credential ID, used to bind
    /// stored sessions to the configured passkey.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    fn sign_assertion(
        &self,
        challenge: &str,
        origin: &str,
    ) -> Result<serde_json::Value, LibraryError> {
        let client_data = json!({
            "type": "webauthn.get",
            "challenge": challenge,
            "origin": origin,
            "crossOrigin": false,
        });
        let client_data_bytes = serde_json::to_vec(&client_data)
            .map_err(|_| LibraryError::InvalidConfiguration("Prusa passkey"))?;

        let rp_id_hash = Sha256::digest(self.rp_id.as_bytes());
        let mut auth_data = Vec::with_capacity(32 + 1 + 4);
        auth_data.extend_from_slice(&rp_id_hash);
        auth_data.push(WEBAUTHN_FLAGS);
        auth_data.extend_from_slice(&self.counter.to_be_bytes());

        let client_data_hash = Sha256::digest(&client_data_bytes);
        let mut signed_payload = Vec::with_capacity(auth_data.len() + client_data_hash.len());
        signed_payload.extend_from_slice(&auth_data);
        signed_payload.extend_from_slice(&client_data_hash);

        let rng = SystemRandom::new();
        let key_pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &self.private_key_der, &rng)
                .map_err(|_| LibraryError::InvalidConfiguration("Prusa passkey"))?;
        let signature = key_pair
            .sign(&rng, &signed_payload)
            .map_err(|_| LibraryError::InvalidConfiguration("Prusa passkey"))?;

        let cred_id_b64 = BASE64URL_NOPAD.encode(&self.credential_id);
        Ok(json!({
            "id": cred_id_b64,
            "rawId": cred_id_b64,
            "type": "public-key",
            "authenticatorAttachment": "platform",
            "clientExtensionResults": {},
            "response": {
                "clientDataJSON": BASE64URL_NOPAD.encode(&client_data_bytes),
                "authenticatorData": BASE64URL_NOPAD.encode(&auth_data),
                "signature": BASE64URL_NOPAD.encode(signature.as_ref()),
                "userHandle": BASE64URL_NOPAD.encode(&self.user_handle),
            },
        }))
    }
}

/// An authenticated Printables OAuth session: short-lived Bearer access token
/// plus optional rotating refresh token.
#[derive(Clone)]
pub struct PrusaSession {
    pub token: Token,
    pub refresh_token: Option<Token>,
    pub expires_at_unix: Option<u64>,
}

impl PrusaSession {
    /// Wrap a manually configured Bearer token, reading its JWT expiry when
    /// present.
    pub fn from_token(token: Token) -> Self {
        let expires_at_unix = jwt_expiry(token.expose());
        Self {
            token,
            refresh_token: None,
            expires_at_unix,
        }
    }
}

impl fmt::Debug for PrusaSession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PrusaSession")
            .field("token", &self.token)
            .field("has_refresh_token", &self.refresh_token.is_some())
            .field("expires_at_unix", &self.expires_at_unix)
            .finish()
    }
}

#[derive(Deserialize)]
struct PasskeyOptions {
    challenge: String,
}

#[derive(Deserialize)]
struct PasskeyVerifyResponse {
    redirect: Option<String>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

#[derive(Deserialize)]
struct OAuthErrorResponse {
    #[serde(default)]
    error: Option<String>,
}

impl Client {
    /// Sign in to Prusa Account using a discoverable WebAuthn passkey and
    /// OAuth 2.0 PKCE, returning a fresh Printables Bearer token and refresh
    /// token.
    ///
    /// # Errors
    ///
    /// Returns an error if Prusa Account challenges the request, rejects the
    /// passkey, or returns an unexpected reply.
    pub async fn prusa_sign_in(
        &self,
        passkey: &PrusaPasskey,
    ) -> Result<PrusaSession, LibraryError> {
        let (verifier, challenge) = pkce_pair()?;
        let base = &self.endpoints.prusa_account;
        let origin = base.origin().ascii_serialization();
        let mut cookies = BTreeMap::new();

        let mut authorize_url = base
            .join("o/authorize/")
            .map_err(|_| LibraryError::InvalidConfiguration("Prusa account origin"))?;
        authorize_url
            .query_pairs_mut()
            .append_pair("client_id", OAUTH_CLIENT_ID)
            .append_pair("response_type", "code")
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("scope", OAUTH_SCOPE)
            .append_pair("redirect_uri", OAUTH_REDIRECT_URI)
            .append_pair("language", "en");

        // Follow redirects on the Prusa Account origin to reach the login page.
        let (login_url, login_exchange, submitted) = self
            .follow_prusa_redirects(authorize_url, &mut cookies)
            .await?;
        if login_exchange.challenged() {
            return Err(challenged(&login_exchange, &sent("", &submitted)));
        }
        if !login_exchange.status.is_success() {
            return Err(prusa_refusal(
                &login_exchange,
                &sent("", &submitted),
                "Prusa Account login page",
            ));
        }

        let login_html = String::from_utf8_lossy(&login_exchange.body);
        let csrf_token =
            extract_csrf_token(&login_html).ok_or_else(|| LibraryError::UnexpectedReply {
                site: SITE,
                detail: "Prusa Account login page did not include a CSRF token".into(),
            })?;
        let data_next = extract_data_next(&login_html).unwrap_or_else(|| {
            let mut fallback = String::from("/o/authorize/");
            if let Some(query) = authorize_url_query(&login_url) {
                fallback = query;
            }
            fallback
        });

        // Request a WebAuthn challenge.
        let options_url = base
            .join("login/passkey/options/")
            .map_err(|_| LibraryError::InvalidConfiguration("Prusa account origin"))?;
        let mut options_req = self
            .api_post(options_url, &json!({"mediation": "optional"}))
            .header("X-CSRFToken", csrf_token.as_str())
            .header(header::ORIGIN, origin.as_str())
            .header(header::REFERER, login_url.as_str());
        if let Some(cookie_header) = format_cookies(&cookies) {
            options_req = options_req.header(header::COOKIE, cookie_header);
        }
        let options_exchange = self.exchange(SITE, options_req).await?;
        let submitted = cookies.clone();
        collect_cookies(&options_exchange, &mut cookies);
        if options_exchange.challenged() {
            return Err(challenged(
                &options_exchange,
                &sent(&csrf_token, &submitted),
            ));
        }
        if !options_exchange.status.is_success() {
            return Err(prusa_refusal(
                &options_exchange,
                &sent(&csrf_token, &submitted),
                "Prusa Account passkey options",
            ));
        }
        let options: PasskeyOptions =
            serde_json::from_slice(&options_exchange.body).map_err(|_| {
                LibraryError::UnexpectedReply {
                    site: SITE,
                    detail: "Prusa Account passkey options returned an invalid JSON payload".into(),
                }
            })?;

        // Sign the WebAuthn assertion and submit it.
        let credential = passkey.sign_assertion(&options.challenge, &origin)?;
        let verify_url = base
            .join("login/passkey/verify/")
            .map_err(|_| LibraryError::InvalidConfiguration("Prusa account origin"))?;
        let verify_body = json!({
            "credential": credential,
            "next": data_next,
            "mediation": "optional",
        });
        let mut verify_req = self
            .api_post(verify_url, &verify_body)
            .header("X-CSRFToken", csrf_token.as_str())
            .header(header::ORIGIN, origin.as_str())
            .header(header::REFERER, login_url.as_str());
        if let Some(cookie_header) = format_cookies(&cookies) {
            verify_req = verify_req.header(header::COOKIE, cookie_header);
        }
        let verify_exchange = self.exchange(SITE, verify_req).await?;
        let submitted = cookies.clone();
        collect_cookies(&verify_exchange, &mut cookies);
        if verify_exchange.challenged() {
            return Err(challenged(&verify_exchange, &sent(&csrf_token, &submitted)));
        }
        if !verify_exchange.status.is_success() {
            return Err(sign_in_refusal(
                &verify_exchange,
                &sent(&csrf_token, &submitted),
                "Prusa Account rejected the configured passkey",
            ));
        }
        let verify_resp: PasskeyVerifyResponse = serde_json::from_slice(&verify_exchange.body)
            .map_err(|_| LibraryError::UnexpectedReply {
                site: SITE,
                detail: "Prusa Account passkey verification returned an invalid JSON payload"
                    .into(),
            })?;
        let redirect_target =
            verify_resp
                .redirect
                .ok_or_else(|| LibraryError::UnexpectedReply {
                    site: SITE,
                    detail: "Prusa Account passkey verification returned no redirect".into(),
                })?;
        let next_url = base
            .join(&redirect_target)
            .map_err(|_| LibraryError::UnexpectedReply {
                site: SITE,
                detail: "Prusa Account passkey verification returned an invalid redirect".into(),
            })?;

        // Follow the post-login OAuth authorize redirect to capture `prusaslicer://login?code=...`.
        let code = self.capture_oauth_code(next_url, &mut cookies).await?;

        // Exchange the authorization code for an access token and refresh token.
        let token_url = base
            .join("o/token/")
            .map_err(|_| LibraryError::InvalidConfiguration("Prusa account origin"))?;
        let form = [
            ("grant_type", "authorization_code"),
            ("client_id", OAUTH_CLIENT_ID),
            ("redirect_uri", OAUTH_REDIRECT_URI),
            ("code", code.as_str()),
            ("code_verifier", verifier.as_str()),
        ];
        let token_exchange = self
            .exchange(SITE, self.api_post_form(token_url, &form))
            .await?;
        parse_token_exchange(&token_exchange, &[code.as_str(), verifier.as_str()], None)
    }

    /// Renew a Printables Bearer access token using a Prusa Account OAuth
    /// refresh token.
    ///
    /// # Errors
    ///
    /// Returns [`LibraryError::Authentication`] if Prusa Account rejects the
    /// refresh token, or another [`LibraryError`] on transport/server failure.
    pub async fn prusa_refresh(&self, refresh_token: &Token) -> Result<PrusaSession, LibraryError> {
        let token_url = self
            .endpoints
            .prusa_account
            .join("o/token/")
            .map_err(|_| LibraryError::InvalidConfiguration("Prusa account origin"))?;
        let form = [
            ("grant_type", "refresh_token"),
            ("client_id", OAUTH_CLIENT_ID),
            ("refresh_token", refresh_token.expose()),
        ];
        let exchange = self
            .exchange(SITE, self.api_post_form(token_url, &form))
            .await?;
        parse_token_exchange(
            &exchange,
            &[refresh_token.expose()],
            Some(refresh_token.clone()),
        )
    }

    /// Returns the last answer with its address and the cookies sent for it.
    async fn follow_prusa_redirects(
        &self,
        mut url: Url,
        cookies: &mut BTreeMap<String, String>,
    ) -> Result<(Url, Exchange, BTreeMap<String, String>), LibraryError> {
        let allowed_origin = self.endpoints.prusa_account.origin();
        for _ in 0..=MAXIMUM_REDIRECTS {
            if url.origin() != allowed_origin {
                return Err(LibraryError::DisallowedHost { site: SITE });
            }
            let mut req = self.api_get(url.clone());
            if let Some(cookie_header) = format_cookies(cookies) {
                req = req.header(header::COOKIE, cookie_header);
            }
            let exchange = self.exchange(SITE, req).await?;
            let submitted = cookies.clone();
            collect_cookies(&exchange, cookies);
            if exchange.status.is_redirection() {
                let location = exchange
                    .headers
                    .get(header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .ok_or_else(|| LibraryError::UnexpectedReply {
                        site: SITE,
                        detail: format!(
                            "Prusa Account returned HTTP {} without a redirect location",
                            exchange.status
                        ),
                    })?;
                url = url
                    .join(location)
                    .map_err(|_| LibraryError::UnexpectedReply {
                        site: SITE,
                        detail: "Prusa Account returned an invalid redirect location".into(),
                    })?;
                continue;
            }
            return Ok((url, exchange, submitted));
        }
        Err(LibraryError::UnexpectedReply {
            site: SITE,
            detail: format!(
                "Prusa Account login exceeded the limit of {MAXIMUM_REDIRECTS} redirects"
            ),
        })
    }

    async fn capture_oauth_code(
        &self,
        mut url: Url,
        cookies: &mut BTreeMap<String, String>,
    ) -> Result<Zeroizing<String>, LibraryError> {
        let allowed_origin = self.endpoints.prusa_account.origin();
        for _ in 0..=MAXIMUM_REDIRECTS {
            if url.origin() != allowed_origin {
                return Err(LibraryError::DisallowedHost { site: SITE });
            }
            let mut req = self.api_get(url.clone());
            if let Some(cookie_header) = format_cookies(cookies) {
                req = req.header(header::COOKIE, cookie_header);
            }
            let exchange = self.exchange(SITE, req).await?;
            let submitted = cookies.clone();
            collect_cookies(&exchange, cookies);
            if exchange.challenged() {
                return Err(challenged(&exchange, &sent("", &submitted)));
            }
            if !exchange.status.is_redirection() {
                if exchange.status.is_server_error()
                    || exchange.status == StatusCode::TOO_MANY_REQUESTS
                {
                    return Err(prusa_refusal(
                        &exchange,
                        &sent("", &submitted),
                        "Prusa Account OAuth authorization",
                    ));
                }
                return Err(LibraryError::UnexpectedReply {
                    site: SITE,
                    detail: format!(
                        "Prusa Account OAuth authorization returned {} instead of a redirect",
                        exchange.answer(&sent("", &submitted))
                    ),
                });
            }
            let location = exchange
                .headers
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| LibraryError::UnexpectedReply {
                    site: SITE,
                    detail: "Prusa Account OAuth redirect had no location header".into(),
                })?;
            if location.starts_with(OAUTH_REDIRECT_URI) {
                let parsed = Url::parse(location).map_err(|_| LibraryError::UnexpectedReply {
                    site: SITE,
                    detail: "Prusa Account OAuth redirect URL was malformed".into(),
                })?;
                let parameter = |name: &str| {
                    parsed
                        .query_pairs()
                        .find(|(key, value)| key == name && !value.is_empty())
                        .map(|(_, value)| value.into_owned())
                };
                let Some(code) = parameter("code") else {
                    // A refusal comes back as OAuth error parameters.
                    let refusal: Vec<String> = ["error", "error_description"]
                        .into_iter()
                        .filter_map(parameter)
                        .collect();
                    let status = exchange.status;
                    return Err(
                        match first_reason([refusal.join(": ").as_str()], &sent("", &submitted)) {
                            Some(reason) => LibraryError::SignInRejected {
                                site: SITE,
                                reason: format!(
                                    "Prusa Account refused the authorization (HTTP {status}: {reason})"
                                ),
                            },
                            None => LibraryError::UnexpectedReply {
                                site: SITE,
                                detail: format!(
                                    "Prusa Account OAuth redirect (HTTP {status}) did not include an authorization code"
                                ),
                            },
                        },
                    );
                };
                return Ok(Zeroizing::new(code));
            }
            url = url
                .join(location)
                .map_err(|_| LibraryError::UnexpectedReply {
                    site: SITE,
                    detail: "Prusa Account OAuth returned an invalid redirect location".into(),
                })?;
        }
        Err(LibraryError::UnexpectedReply {
            site: SITE,
            detail: format!(
                "Prusa Account OAuth exceeded the limit of {MAXIMUM_REDIRECTS} redirects"
            ),
        })
    }
}

fn parse_token_exchange(
    exchange: &Exchange,
    secrets: &[&str],
    fallback_refresh: Option<Token>,
) -> Result<PrusaSession, LibraryError> {
    if exchange.challenged() {
        return Err(challenged(exchange, secrets));
    }
    if !exchange.status.is_success() {
        let oauth_error = serde_json::from_slice::<OAuthErrorResponse>(&exchange.body)
            .ok()
            .and_then(|err| err.error);
        if fallback_refresh.is_some() {
            let is_rejected_grant = match oauth_error.as_deref() {
                Some("invalid_grant" | "invalid_token") => true,
                Some(_) => false,
                None => exchange.status == StatusCode::UNAUTHORIZED,
            };
            if is_rejected_grant {
                return Err(LibraryError::Authentication {
                    site: SITE,
                    said: Some(exchange.answer(secrets)),
                });
            }
        }
        return Err(sign_in_refusal(
            exchange,
            secrets,
            "Prusa Account token exchange failed",
        ));
    }
    let parsed: TokenResponse =
        serde_json::from_slice(&exchange.body).map_err(|_| LibraryError::UnexpectedReply {
            site: SITE,
            detail: "Prusa Account token endpoint returned an invalid JSON payload".into(),
        })?;
    let token = Token::new(parsed.access_token).map_err(|_| LibraryError::UnexpectedReply {
        site: SITE,
        detail: "Prusa Account returned an unusable access token".into(),
    })?;
    let refresh_token = match parsed.refresh_token {
        Some(value) if !value.is_empty() => {
            Some(
                Token::new(value).map_err(|_| LibraryError::UnexpectedReply {
                    site: SITE,
                    detail: "Prusa Account returned an unusable refresh token".into(),
                })?,
            )
        }
        _ => fallback_refresh,
    };
    let expires_at_unix = parsed
        .expires_in
        .map(|seconds| unix_seconds().saturating_add(seconds))
        .or_else(|| jwt_expiry(token.expose()));
    Ok(PrusaSession {
        token,
        refresh_token,
        expires_at_unix,
    })
}

/// The secrets a sign-in step sent: its form token and its session cookies.
/// Short cookies hold preferences such as the language.
fn sent<'a>(csrf_token: &'a str, cookies: &'a BTreeMap<String, String>) -> Vec<&'a str> {
    cookies
        .values()
        .map(|value| value.trim_matches('"'))
        .filter(|value| value.len() >= 8)
        .chain((!csrf_token.is_empty()).then_some(csrf_token))
        .collect()
}

fn challenged(exchange: &Exchange, secrets: &[&str]) -> LibraryError {
    LibraryError::Challenged {
        site: SITE,
        said: Some(exchange.answer(secrets)),
    }
}

/// A refusal that says nothing about the account: an outage or a rate limit.
fn temporary_refusal(exchange: &Exchange, secrets: &[&str]) -> Option<LibraryError> {
    let answer = || exchange.answer(secrets);
    if exchange.status.is_server_error() {
        return Some(LibraryError::Unavailable {
            site: SITE,
            reason: format!("sign-in returned {}", answer()),
        });
    }
    (exchange.status == StatusCode::TOO_MANY_REQUESTS).then(|| LibraryError::RateLimited {
        site: SITE,
        said: Some(answer()),
    })
}

fn prusa_refusal(exchange: &Exchange, secrets: &[&str], operation: &str) -> LibraryError {
    temporary_refusal(exchange, secrets).unwrap_or_else(|| LibraryError::UnexpectedReply {
        site: SITE,
        detail: format!("{operation} returned {}", exchange.answer(secrets)),
    })
}

/// A refused sign-in step, with the site's own message unless it repeats one
/// of the `secrets` sent in that step.
fn sign_in_refusal(exchange: &Exchange, secrets: &[&str], summary: &str) -> LibraryError {
    temporary_refusal(exchange, secrets).unwrap_or_else(|| LibraryError::SignInRejected {
        site: SITE,
        reason: format!("{summary} ({})", exchange.answer(secrets)),
    })
}

fn pkce_pair() -> Result<(Zeroizing<String>, String), LibraryError> {
    let mut bytes = Zeroizing::new([0u8; 48]);
    SystemRandom::new()
        .fill(&mut *bytes)
        .map_err(|_| LibraryError::InvalidConfiguration("random generator"))?;
    let verifier = Zeroizing::new(BASE64URL_NOPAD.encode(&*bytes));
    let challenge = BASE64URL_NOPAD.encode(&Sha256::digest(verifier.as_bytes()));
    Ok((verifier, challenge))
}

fn parse_raw_list(trimmed: &str) -> Option<Vec<RawPasskey>> {
    let parse_value = |value: serde_json::Value| -> Option<Vec<RawPasskey>> {
        let items = match value {
            serde_json::Value::Array(items) => items,
            serde_json::Value::Object(mut map) => match map.remove("fido2Credentials") {
                Some(serde_json::Value::Array(items)) => items,
                Some(_) => return None,
                None => vec![serde_json::Value::Object(map)],
            },
            _ => return None,
        };
        let parsed: Vec<RawPasskey> = items
            .into_iter()
            .filter_map(|item| serde_json::from_value::<RawPasskey>(item).ok())
            .collect();
        (!parsed.is_empty()).then_some(parsed)
    };
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed)
        && let Some(list) = parse_value(value)
    {
        return Some(list);
    }
    // Accept a pasted JSON fragment such as `"fido2Credentials": [ ... ]`.
    let stripped = trimmed.trim_end_matches(',');
    for wrapped in [format!("{{{stripped}}}"), format!("{{{stripped}]}}")] {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&wrapped)
            && let Some(list) = parse_value(value)
        {
            return Some(list);
        }
    }
    None
}

fn decode_credential_id(raw: &str) -> Option<Vec<u8>> {
    let trimmed = raw.trim();
    if let Ok(parsed) = Uuid::parse_str(trimmed) {
        return Some(parsed.as_bytes().to_vec());
    }
    decode_base64_any(trimmed)
}

fn decode_base64_any(raw: &str) -> Option<Vec<u8>> {
    let normalized: String = raw
        .chars()
        .filter(|character| !character.is_whitespace())
        .map(|character| match character {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    let trimmed = normalized.trim_end_matches('=');
    let pad = (4 - (trimmed.len() % 4)) % 4;
    let mut padded = String::with_capacity(trimmed.len() + pad);
    padded.push_str(trimmed);
    for _ in 0..pad {
        padded.push('=');
    }
    BASE64.decode(padded.as_bytes()).ok()
}

fn extract_csrf_token(html: &str) -> Option<String> {
    let marker = "name=\"csrfmiddlewaretoken\"";
    let alt_marker = "name='csrfmiddlewaretoken'";
    let pos = html.find(marker).or_else(|| html.find(alt_marker))?;
    let end = html.floor_char_boundary(html.len().min(pos + 256));
    extract_html_attr(&html[pos..end], "value")
}

fn extract_data_next(html: &str) -> Option<String> {
    let pos = html
        .find("js-passkey-login-btn")
        .or_else(|| html.find("data-next="))?;
    let end = html.floor_char_boundary(html.len().min(pos + 512));
    let raw = extract_html_attr(&html[pos..end], "data-next")?;
    (!raw.is_empty()).then(|| raw.replace("&amp;", "&"))
}

fn extract_html_attr(slice: &str, name: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let needle = format!("{name}={quote}");
        if let Some(start) = slice.find(&needle) {
            let value_start = start + needle.len();
            if let Some(end) = slice[value_start..].find(quote) {
                return Some(slice[value_start..value_start + end].to_owned());
            }
        }
    }
    None
}

fn authorize_url_query(login_url: &Url) -> Option<String> {
    login_url
        .query_pairs()
        .find_map(|(key, value)| (key == "next" && !value.is_empty()).then(|| value.into_owned()))
}

fn collect_cookies(exchange: &Exchange, jar: &mut BTreeMap<String, String>) {
    for header_value in exchange.headers.get_all(header::SET_COOKIE) {
        let Ok(text) = header_value.to_str() else {
            continue;
        };
        let Some((name, value)) = text
            .split(';')
            .next()
            .and_then(|pair| pair.trim().split_once('='))
        else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        if value.is_empty() {
            jar.remove(name);
        } else {
            jar.insert(name.to_owned(), value.to_owned());
        }
    }
}

fn format_cookies(jar: &BTreeMap<String, String>) -> Option<String> {
    if jar.is_empty() {
        return None;
    }
    let pairs: Vec<String> = jar
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    Some(pairs.join("; "))
}

fn jwt_expiry(token: &str) -> Option<u64> {
    let payload = token.split('.').nth(1)?;
    let decoded = decode_base64_any(payload)?;
    let claims: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    let exp = claims.get("exp")?;
    exp.as_u64().or_else(|| {
        exp.as_f64()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| v as u64)
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

#[cfg(test)]
mod tests {
    use ring::signature::{ECDSA_P256_SHA256_ASN1, EcdsaKeyPair, KeyPair, UnparsedPublicKey};

    use super::*;

    fn test_pkcs8_and_pubkey() -> (Vec<u8>, Vec<u8>) {
        let rng = SystemRandom::new();
        let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        let kp =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, doc.as_ref(), &rng).unwrap();
        (doc.as_ref().to_vec(), kp.public_key().as_ref().to_vec())
    }

    #[test]
    fn parses_bitwarden_passkey_formats_and_redacts_debug() {
        let (pkcs8, pubkey) = test_pkcs8_and_pubkey();
        let key_b64 = BASE64URL_NOPAD.encode(&pkcs8);
        let cred_uuid = "11223344-5566-7788-99aa-bbccddeeff00";
        let user_handle = BASE64URL_NOPAD.encode(b"user-handle-bytes");

        let fragment = format!(
            r#""fido2Credentials": [
              {{
                "credentialId": "{cred_uuid}",
                "keyType": "public-key",
                "keyAlgorithm": "ECDSA",
                "keyCurve": "P-256",
                "keyValue": "{key_b64}",
                "rpId": "account.prusa3d.com",
                "userHandle": "{user_handle}",
                "counter": "0"
              }}
            ]"#
        );
        let passkey = PrusaPasskey::parse(&fragment).expect("fragment should parse");
        assert!(!format!("{passkey:?}").contains(&key_b64));
        assert!(!format!("{passkey:?}").contains(cred_uuid));

        // Verify the generated WebAuthn signature with the corresponding public key.
        let assertion = passkey
            .sign_assertion("test-challenge-123", "https://account.prusa3d.com")
            .expect("sign assertion");
        let response = &assertion["response"];
        let client_data = decode_base64_any(response["clientDataJSON"].as_str().unwrap()).unwrap();
        let auth_data = decode_base64_any(response["authenticatorData"].as_str().unwrap()).unwrap();
        let sig = decode_base64_any(response["signature"].as_str().unwrap()).unwrap();

        let mut payload = auth_data;
        payload.extend_from_slice(&Sha256::digest(&client_data));
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, &pubkey)
            .verify(&payload, &sig)
            .expect("WebAuthn P-256 signature must verify");
    }

    #[test]
    fn rejects_wrong_rp_id_or_bad_key() {
        let (pkcs8, _) = test_pkcs8_and_pubkey();
        let key_b64 = BASE64URL_NOPAD.encode(&pkcs8);
        let wrong_rp = json!({
            "credentialId": "11223344-5566-7788-99aa-bbccddeeff00",
            "keyValue": key_b64,
            "userHandle": "dXNlcg",
            "rpId": "example.com"
        })
        .to_string();
        assert!(matches!(
            PrusaPasskey::parse(&wrong_rp),
            Err(LibraryError::InvalidConfiguration(_))
        ));

        let bad_key = json!({
            "credentialId": "11223344-5566-7788-99aa-bbccddeeff00",
            "keyValue": "bm90LWEta2V5",
            "userHandle": "dXNlcg",
            "rpId": "account.prusa3d.com"
        })
        .to_string();
        assert!(matches!(
            PrusaPasskey::parse(&bad_key),
            Err(LibraryError::InvalidConfiguration(_))
        ));
    }

    #[test]
    fn skips_unsupported_or_non_discoverable_entries_and_handles_multibyte_html() {
        let (pkcs8, _) = test_pkcs8_and_pubkey();
        let key_b64 = BASE64URL_NOPAD.encode(&pkcs8);
        let multi = json!({
            "fido2Credentials": [
                {
                    "credentialId": "11223344-5566-7788-99aa-bbccddeeff00",
                    "keyValue": "bm90LXZhbGlk",
                    "userHandle": null,
                    "rpId": "other.example"
                },
                {
                    "credentialId": "11223344-5566-7788-99aa-bbccddeeff01",
                    "keyAlgorithm": "RSA",
                    "keyValue": "bm90LXZhbGlk",
                    "userHandle": "dXNlcg",
                    "rpId": "account.prusa3d.com"
                },
                {
                    "credentialId": "11223344-5566-7788-99aa-bbccddeeff02",
                    "keyAlgorithm": "ECDSA",
                    "keyCurve": "P-256",
                    "keyValue": key_b64,
                    "userHandle": "dXNlcg",
                    "rpId": "account.prusa3d.com",
                    "discoverable": "false"
                },
                {
                    "credentialId": "11223344-5566-7788-99aa-bbccddeeff03",
                    "keyAlgorithm": "ECDSA",
                    "keyCurve": "P-256",
                    "keyValue": key_b64,
                    "userHandle": "dXNlcg",
                    "rpId": "account.prusa3d.com",
                    "discoverable": "true"
                }
            ]
        })
        .to_string();
        let passkey = PrusaPasskey::parse(&multi).expect("should select fourth valid entry");
        assert_eq!(
            passkey.fingerprint(),
            sha256_hex(
                Uuid::parse_str("11223344-5566-7788-99aa-bbccddeeff03")
                    .unwrap()
                    .as_bytes()
            )
        );

        // Place a 4-byte UTF-8 character across the exact 256-byte and 512-byte cutoffs
        // measured from each search marker.
        let prefix_csrf = r#"name="csrfmiddlewaretoken" value="tok123">"#;
        let pad_csrf = "a".repeat(254 - prefix_csrf.len()) + "😀tail";
        let html_csrf = format!("<input {prefix_csrf}{pad_csrf}");
        assert_eq!(extract_csrf_token(&html_csrf).as_deref(), Some("tok123"));

        let prefix_next = r#"js-passkey-login-btn" data-next="/o/authorize/?a=1&amp;b=2">"#;
        let pad_next = "b".repeat(510 - prefix_next.len()) + "😀tail";
        let html_next = format!(r#"<button id="{prefix_next}{pad_next}</button>"#);
        assert_eq!(
            extract_data_next(&html_next).as_deref(),
            Some("/o/authorize/?a=1&b=2")
        );
    }
}
