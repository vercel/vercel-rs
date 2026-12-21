//! What a request's headers contribute: the config version the platform
//! expects, whether the request carries an OIDC token, and the request's
//! identity for the config-read report.

use vercel_core::Context;
use vercel_core::context::OIDC_HEADER;

/// The values read from one request's context; everything else is dropped.
#[derive(Clone, Debug, Default)]
pub(crate) struct RequestInfo {
    /// `x-vercel-flags-config-versions` (or `flags-config-versions`).
    versions: Option<String>,
    /// `x-vercel-id`: a request is billed for one config read.
    pub(crate) request_id: Option<String>,
    pub(crate) host: Option<String>,
    /// The request carries the deployment's OIDC token.
    pub(crate) has_oidc_token: bool,
}

impl RequestInfo {
    pub(crate) fn from_context(context: &Context) -> Self {
        let text = |name: &str| context.header(name).filter(|value| !value.is_empty());
        Self {
            versions: text("x-vercel-flags-config-versions")
                .or_else(|| text("flags-config-versions"))
                .map(str::to_owned),
            request_id: text("x-vercel-id").map(str::to_owned),
            host: text("host").map(str::to_owned),
            has_oidc_token: text(OIDC_HEADER).is_some(),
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
        let mut headers = http::HeaderMap::new();
        headers.insert(
            "x-vercel-flags-config-versions",
            "flags_prj_a=1700000000000; flags_prj_b=nope"
                .parse()
                .unwrap(),
        );
        headers.insert("x-vercel-id", "iad1::abc".parse().unwrap());
        let context = Context::builder()
            .env(std::iter::empty::<(&str, &str)>().collect())
            .build()
            .unwrap()
            .with_headers(&headers);
        let info = RequestInfo::from_context(&context);
        assert_eq!(info.version_for("prj_a"), Some(1_700_000_000_000.0));
        assert_eq!(info.version_for("prj_b"), None);
        assert_eq!(info.version_for("prj_c"), None);
        assert_eq!(info.request_id.as_deref(), Some("iad1::abc"));
        assert!(!info.has_oidc_token);
    }
}
