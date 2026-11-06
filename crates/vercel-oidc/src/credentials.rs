//! A token with the project and team it acts for, for APIs that need ids.

use std::fmt;
use std::future::IntoFuture;
use std::time::Duration;

use http::HeaderMap;
use vercel_core::Token;
use vercel_core::token::BoxFuture;
use vercel_headers::RequestContext;

use crate::client::{Target, header_token};
use crate::{Claims, Error, OidcClient, Result};

/// A token plus the project and team it acts for.
#[derive(Clone)]
#[non_exhaustive]
pub struct Credentials {
    token: Token,
    project_id: String,
    team_id: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("token", &self.token)
            .field("project_id", &self.project_id)
            .field("team_id", &self.team_id)
            .finish()
    }
}

impl Credentials {
    /// Credentials from known values.
    pub fn new(
        token: impl Into<Token>,
        project_id: impl Into<String>,
        team_id: impl Into<String>,
    ) -> Self {
        Self {
            token: token.into(),
            project_id: project_id.into(),
            team_id: team_id.into(),
        }
    }

    /// The bearer token.
    pub fn token(&self) -> &Token {
        &self.token
    }

    /// The project id.
    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    /// The team (or user) id.
    pub fn team_id(&self) -> &str {
        &self.team_id
    }
}

impl OidcClient {
    /// Resolves a token with the project and team it acts for:
    ///
    /// 1. explicit values, when all three are given;
    /// 2. else this deployment's OIDC token (request, the token file,
    ///    `VERCEL_OIDC_TOKEN`; never a local refresh), with the project and team
    ///    from explicit values, `VERCEL_PROJECT_ID`/`VERCEL_TEAM_ID`, or the
    ///    token's claims;
    /// 3. else `VERCEL_TOKEN` with `VERCEL_PROJECT_ID` and `VERCEL_TEAM_ID`.
    pub fn credentials(&self) -> CredentialsRequest {
        CredentialsRequest {
            client: self.clone(),
            header: None,
            token: None,
            project_id: None,
            team_id: None,
        }
    }
}

/// Resolves [`Credentials`]. Created by [`OidcClient::credentials`].
#[must_use = "requests do nothing until awaited"]
pub struct CredentialsRequest {
    client: OidcClient,
    header: Option<Option<Token>>,
    token: Option<Token>,
    project_id: Option<String>,
    team_id: Option<String>,
}

impl fmt::Debug for CredentialsRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CredentialsRequest")
            .field("project_id", &self.project_id)
            .field("team_id", &self.team_id)
            .finish_non_exhaustive()
    }
}

impl CredentialsRequest {
    /// The incoming request's headers; see
    /// [`TokenRequest::headers`](crate::TokenRequest::headers).
    pub fn headers(mut self, headers: &HeaderMap) -> Self {
        self.header = Some(header_token(headers));
        self
    }

    /// A known token (with a project and team, it is used as is).
    pub fn token(mut self, token: impl Into<Token>) -> Self {
        self.token = Some(token.into());
        self
    }

    /// A known project id.
    pub fn project_id(mut self, project_id: impl Into<String>) -> Self {
        self.project_id = Some(project_id.into());
        self
    }

    /// A known team id.
    pub fn team_id(mut self, team_id: impl Into<String>) -> Self {
        self.team_id = Some(team_id.into());
        self
    }

    /// Resolves the credentials.
    pub async fn send(self) -> Result<Credentials> {
        if let (Some(token), Some(project), Some(team)) =
            (&self.token, &self.project_id, &self.team_id)
        {
            return Ok(Credentials::new(token.clone(), project, team));
        }
        let header = match self.header {
            Some(header) => header,
            None => RequestContext::current().and_then(|ctx| header_token(ctx.headers())),
        };
        let inner = &self.client.inner;
        let env = &inner.env;
        match inner
            .resolve(header, Duration::ZERO, &Target::default(), false)
            .await
        {
            Ok(oidc) => {
                // The ids not given explicitly come as a pair from one
                // source: the environment when it has both, else the token,
                // so a project is never paired with another source's team.
                let (env_project, env_team) = match (&env.project_id, &env.team_id) {
                    (Some(project), Some(team)) => (Some(project.clone()), Some(team.clone())),
                    _ => match Claims::decode(&oidc) {
                        Ok(claims) => (
                            claims.project_id().map(str::to_owned),
                            claims.owner_id().map(str::to_owned),
                        ),
                        Err(_) => (None, None),
                    },
                };
                let project = self.project_id.or(env_project);
                let team = self.team_id.or(env_team);
                match (project, team) {
                    (Some(project), Some(team)) => Ok(Credentials::new(oidc, project, team)),
                    _ => Err(Error::missing(
                        "an OIDC token is present, but its project and team could not be \
                         determined: set VERCEL_PROJECT_ID and VERCEL_TEAM_ID",
                    )),
                }
            }
            Err(err) if err.is_missing_credentials() => {
                let token = self.token.or_else(|| env.vercel_token.clone());
                let project = self.project_id.or_else(|| env.project_id.clone());
                let team = self.team_id.or_else(|| env.team_id.clone());
                match (token, project, team) {
                    (Some(token), Some(project), Some(team)) => {
                        Ok(Credentials::new(token, project, team))
                    }
                    _ => Err(Error::missing(
                        "for local development, run `vercel link` and `vercel env pull`; \
                         otherwise set VERCEL_TOKEN, VERCEL_PROJECT_ID and VERCEL_TEAM_ID",
                    )),
                }
            }
            Err(err) => Err(err),
        }
    }
}

