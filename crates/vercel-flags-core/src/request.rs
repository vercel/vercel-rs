//! What a request contributes on Vercel: the config-version header, the OIDC
//! token and the request id. Callers pass the headers, or scope them with
//! `vercel_headers::RequestContext`.

use http::HeaderMap;
use vercel_core::Token;

/// The values read from one request's headers; everything else is dropped.
#[derive(Clone, Debug, Default)]
pub(crate) struct RequestInfo {
    /// `x-vercel-flags-config-versions` (or `flags-config-versions`).
    versions: Option<String>,
    pub(crate) oidc_token: Option<Token>,
    /// `x-vercel-id`, which deduplicates config-read reports per request.
    pub(crate) request_id: Option<String>,
    pub(crate) host: Option<String>,
}

impl RequestInfo {
    pub(crate) fn from_headers(headers: &HeaderMap) -> Self {
        let text = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .filter(|value| !value.is_empty())
        };
        Self {
            versions: text("x-vercel-flags-config-versions")
                .or_else(|| text("flags-config-versions"))
                .map(str::to_owned),
            oidc_token: text(vercel_oidc::OidcClient::HEADER).map(Token::from),
            request_id: text("x-vercel-id").map(str::to_owned),
            host: text("host").map(str::to_owned),
        }
    }

    /// The config version this request expects for `project_id`: the
    /// `flags_<projectId>=<configUpdatedAt>` entry, if valid and positive.
    pub(crate) fn version_for(&self, project_id: &str) -> Option<f64> {
        let prefix = format!("flags_{project_id}=");
        self.versions
            .as_deref()?
            .split(';')
            .map(str::trim)
            .find_map(|part| part.strip_prefix(&prefix))
            .map(crate::engine::js::string_to_number)
            .filter(|ts| ts.is_finite() && *ts > 0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_project_version() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-vercel-flags-config-versions",
            "flags_prj_a=1700000000000; flags_prj_b=nope"
                .parse()
                .unwrap(),
        );
        let info = RequestInfo::from_headers(&headers);
        assert_eq!(info.version_for("prj_a"), Some(1_700_000_000_000.0));
        assert_eq!(info.version_for("prj_b"), None);
        assert_eq!(info.version_for("prj_c"), None);
    }
}
