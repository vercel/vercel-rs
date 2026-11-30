//! Project credentials: what a request to a project-scoped Vercel API
//! authenticates with, and where they come from.
//!
//! Some Vercel resources belong to one project, so a request for them needs
//! a token and the team and project it is for. A service client asks its
//! [`ProjectCredentialsProvider`] for [`ProjectCredentials`] once per
//! operation, passing its context (a request's context, for a client made
//! for one request). Without a provider of their own, clients use
//! [`DefaultCredentials`]:
//!
//! 1. the context's Vercel OIDC token
//!    ([`Context::oidc_token`]), for
//!    `VERCEL_PROJECT_ID` and `VERCEL_TEAM_ID` when both are set, else for
//!    the token's own `project_id` and `owner_id` claims;
//! 2. else `VERCEL_TOKEN`, `VERCEL_PROJECT_ID` and `VERCEL_TEAM_ID`.
//!
//! ```
//! use vercel_core::credentials::{self, ProjectCredentials};
//!
//! // Fixed credentials.
//! let fixed = ProjectCredentials::new("a Vercel token", "team_123", "prj_123");
//!
//! // Credentials fetched for every operation, e.g. from a secret store.
//! let fetched = credentials::from_fn(|_ctx| async {
//!     let token = String::from("a Vercel token"); // fetch it here
//!     Ok(ProjectCredentials::new(token, "team_123", "prj_123"))
//! });
//! # drop((fixed, fetched));
//! ```

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use serde_json::Value;

use crate::context::jwt;
use crate::token::BoxFuture;
use crate::{Context, Error, Result, Token};

/// The token variable used when there is no OIDC token.
pub const TOKEN_ENV_VAR: &str = "VERCEL_TOKEN";
/// The project a request is for, when not taken from the OIDC token.
pub const PROJECT_ID_ENV_VAR: &str = "VERCEL_PROJECT_ID";
/// The team a request is for, when not taken from the OIDC token.
pub const TEAM_ID_ENV_VAR: &str = "VERCEL_TEAM_ID";

const MISSING: &str = "no Vercel project credentials found: for local development run \
    `vercel link` and `vercel env pull`; otherwise set `VERCEL_TOKEN`, `VERCEL_PROJECT_ID` and \
    `VERCEL_TEAM_ID`, or give the client's builder credentials";

/// What one operation authenticates with: a bearer token, and the team and
/// project it is for.
///
/// Cheap to clone. `Debug` never prints the token.
#[derive(Clone)]
pub struct ProjectCredentials {
    token: Token,
    team_id: String,
    project_id: String,
}

impl fmt::Debug for ProjectCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProjectCredentials")
            .field("token", &self.token)
            .field("team_id", &self.team_id)
            .field("project_id", &self.project_id)
            .finish()
    }
}

impl ProjectCredentials {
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

    /// The project (`projectId`) requests are made for.
    pub fn project_id(&self) -> &str {
        &self.project_id
    }
}

/// Supplies [`ProjectCredentials`] for every operation, so short-lived
/// credentials can be refreshed transparently.
///
/// `context` is the client's: the app's, or a request's for a client made
/// for one request. The returned future is `'static`: clone what it needs
/// out of `context`.
pub trait ProjectCredentialsProvider: Send + Sync + 'static {
    /// The credentials for the next operation.
    fn credentials(&self, context: &Context) -> BoxFuture<'static, Result<ProjectCredentials>>;
}

/// Fixed credentials.
impl ProjectCredentialsProvider for ProjectCredentials {
    fn credentials(&self, _context: &Context) -> BoxFuture<'static, Result<ProjectCredentials>> {
        let credentials = self.clone();
        Box::pin(async move { Ok(credentials) })
    }
}

impl<T: ProjectCredentialsProvider + ?Sized> ProjectCredentialsProvider for Arc<T> {
    fn credentials(&self, context: &Context) -> BoxFuture<'static, Result<ProjectCredentials>> {
        (**self).credentials(context)
    }
}

/// A provider from an async closure, called with the client's context.
///
/// ```
/// use vercel_core::credentials::{self, ProjectCredentials};
///
/// let provider = credentials::from_fn(|_ctx| async {
///     Ok(ProjectCredentials::new("token", "team_123", "prj_123"))
/// });
/// # drop(provider);
/// ```
pub fn from_fn<F, Fut>(f: F) -> FnCredentials<F>
where
    F: Fn(&Context) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<ProjectCredentials>> + Send + 'static,
{
    FnCredentials(f)
}

