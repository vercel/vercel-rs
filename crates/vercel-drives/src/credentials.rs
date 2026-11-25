//! Drive credentials: what a request authenticates with, and where they come
//! from.
//!
//! Every Drive belongs to one project, so a request needs a token and the
//! team and project it is for. A client asks its
//! [`DriveCredentialsProvider`] for [`DriveCredentials`] once per operation,
//! passing its context (a request's context, for a client from
//! [`DriveClient::with_context`](crate::DriveClient::with_context)). Without
//! one, clients use [`DefaultCredentials`]:
//!
//! 1. the context's Vercel OIDC token
//!    ([`Context::oidc_token`](vercel_core::Context::oidc_token)), for
//!    `VERCEL_PROJECT_ID` and `VERCEL_TEAM_ID` when both are set, else for
//!    the token's own `project_id` and `owner_id` claims;
//! 2. else `VERCEL_TOKEN`, `VERCEL_PROJECT_ID` and `VERCEL_TEAM_ID`.
//!
//! ```no_run
//! # async fn run(ctx: vercel_drives::vercel_core::Context) -> vercel_drives::Result<()> {
//! use vercel_drives::DriveClient;
//! use vercel_drives::credentials::{self, DriveCredentials};
//!
//! // Fixed credentials.
//! let fixed = DriveClient::builder(&ctx)
//!     .credentials(DriveCredentials::new("a Vercel token", "team_123", "prj_123"))
//!     .build()?;
//!
//! // Credentials fetched for every operation, e.g. from a secret store.
//! let fetched = DriveClient::builder(&ctx)
//!     .credentials(credentials::from_fn(|_ctx| async {
//!         let token = String::from("a Vercel token"); // fetch it here
//!         Ok(DriveCredentials::new(token, "team_123", "prj_123"))
//!     }))
//!     .build()?;
//! # drop((fixed, fetched)); Ok(()) }
//! ```

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use secrecy::zeroize::Zeroizing;
use serde_json::Value;
use vercel_core::token::BoxFuture;
use vercel_core::{Context, Token};

use crate::Result;

/// The token variable used when there is no OIDC token.
pub const TOKEN_ENV_VAR: &str = "VERCEL_TOKEN";
/// The project a request is for, when not taken from the OIDC token.
pub const PROJECT_ID_ENV_VAR: &str = "VERCEL_PROJECT_ID";
/// The team a request is for, when not taken from the OIDC token.
pub const TEAM_ID_ENV_VAR: &str = "VERCEL_TEAM_ID";

const MISSING: &str = "no Drive credentials found: for local development run `vercel link` and \
    `vercel env pull`; otherwise set `VERCEL_TOKEN`, `VERCEL_PROJECT_ID` and `VERCEL_TEAM_ID`, \
    or pass credentials with `DriveClient::builder(&ctx).credentials(..)`";

/// What one operation authenticates with: a bearer token, and the team and
/// project its Drives belong to.
///
/// Cheap to clone. `Debug` never prints the token.
#[derive(Clone)]
pub struct DriveCredentials {
    token: Token,
    team_id: String,
    project_id: String,
}

impl fmt::Debug for DriveCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DriveCredentials")
            .field("token", &self.token)
            .field("team_id", &self.team_id)
            .field("project_id", &self.project_id)
            .finish()
    }
}

impl DriveCredentials {
    /// A token (a Vercel OIDC token or access token) for `project_id` in
    /// `team_id`.
    pub fn new(
        token: impl Into<Token>,
        team_id: impl Into<String>,
        project_id: impl Into<String>,
    ) -> Self {
        Self {
            token: token.into(),
            team_id: team_id.into(),
            project_id: project_id.into(),
        }
    }

    /// The bearer token.
    pub fn token(&self) -> &Token {
        &self.token
    }

    /// The team (`teamId`) requests are made for.
    pub fn team_id(&self) -> &str {
        &self.team_id
    }

    /// The project (`projectId`) the Drives belong to.
    pub fn project_id(&self) -> &str {
        &self.project_id
    }
}

/// Supplies [`DriveCredentials`] for every operation, so short-lived
/// credentials can be refreshed transparently.
///
/// `context` is the client's: the app's, or a request's for a client from
/// [`DriveClient::with_context`](crate::DriveClient::with_context). The
/// returned future is `'static`: clone what it needs out of `context`.
pub trait DriveCredentialsProvider: Send + Sync + 'static {
    /// The credentials for the next operation.
    fn credentials(&self, context: &Context) -> BoxFuture<'static, Result<DriveCredentials>>;
}

/// Fixed credentials.
impl DriveCredentialsProvider for DriveCredentials {
    fn credentials(&self, _context: &Context) -> BoxFuture<'static, Result<DriveCredentials>> {
        let credentials = self.clone();
        Box::pin(async move { Ok(credentials) })
    }
}

