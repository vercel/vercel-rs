//! Resolving the deployment's own OIDC token.

use std::future::IntoFuture;
use std::path::Path;
use std::time::Duration;

use http::HeaderMap;
use secrecy::zeroize::Zeroizing;
use vercel_context::{RequestContext, header};
use vercel_core::Token;
use vercel_core::token::BoxFuture;

use crate::client::OidcClient;
use crate::{Error, Result, jwt, refresh};

const MISSING_HEADER: &str = "The 'x-vercel-oidc-token' header is missing from the request. \
     Do you have the OIDC option enabled in the Vercel project settings?";

/// Resolves the deployment's OIDC token. Created by [`OidcClient::token`].
///
/// Sources, first match wins:
///
/// 1. The `x-vercel-oidc-token` header of the request: from
///    [`headers`](Self::headers), else the current
///    [`RequestContext`].
/// 2. The file named by `VERCEL_OIDC_TOKEN_FILE`, read on every call (its
///    content rotates). An unreadable or empty file is an error.
/// 3. `VERCEL_OIDC_TOKEN`, or the token refreshed by an earlier call.
///
/// If none is found, or the token expires within the
/// [expiration buffer](Self::expiration_buffer), a fresh one is requested for
/// the linked project with the Vercel CLI's login, as in local development
/// after `vercel link`. With an [`audience`](Self::audience), the token is then
/// exchanged.
///
/// Do not cache the result: production tokens rotate.
///
/// ```no_run
/// # async fn run(oidc: vercel_oidc::OidcClient, headers: http::HeaderMap) -> vercel_oidc::Result<()> {
/// let token = oidc.token().headers(&headers).audience("https://api.example.com").await?;
/// # drop(token); Ok(()) }
/// ```
#[derive(Debug)]
#[must_use = "requests do nothing until sent"]
pub struct TokenRequest {
    client: OidcClient,
    /// `Some` once headers were given: `Some(None)` means "no header token,
    /// and do not consult the request context".
    header: Option<Option<Token>>,
    project: Option<String>,
    team: Option<String>,
    expiration_buffer: Option<Duration>,
    audience: Option<String>,
    jti: Option<String>,
    skip_cache: bool,
}

impl TokenRequest {
    pub(crate) fn new(client: OidcClient) -> Self {
        Self {
            client,
            header: None,
            project: None,
            team: None,
            expiration_buffer: None,
            audience: None,
            jti: None,
            skip_cache: false,
        }
    }

    /// Reads the token from these request headers instead of the current
    /// [`RequestContext`].
    pub fn headers(mut self, headers: &HeaderMap) -> Self {
        self.header = Some(header_token(headers));
        self
    }

    /// Project id or slug for the development refresh, overriding the
    /// client's and `.vercel/project.json`.
    pub fn project(mut self, project: impl Into<String>) -> Self {
        self.project = Some(project.into());
        self
    }

    /// Team id or slug for the development refresh, overriding the client's
    /// and `.vercel/project.json`.
    pub fn team(mut self, team: impl Into<String>) -> Self {
        self.team = Some(team.into());
        self
    }

    /// Treats a token expiring within `buffer` as expired, overriding the
    /// client's.
    pub fn expiration_buffer(mut self, buffer: Duration) -> Self {
        self.expiration_buffer = Some(buffer);
        self
    }

    /// Exchanges the token for one whose `aud` is `audience`; see
    /// [`OidcClient::exchange`].
    pub fn audience(mut self, audience: impl Into<String>) -> Self {
        self.audience = Some(audience.into());
        self
    }

    /// The `jti` to set on the exchanged token. Only used with an
    /// [`audience`](Self::audience).
    pub fn jti(mut self, jti: impl Into<String>) -> Self {
        self.jti = Some(jti.into());
        self
    }

    /// Bypasses the exchange cache. Only used with an
    /// [`audience`](Self::audience).
    pub fn skip_cache(mut self, skip: bool) -> Self {
        self.skip_cache = skip;
        self
    }

    // @lat: [[oidc#Token Sources]]
    /// Resolves the token.
    ///
    /// The request context is read when the future first runs, so await it
    /// inside the [`RequestContext::scope`].
    pub async fn send(self) -> Result<Token> {
        let header = self.header.unwrap_or_else(|| {
            RequestContext::current().and_then(|context| header_token(context.headers()))
        });
        let client = self.client;
        let inner = &client.inner;
        let buffer = self.expiration_buffer.unwrap_or(inner.expiration_buffer);

        let (token, lookup_error) = match header {
            Some(token) => (Some(token), None),
            None => match ambient(&client).await? {
                Some(token) => (Some(token), None),
                None => (None, Some(MISSING_HEADER)),
            },
        };

        let usable = match &token {
            Some(token) => !jwt::is_expired(token.expose(), buffer)?,
            None => false,
        };
        let token = match token {
            Some(token) if usable => token,
            _ => {
                let project = self.project.or_else(|| inner.project.clone());
                let team = self.team.or_else(|| inner.team.clone());
                match refresh::refresh(&client, project, team, buffer).await {
                    Ok(token) => token,
                    Err(err) => {
                        return Err(match lookup_error {
                            Some(lookup) => Error::NoToken(format!("{lookup}\n{err}").into()),
                            None => err,
                        });
                    }
                }
            }
        };

        match self.audience {
            Some(audience) => {
                client
                    .exchange(token, audience)
                    .jti_opt(self.jti)
                    .skip_cache(self.skip_cache)
                    .send()
                    .await
            }
            None => Ok(token),
        }
    }
}

impl IntoFuture for TokenRequest {
    type Output = Result<Token>;
    type IntoFuture = BoxFuture<'static, Result<Token>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}

/// The token from request headers, without refreshing or verifying it: the
/// `x-vercel-oidc-token` header, else `VERCEL_OIDC_TOKEN` from `env`.
///
/// Useful in synchronous code. [`OidcClient::token`] also reads the token
/// file and refreshes expired tokens in development.
pub fn ambient_token(headers: &HeaderMap, env: &vercel_context::Env) -> Result<Token> {
    header_token(headers)
        .or_else(|| env.oidc_token().cloned())
        .ok_or_else(|| Error::NoToken(MISSING_HEADER.into()))
}

/// The non-empty `x-vercel-oidc-token` header.
fn header_token(headers: &HeaderMap) -> Option<Token> {
    headers
        .get(header::OIDC_TOKEN)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(Token::from)
}

/// Sources after the request header: the token file, then the refreshed or
/// configured token.
async fn ambient(client: &OidcClient) -> Result<Option<Token>> {
    let inner = &client.inner;
    if let Some(path) = inner.env.oidc_token_file() {
        return read_token_file(path).await.map(Some);
    }
    if let Some(token) = inner.refreshed.get() {
        return Ok(Some(token));
    }
    Ok(inner.env.oidc_token().cloned())
}

/// Reads and trims a token file; empty files are an error.
async fn read_token_file(path: &Path) -> Result<Token> {
    let bytes = Zeroizing::new(
        tokio::fs::read(path)
            .await
            .map_err(|source| Error::TokenFile {
                path: path.to_owned(),
                source,
            })?,
    );
    let text = std::str::from_utf8(&bytes).map_err(|_| Error::TokenFile {
        path: path.to_owned(),
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, "not UTF-8"),
    })?;
    let token = text.trim();
    if token.is_empty() {
        return Err(Error::EmptyTokenFile(path.to_owned()));
    }
    Ok(Token::from(token))
}
