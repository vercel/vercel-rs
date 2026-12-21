//! A verified token's claims.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

/// The claims of a verified Vercel OIDC token: the standard JWT claims,
/// Vercel's own, and every other claim in [`extra`](Self::extra). Returned by
/// [`OidcClient::verify`](crate::OidcClient::verify).
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Claims {
    issuer: Option<String>,
    subject: Option<String>,
    audience: Vec<String>,
    expires_at: Option<SystemTime>,
    issued_at: Option<SystemTime>,
    not_before: Option<SystemTime>,
    owner: Option<String>,
    owner_id: Option<String>,
    project: Option<String>,
    project_id: Option<String>,
    environment: Option<String>,
    extra: Map<String, Value>,
}

/// Claims with a typed accessor; everything else goes to `extra`.
const TYPED: [&str; 11] = [
    "iss",
    "sub",
    "aud",
    "exp",
    "iat",
    "nbf",
    "owner",
    "owner_id",
    "project",
    "project_id",
    "environment",
];

impl Claims {
    pub(crate) fn from_map(mut map: Map<String, Value>) -> Self {
        let text = |map: &Map<String, Value>, name: &str| {
            map.get(name)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let audience = match map.get("aud") {
            Some(Value::String(aud)) => vec![aud.clone()],
            Some(Value::Array(auds)) => auds
                .iter()
                .filter_map(|aud| aud.as_str().map(str::to_owned))
                .collect(),
            _ => Vec::new(),
        };
        let claims = Self {
            issuer: text(&map, "iss"),
            subject: text(&map, "sub"),
            audience,
            expires_at: time(&map, "exp"),
            issued_at: time(&map, "iat"),
            not_before: time(&map, "nbf"),
            owner: text(&map, "owner"),
            owner_id: text(&map, "owner_id"),
            project: text(&map, "project"),
            project_id: text(&map, "project_id"),
            environment: text(&map, "environment"),
            extra: Map::new(),
        };
        for name in TYPED {
            map.remove(name);
        }
        Self {
            extra: map,
            ..claims
        }
    }

    /// The issuer (`iss`).
    pub fn issuer(&self) -> Option<&str> {
        self.issuer.as_deref()
    }

    /// The subject (`sub`).
    pub fn subject(&self) -> Option<&str> {
        self.subject.as_deref()
    }

    /// The audiences (`aud`, a string or an array).
    pub fn audience(&self) -> &[String] {
        &self.audience
    }

    /// When the token expires (`exp`).
    pub fn expires_at(&self) -> Option<SystemTime> {
        self.expires_at
    }

    /// When the token was issued (`iat`).
    pub fn issued_at(&self) -> Option<SystemTime> {
        self.issued_at
    }

    /// Before when the token must not be accepted (`nbf`).
    pub fn not_before(&self) -> Option<SystemTime> {
        self.not_before
    }

    /// The team or user slug that owns the project (`owner`).
    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    /// The team or user id that owns the project (`owner_id`).
    pub fn owner_id(&self) -> Option<&str> {
        self.owner_id.as_deref()
    }

    /// The project slug (`project`).
    pub fn project(&self) -> Option<&str> {
        self.project.as_deref()
    }

    /// The project id (`project_id`).
    pub fn project_id(&self) -> Option<&str> {
        self.project_id.as_deref()
    }

    /// The deployment environment (`environment`), such as `production`.
    pub fn environment(&self) -> Option<&str> {
        self.environment.as_deref()
    }

    /// Every other claim, as JSON.
    pub fn extra(&self) -> &Map<String, Value> {
        &self.extra
    }
}

/// A NumericDate claim; out-of-range values count as absent rather than
/// panicking.
fn time(map: &Map<String, Value>, name: &str) -> Option<SystemTime> {
    let secs = map.get(name)?.as_f64()?;
    let secs = Duration::try_from_secs_f64(secs).ok()?;
    UNIX_EPOCH.checked_add(secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(payload: &str) -> Claims {
        match serde_json::from_str(payload).unwrap() {
            Value::Object(map) => Claims::from_map(map),
            other => panic!("not an object: {other}"),
        }
    }

    #[test]
    fn reads_every_claim() {
        let claims = parse(
            r#"{"iss":"https://oidc.vercel.com/acme","sub":"owner:acme:project:shop:environment:production",
                "aud":["https://vercel.com/acme","api"],"exp":4102444800,"iat":1700000000,"nbf":1700000000,
                "owner":"acme","owner_id":"team_1","project":"shop","project_id":"prj_1",
                "environment":"production","scope":"x"}"#,
        );
        assert_eq!(claims.issuer(), Some("https://oidc.vercel.com/acme"));
        assert_eq!(claims.audience(), ["https://vercel.com/acme", "api"]);
        assert_eq!(claims.owner(), Some("acme"));
        assert_eq!(claims.project(), Some("shop"));
        assert_eq!(claims.environment(), Some("production"));
        assert_eq!(
            claims.issued_at(),
            Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        );
        assert_eq!(claims.extra().get("scope"), Some(&Value::from("x")));
        assert!(!claims.extra().contains_key("project_id"));
        // A single audience is a string.
        assert_eq!(parse(r#"{"aud":"api"}"#).audience(), ["api"]);
    }

    #[test]
    fn out_of_range_times_are_ignored() {
        for exp in ["1e19", "1e300", "-1"] {
            let claims = parse(&format!(r#"{{"exp":{exp}}}"#));
            assert_eq!(claims.expires_at(), None, "exp {exp}");
        }
    }
}