impl<T: DriveCredentialsProvider + ?Sized> DriveCredentialsProvider for Arc<T> {
    fn credentials(&self, context: &Context) -> BoxFuture<'static, Result<DriveCredentials>> {
        (**self).credentials(context)
    }
}

/// A provider from an async closure, called with the client's context.
///
/// ```
/// use vercel_drives::credentials::{self, DriveCredentials};
///
/// let provider = credentials::from_fn(|_ctx| async {
///     Ok(DriveCredentials::new("token", "team_123", "prj_123"))
/// });
/// # drop(provider);
/// ```
pub fn from_fn<F, Fut>(f: F) -> FnCredentials<F>
where
    F: Fn(&Context) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<DriveCredentials>> + Send + 'static,
{
    FnCredentials(f)
}

/// A [`DriveCredentialsProvider`] made by [`from_fn`].
pub struct FnCredentials<F>(F);

impl<F> fmt::Debug for FnCredentials<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FnCredentials")
    }
}

impl<F, Fut> DriveCredentialsProvider for FnCredentials<F>
where
    F: Fn(&Context) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<DriveCredentials>> + Send + 'static,
{
    fn credentials(&self, context: &Context) -> BoxFuture<'static, Result<DriveCredentials>> {
        Box::pin((self.0)(context))
    }
}

// @lat: [[drives#Authentication]]
/// The credentials a client uses unless given others, read from the
/// context for every operation; see the [module docs](self) for the order.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultCredentials;

impl DriveCredentialsProvider for DefaultCredentials {
    fn credentials(&self, context: &Context) -> BoxFuture<'static, Result<DriveCredentials>> {
        let context = context.clone();
        Box::pin(async move { default_credentials(&context).await })
    }
}

async fn default_credentials(context: &Context) -> Result<DriveCredentials> {
    let env = context.env();
    let scope = match (env.get(TEAM_ID_ENV_VAR), env.get(PROJECT_ID_ENV_VAR)) {
        (Some(team), Some(project)) => Some((team.to_owned(), project.to_owned())),
        _ => None,
    };
    match context.oidc_token().await {
        Ok(token) => {
            let Some((team, project)) = scope.or_else(|| claims_scope(&token)) else {
                return Err(vercel_core::Error::missing_credentials(
                    "the Vercel OIDC token names no project and team: set `VERCEL_PROJECT_ID` \
                     and `VERCEL_TEAM_ID`",
                )
                .into());
            };
            Ok(DriveCredentials::new(token, team, project))
        }
        Err(vercel_core::Error::MissingCredentials(_)) => {
            match (env.token(TOKEN_ENV_VAR)?, scope) {
                (Some(token), Some((team, project))) => {
                    Ok(DriveCredentials::new(token, team, project))
                }
                _ => Err(vercel_core::Error::missing_credentials(MISSING).into()),
            }
        }
        Err(err) => Err(err.into()),
    }
}

/// JWT segments are base64url; padding is optional. The standard alphabet is
/// accepted too.
const URL_SAFE: GeneralPurpose = GeneralPurpose::new(
    &alphabet::URL_SAFE,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);
const STANDARD: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// The `(owner_id, project_id)` claims of a Vercel OIDC token, read without
/// verifying it: this is a token the process sends, not one it accepts.
fn claims_scope(token: &Token) -> Option<(String, String)> {
    let payload = token.expose().split('.').nth(1)?;
    let bytes = Zeroizing::new(
        URL_SAFE
            .decode(payload)
            .or_else(|_| STANDARD.decode(payload))
            .ok()?,
    );
    let claims: Value = serde_json::from_slice(&bytes).ok()?;
    let claim = |name| {
        claims
            .get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    Some((claim("owner_id")?, claim("project_id")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jwt(payload: &str) -> Token {
        Token::from(format!("e30.{}.sig", URL_SAFE.encode(payload)))
    }

    #[test]
    fn claims_name_the_team_and_project() {
        let token = jwt(r#"{"owner_id":"team_1","project_id":"prj_1","exp":1}"#);
        assert_eq!(
            claims_scope(&token),
            Some(("team_1".into(), "prj_1".into()))
        );
        assert_eq!(claims_scope(&jwt(r#"{"owner_id":"team_1"}"#)), None);
        assert_eq!(claims_scope(&Token::from("opaque")), None);
    }

    #[test]
    fn debug_never_prints_the_token() {
        let creds = DriveCredentials::new("secret", "team_1", "prj_1");
        assert!(!format!("{creds:?}").contains("secret"));
        assert_eq!((creds.team_id(), creds.project_id()), ("team_1", "prj_1"));
    }
}