impl IntoFuture for CredentialsRequest {
    type Output = Result<Credentials>;
    type IntoFuture = BoxFuture<'static, Result<Credentials>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claims::tests::jwt;

    fn client(vars: &[(&str, &str)]) -> OidcClient {
        OidcClient::builder()
            .env(vars.iter().copied().collect())
            .without_local_refresh()
            .build()
            .unwrap()
    }

    fn ids(credentials: &Credentials) -> (&str, &str, &str) {
        (
            credentials.token().expose(),
            credentials.project_id(),
            credentials.team_id(),
        )
    }

    // @lat: [[tests#vercel-oidc#Credentials come from values, OIDC, then VERCEL_TOKEN]]
    #[tokio::test]
    async fn credentials_come_from_values_oidc_then_vercel_token() {
        // Explicit values are used as given.
        let given = client(&[])
            .credentials()
            .token("t")
            .project_id("prj_x")
            .team_id("team_x")
            .await
            .unwrap();
        assert_eq!(ids(&given), ("t", "prj_x", "team_x"));

        // An OIDC token, with ids from the environment, else its claims.
        let oidc = jwt(r#"{"project_id":"prj_claim","owner_id":"team_claim","exp":4102444800}"#);
        let from_claims = client(&[(OidcClient::ENV_VAR, oidc.expose())])
            .credentials()
            .await
            .unwrap();
        assert_eq!(
            ids(&from_claims),
            (oidc.expose(), "prj_claim", "team_claim")
        );
        let from_env = client(&[
            (OidcClient::ENV_VAR, oidc.expose()),
            ("VERCEL_PROJECT_ID", "prj_env"),
            ("VERCEL_TEAM_ID", "team_env"),
        ])
        .credentials()
        .await
        .unwrap();
        assert_eq!(ids(&from_env), (oidc.expose(), "prj_env", "team_env"));
        // Never one id from each: with only one in the environment, both
        // come from the claims.
        let half = client(&[
            (OidcClient::ENV_VAR, oidc.expose()),
            ("VERCEL_PROJECT_ID", "prj_env"),
        ])
        .credentials()
        .await
        .unwrap();
        assert_eq!(ids(&half), (oidc.expose(), "prj_claim", "team_claim"));
        // Explicit values still win over either.
        let explicit = client(&[(OidcClient::ENV_VAR, oidc.expose())])
            .credentials()
            .project_id("prj_x")
            .await
            .unwrap();
        assert_eq!(ids(&explicit), (oidc.expose(), "prj_x", "team_claim"));

        // Without an OIDC token: VERCEL_TOKEN with both ids.
        let vars = [
            ("VERCEL_TOKEN", "account"),
            ("VERCEL_PROJECT_ID", "prj_1"),
            ("VERCEL_TEAM_ID", "team_1"),
        ];
        let fallback = client(&vars).credentials().await.unwrap();
        assert_eq!(ids(&fallback), ("account", "prj_1", "team_1"));
        let err = client(&vars[..2]).credentials().await.unwrap_err();
        assert!(err.to_string().contains("VERCEL_TEAM_ID"), "{err}");

        // A request's token counts as the OIDC token.
        let request = jwt(r#"{"project_id":"prj_req","owner_id":"team_req","exp":4102444800}"#);
        let mut headers = HeaderMap::new();
        headers.insert(OidcClient::HEADER, request.expose().parse().unwrap());
        let from_request = client(&vars).credentials().headers(&headers).await.unwrap();
        assert_eq!(ids(&from_request), (request.expose(), "prj_1", "team_1"));
        assert!(!format!("{from_request:?}").contains(request.expose()));
    }
}
