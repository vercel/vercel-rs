use std::collections::BTreeMap;
use std::fmt;
use std::future::IntoFuture;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::retry::{self, RetryDecision};
use crate::token::BoxFuture;
use crate::{ApiError, Context, Error, Result, RetryPolicy, Token};
use http::StatusCode;
use secrecy::zeroize::Zeroizing;
use serde::Deserialize;
use serde::de::Error as _;

use super::cache::Key;

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// Exchanges an OIDC token, by default the context's, for one with another
/// audience. Created by [`OidcClient::exchange`](super::OidcClient::exchange);
/// set options, then `.await` it.
#[must_use = "requests do nothing until awaited"]
pub struct ExchangeRequest {
    context: Context,
    /// Overrides the context's issuer.
    token_url: Option<Arc<str>>,
    audience: String,
    token: Option<Token>,
    jti: Option<String>,
    skip_cache: bool,
}

impl fmt::Debug for ExchangeRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExchangeRequest")
            .field("audience", &self.audience)
            .field("token", &self.token)
            .field("jti", &self.jti)
            .field("skip_cache", &self.skip_cache)
            .finish_non_exhaustive()
    }
}

impl ExchangeRequest {
    pub(crate) fn new(context: Context, token_url: Option<Arc<str>>, audience: String) -> Self {
        Self {
            context,
            token_url,
            audience,
            token: None,
            jti: None,
            skip_cache: false,
        }
    }

    /// Exchanges this token instead of looking up the context's.
    pub fn token(mut self, token: impl Into<Token>) -> Self {
        self.token = Some(token.into());
        self
    }

    /// The `jti` claim to set on the exchanged token.
    pub fn jti(mut self, jti: impl Into<String>) -> Self {
        self.jti = Some(jti.into());
        self
    }

    /// Exchanges again even if a token exchanged earlier for the same inputs
    /// is still valid; the new one replaces it.
    pub fn skip_cache(mut self) -> Self {
        self.skip_cache = true;
        self
    }

    /// Exchanges the token, looking up the context's unless one was given.
    /// Fails with [`Error::MissingCredentials`] when there is none; a failed
    /// exchange keeps the issuer's status ([`Error::Api`]), or is
    /// [`Error::CredentialsUnavailable`] when it failed transiently; a
    /// response without a token is [`Error::Decode`]; a pool that cannot be
    /// built is that error. The future owns everything it uses, so it is
    /// `Send + 'static`.
    pub fn send(self) -> impl Future<Output = Result<Token>> + Send + 'static {
        self.run()
    }

    // @lat: [[oidc#Token Exchange]]
    async fn run(self) -> Result<Token> {
        let http = &self.context.http_client()?;
        let user_agent = &crate::http::user_agent("oidc", env!("CARGO_PKG_VERSION"));
        let (context, given, audience, jti) = (
            &self.context,
            &self.token,
            &self.audience,
            self.jti.as_deref(),
        );
        let token_url = self
            .token_url
            .as_ref()
            .unwrap_or_else(|| context.oidc_token_url());
        let (cache, skip_cache) = (context.oidc_cache(), self.skip_cache);
        RetryPolicy::default()
            .run(
                move |_attempt| async move {
                    let looked_up;
                    let token = match given {
                        Some(token) => token,
                        None => {
                            looked_up = context.oidc_token().await.map_err(Failure::Stop)?;
                            &looked_up
                        }
                    };
                    let key = Key::new(token_url, token, audience, jti);
                    if !skip_cache && let Some(exchanged) = cache.get(&key, SystemTime::now()) {
                        return Ok(exchanged);
                    }
                    let mut body =
                        BTreeMap::from([("token", token.expose()), ("aud", audience.as_str())]);
                    if let Some(jti) = jti {
                        body.insert("jti", jti);
                    }
                    let request = http
                        .post(&**token_url)
                        .header(http::header::CONTENT_TYPE, "application/json")
                        .header(http::header::ACCEPT, "application/json")
                        .header(http::header::USER_AGENT, user_agent)
                        .timeout(TIMEOUT)
                        .body(serde_json::to_vec(&body).unwrap_or_default());
                    let (exchanged, expiry) = exchange_once(request).await?;
                    let now = SystemTime::now();
                    if let Some(expires_at) = expiry.filter(|at| *at > now) {
                        cache.insert(key, &exchanged, expires_at, now);
                    }
                    Ok(exchanged)
                },
                Failure::decision,
            )
            .await
            .map_err(Failure::into_error)
    }
}

impl IntoFuture for ExchangeRequest {
    type Output = Result<Token>;
    type IntoFuture = BoxFuture<'static, Result<Token>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}

#[derive(Deserialize)]
struct ExchangeResponse {
    token: String,
    /// The exchanged token's `exp`, in Unix seconds.
    #[serde(default)]
    expiry: serde_json::Value,
}

enum Failure {
    Retry(Error),
    RetryAfter(Error, Duration),
    Stop(Error),
}

impl Failure {
    fn decision(&self) -> RetryDecision {
        match self {
            Self::Retry(_) => RetryDecision::Retry,
            Self::RetryAfter(_, delay) => RetryDecision::RetryAfter(*delay),
            Self::Stop(_) => RetryDecision::Stop,
        }
    }

    /// Transient failures that outlast the retries are
    /// `CredentialsUnavailable`; others keep their status.
    fn into_error(self) -> Error {
        match self {
            Self::Retry(err) | Self::RetryAfter(err, _) => Error::credentials_unavailable(err),
            Self::Stop(err) => err,
        }
    }
}

async fn exchange_once(
    request: reqwest::RequestBuilder,
) -> Result<(Token, Option<SystemTime>), Failure> {
    let transport = |err: reqwest::Error| match retry::is_transient(&err) {
        true => Failure::Retry(Error::Http(err)),
        false => Failure::Stop(Error::Http(err)),
    };
    let mut response = request.send().await.map_err(transport)?;
    let status = response.status();
    let mut body = Zeroizing::new(Vec::new());
    let complete = crate::http::read_capped(&mut response, MAX_RESPONSE_BYTES, &mut body)
        .await
        .map_err(transport)?;
    if status.is_success() {
        let decode = |err| Failure::Stop(Error::Decode(err));
        if !complete {
            return Err(decode(serde_json::Error::custom(
                "the OIDC token exchange response is too large",
            )));
        }
        let ExchangeResponse { token, expiry } = serde_json::from_slice(&body).map_err(decode)?;
        if token.is_empty() {
            return Err(decode(serde_json::Error::custom(
                "the OIDC token exchange response has an empty token",
            )));
        }
        let expiry = expiry
            .as_f64()
            .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
            .and_then(|secs| UNIX_EPOCH.checked_add(secs));
        return Ok((Token::from(token), expiry));
    }
    let headers = response.headers();
    let err = Error::from(ApiError::from_parts(status, headers, &body));
    Err(match status {
        StatusCode::TOO_MANY_REQUESTS => match retry::retry_after(headers) {
            Some(delay) => Failure::RetryAfter(err, delay),
            None => Failure::Retry(err),
        },
        status if status.is_server_error() => Failure::Retry(err),
        _ => Failure::Stop(err),
    })
}