/// A [`ProjectCredentialsProvider`] made by [`from_fn`].
pub struct FnCredentials<F>(F);

impl<F> fmt::Debug for FnCredentials<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FnCredentials")
    }
}

impl<F, Fut> ProjectCredentialsProvider for FnCredentials<F>
where
    F: Fn(&Context) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<ProjectCredentials>> + Send + 'static,
{
    fn credentials(&self, context: &Context) -> BoxFuture<'static, Result<ProjectCredentials>> {
        Box::pin((self.0)(context))
    }
}

// @lat: [[architecture#Crates#vercel-core#Project Credentials]]
/// The credentials a client uses unless given others, read from the
/// context for every operation; see the [module docs](self) for the order.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultCredentials;

impl ProjectCredentialsProvider for DefaultCredentials {
    fn credentials(&self, context: &Context) -> BoxFuture<'static, Result<ProjectCredentials>> {
        let context = context.clone();
        Box::pin(async move { default_credentials(&context).await })
    }
}

async fn default_credentials(context: &Context) -> Result<ProjectCredentials> {
    let env = context.env();
    let scope = match (env.get(TEAM_ID_ENV_VAR), env.get(PROJECT_ID_ENV_VAR)) {
        (Some(team), Some(project)) => Some((team.to_owned(), project.to_owned())),
        _ => None,
    };
    match context.oidc_token().await {
        Ok(token) => {
            let Some((team, project)) = scope.or_else(|| claims_scope(&token)) else {
                return Err(Error::missing_credentials(
                    "the Vercel OIDC token names no project and team: set `VERCEL_PROJECT_ID` \
                     and `VERCEL_TEAM_ID`",
                ));
            };
            Ok(ProjectCredentials::new(token, team, project))
        }
        Err(Error::MissingCredentials(_)) => match (env.token(TOKEN_ENV_VAR)?, scope) {
            (Some(token), Some((team, project))) => {
                Ok(ProjectCredentials::new(token, team, project))
            }
            _ => Err(Error::missing_credentials(MISSING)),
        },
        Err(err) => Err(err),
    }
}

/// The `(owner_id, project_id)` claims of a Vercel OIDC token, read without
/// verifying it: this is a token the process sends, not one it accepts.
fn claims_scope(token: &Token) -> Option<(String, String)> {
    let claims = jwt::claims(token)?;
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
    use http::{HeaderMap, HeaderValue};

    use super::*;
    use crate::context::jwt::tests::jwt;
    use crate::context::{OIDC_HEADER, OIDC_TOKEN_VAR};

    const OIDC: &str = r#"{"owner_id":"team_oidc","project_id":"prj_oidc","exp":4102444800}"#;

    fn context(vars: &[(&str, &str)]) -> Context {
        let builder = Context::builder().env(vars.iter().copied().collect());
        builder.build().unwrap()
    }

    async fn resolve(context: &Context) -> Result<(String, String, String)> {
        let creds = DefaultCredentials.credentials(context).await?;
        Ok((
            creds.token().expose().to_owned(),
            creds.team_id().to_owned(),
            creds.project_id().to_owned(),
        ))
    }

    fn resolved(token: &str, team: &str, project: &str) -> (String, String, String) {
        (token.into(), team.into(), project.into())
    }

    #[test]
    fn claims_name_the_team_and_project() {
        let token = jwt(r#"{"owner_id":"team_1","project_id":"prj_1","exp":1}"#);
        assert_eq!(
            claims_scope(&token),
            Some(("team_1".into(), "prj_1".into()))
        );
        assert_eq!(claims_scope(&jwt(r#"{"owner_id":"team_1"}"#)), None);
        assert_eq!(
            claims_scope(&jwt(r#"{"owner_id":"team_1","project_id":""}"#)),
            None
        );
        assert_eq!(claims_scope(&Token::from("opaque")), None);
    }

    #[test]
    fn debug_never_prints_the_token() {
        let creds = ProjectCredentials::new("secret", "team_1", "prj_1");
        assert!(!format!("{creds:?}").contains("secret"));
        assert_eq!((creds.team_id(), creds.project_id()), ("team_1", "prj_1"));
    }

    // @lat: [[tests#vercel-core#Project Credentials#Default project credentials follow the OIDC token]]
    #[tokio::test]
    async fn default_credentials_follow_the_oidc_token() {
        let oidc = jwt(OIDC);
        let oidc = oidc.expose();
        let env_scope = [
            (TOKEN_ENV_VAR, "env-token"),
            (TEAM_ID_ENV_VAR, "team_env"),
            (PROJECT_ID_ENV_VAR, "prj_env"),
        ];

        let ctx = context(&[(OIDC_TOKEN_VAR, oidc)]);
        assert_eq!(
            resolve(&ctx).await.unwrap(),
            resolved(oidc, "team_oidc", "prj_oidc")
        );

        // One id alone does not replace the claims.
        let ctx = context(&[(OIDC_TOKEN_VAR, oidc), (TEAM_ID_ENV_VAR, "team_env")]);
        assert_eq!(
            resolve(&ctx).await.unwrap(),
            resolved(oidc, "team_oidc", "prj_oidc")
        );

        let mut vars = vec![(OIDC_TOKEN_VAR, oidc)];
        vars.extend(env_scope);
        assert_eq!(
            resolve(&context(&vars)).await.unwrap(),
            resolved(oidc, "team_env", "prj_env")
        );

        assert_eq!(
            resolve(&context(&env_scope)).await.unwrap(),
            resolved("env-token", "team_env", "prj_env")
        );

        let request_token =
            jwt(r#"{"owner_id":"team_req","project_id":"prj_req","exp":4102444800}"#);
        let mut headers = HeaderMap::new();
        headers.insert(
            OIDC_HEADER,
            HeaderValue::from_str(request_token.expose()).unwrap(),
        );
        let request = context(&[(OIDC_TOKEN_VAR, oidc)]).with_headers(&headers);
        assert_eq!(
            resolve(&request).await.unwrap(),
            resolved(request_token.expose(), "team_req", "prj_req")
        );
    }

    // @lat: [[tests#vercel-core#Project Credentials#Missing project credentials name the fix]]
    #[tokio::test]
    async fn missing_credentials_name_the_fix() {
        for vars in [
            &[][..],
            &[(TOKEN_ENV_VAR, "env-token"), (TEAM_ID_ENV_VAR, "team_env")][..],
            &[
                (TEAM_ID_ENV_VAR, "team_env"),
                (PROJECT_ID_ENV_VAR, "prj_env"),
            ][..],
        ] {
            let err = resolve(&context(vars)).await.unwrap_err();
            assert!(err.is_missing_credentials(), "{vars:?}: {err}");
            assert!(
                err.to_string().contains("vercel env pull"),
                "{vars:?}: {err}"
            );
        }

        // An OIDC token naming no project is not a reason to use VERCEL_TOKEN.
        for token in ["not-a-jwt", jwt(r#"{"exp":4102444800}"#).expose()] {
            let ctx = context(&[
                (OIDC_TOKEN_VAR, token),
                (TOKEN_ENV_VAR, "env-token"),
                (TEAM_ID_ENV_VAR, "team_env"),
            ]);
            let err = resolve(&ctx).await.unwrap_err();
            assert!(err.is_missing_credentials(), "{token}: {err}");
            assert!(
                err.to_string().contains("names no project"),
                "{token}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn providers_are_given_the_context() {
        let provider = Arc::new(from_fn(|ctx: &Context| {
            let team = ctx.env().get(TEAM_ID_ENV_VAR).map(str::to_owned);
            async move {
                let team = team.ok_or_else(|| Error::missing_credentials("no team"))?;
                Ok(ProjectCredentials::new("token", team, "prj_1"))
            }
        }));
        let creds = provider
            .credentials(&context(&[(TEAM_ID_ENV_VAR, "team_env")]))
            .await
            .unwrap();
        assert_eq!(creds.team_id(), "team_env");
        assert!(provider.credentials(&context(&[])).await.is_err());

        let fixed = ProjectCredentials::new("token", "team_1", "prj_1");
        let creds = fixed.credentials(&context(&[])).await.unwrap();
        assert_eq!(creds.project_id(), "prj_1");
    }
}
