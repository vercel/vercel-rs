//! Network policies: which destinations a sandbox may reach, and how the
//! proxy rewrites, forwards or answers its requests.
//!
//! A [`NetworkPolicy`] allows everything, nothing, or only what a
//! [`CustomNetworkPolicy`] lists: domains (wildcards allowed) and subnets.
//! Each allowed domain can carry [`NetworkRule`]s, each doing one thing:
//! inject or transform headers, so credentials stay outside the sandbox;
//! forward to a proxy; or answer with a [`ProxyResponse`]. A rule limited
//! with [`.when(RequestMatch)`](NetworkRule::when) applies only to requests
//! whose path, method, query or headers fit its [`Matcher`]s. A domain's
//! rules are tried in order and the first that fits applies.
//!
//! ```
//! use http::StatusCode;
//! use vercel_sandbox::NetworkPolicy;
//! use vercel_sandbox::network_policy::{
//!     CustomNetworkPolicy, Matcher, NetworkRule, ProxyResponse, RequestMatch,
//! };
//!
//! let policy: NetworkPolicy = CustomNetworkPolicy::new()
//!     .allow("registry.npmjs.org")
//!     .rule(
//!         "api.openai.com",
//!         NetworkRule::inject_headers([("authorization", "Bearer sk-...")])
//!             .when(RequestMatch::new().path(Matcher::starts_with("/v1/"))),
//!     )
//!     .rule(
//!         "api.openai.com",
//!         NetworkRule::respond(
//!             ProxyResponse::new(StatusCode::FORBIDDEN).body("text/plain", "blocked"),
//!         ),
//!     )
//!     .deny_subnet("10.0.0.0/8")
//!     .into();
//! # drop(policy);
//! ```
//!
//! # Applying a policy
//!
//! `.network_policy(..)` on create, fork, get-or-create and update sets the
//! sandbox's saved policy, which later sessions start with;
//! [`Sandbox::update`](crate::Sandbox::update) also applies it to the running
//! session. [`Session::update_network_policy`](crate::Session::update_network_policy)
//! changes one running session, and the API saves that policy too.
//!
//! Most policies the API refuses cannot be built. The rest, such as a
//! non-HTTPS forward URL or a repeated header name, fail as
//! [`Error::InvalidInput`] when sent, before any request.
//!
//! # Reading a policy back
//!
//! [`SandboxInfo`](crate::SandboxInfo) and [`SessionInfo`](crate::SessionInfo)
//! report a [`NetworkPolicyInfo`], a separate type because the API never
//! returns header or matcher values: it lists domains, subnets and what each
//! rule does and matches on. A policy in a shape this version cannot read is
//! [`NetworkPolicyInfo::Unknown`] rather than an error.

use std::collections::BTreeMap;
use std::fmt;

use http::{Method, StatusCode};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};

use crate::{Error, Result};

/// The outbound network access of a sandbox's sessions.
///
/// Set it with `network_policy(..)` when creating, forking or updating a
/// sandbox, or change a running session's with
/// [`Session::update_network_policy`](crate::Session::update_network_policy),
/// which also saves it for later sessions. See the [module docs](self) to
/// build a custom policy, and how invalid ones fail.
///
/// ```no_run
/// # async fn run(sandbox: vercel_sandbox::Sandbox) -> vercel_sandbox::Result<()> {
/// use vercel_sandbox::NetworkPolicy;
///
/// sandbox.update().network_policy(NetworkPolicy::DenyAll).await?;
/// # Ok(()) }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum NetworkPolicy {
    /// Every destination is reachable.
    AllowAll,
    /// No outbound traffic.
    DenyAll,
    /// Only the domains and subnets the policy allows, with per-domain
    /// rules.
    Custom(CustomNetworkPolicy),
}

impl From<CustomNetworkPolicy> for NetworkPolicy {
    fn from(policy: CustomNetworkPolicy) -> Self {
        Self::Custom(policy)
    }
}

/// A policy that allows listed domains and subnets.
///
/// Domains may be wildcard patterns such as `*.vercel.com`. A domain's rules
/// are tried in order and the first whose [`RequestMatch`] fits the request
/// applies; a rule without one matches every request to its domain. Denied
/// subnets take precedence over everything allowed.
///
/// Only HTTPS reaches allowed domains: plain HTTP is refused under a custom
/// policy. A rule's domain must resolve in DNS, or its requests fail before
/// the rule applies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[must_use]
pub struct CustomNetworkPolicy {
    domains: BTreeMap<String, Vec<NetworkRule>>,
    allowed_subnets: Option<Vec<String>>,
    denied_subnets: Option<Vec<String>>,
}

impl CustomNetworkPolicy {
    /// A policy that allows nothing yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Allows requests to `domain`. May be repeated.
    pub fn allow(mut self, domain: impl Into<String>) -> Self {
        self.domains.entry(domain.into()).or_default();
        self
    }

    /// Allows requests to `domain` and adds `rule` after the domain's other
    /// rules. May be repeated.
    pub fn rule(mut self, domain: impl Into<String>, rule: NetworkRule) -> Self {
        self.domains.entry(domain.into()).or_default().push(rule);
        self
    }

    /// Allows connections to an IP range in CIDR notation, such as
    /// `"10.0.0.0/8"`. May be repeated.
    pub fn allow_subnet(mut self, cidr: impl Into<String>) -> Self {
        self.allowed_subnets
            .get_or_insert_default()
            .push(cidr.into());
        self
    }

    /// Blocks connections to an IP range in CIDR notation, even where
    /// something else allows them. May be repeated.
    pub fn deny_subnet(mut self, cidr: impl Into<String>) -> Self {
        self.denied_subnets
            .get_or_insert_default()
            .push(cidr.into());
        self
    }
}

/// What the proxy does with a domain's matching requests: add headers,
/// forward them, or answer them itself.
///
/// ```
/// use http::Method;
/// use vercel_sandbox::network_policy::{Matcher, NetworkRule, RequestMatch};
///
/// let rule = NetworkRule::forward("https://proxy.internal/ingress/")
///     .when(RequestMatch::new().method(Method::POST).header_key(Matcher::exact("x-trace")));
/// # drop(rule);
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub struct NetworkRule {
    matching: Option<RequestMatch>,
    action: Action,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    Transform(Vec<HeaderTransform>),
    Forward(String),
    Respond(ProxyResponse),
}

impl NetworkRule {
    fn new(action: Action) -> Self {
        Self {
            matching: None,
            action,
        }
    }

    /// Sets these headers on matching requests, so credentials can be used
    /// without being visible inside the sandbox. `Debug` never prints the
    /// values.
    pub fn inject_headers<K, V>(headers: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<String>,
        V: Into<String>,
    {
        Self::transform([HeaderTransform::new().headers(headers)])
    }

    /// Applies these header transforms to matching requests, in order. At
    /// least one is needed.
    pub fn transform(transforms: impl IntoIterator<Item = HeaderTransform>) -> Self {
        Self::new(Action::Transform(transforms.into_iter().collect()))
    }

    /// Sends matching requests to `url` instead, which must be `https` and
    /// must not include credentials, a query or a fragment. The request's
    /// path and query are appended to the URL's path. The proxy adds
    /// `Vercel-Forwarded-*` headers and a `Vercel-Sandbox-Oidc-Token` with
    /// the sandbox's OIDC token, so forward only to a service you trust with
    /// it.
    pub fn forward(url: impl Into<String>) -> Self {
        Self::new(Action::Forward(url.into()))
    }

    /// Answers matching requests with `response` instead of sending them to
    /// the origin.
    pub fn respond(response: ProxyResponse) -> Self {
        Self::new(Action::Respond(response))
    }

    /// Applies the rule only to requests that fit `matching`. Without it the
    /// rule applies to every request to its domain, so later rules for that
    /// domain never do.
    pub fn when(mut self, matching: RequestMatch) -> Self {
        self.matching = Some(matching);
        self
    }
}

/// Headers to set on a request. `Debug` prints only their names, since the
/// values are often credentials.
#[derive(Clone, Default, PartialEq, Eq)]
#[must_use]
pub struct HeaderTransform {
    headers: BTreeMap<String, String>,
}

impl HeaderTransform {
    /// A transform that sets nothing yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the header `name` to `value`. May be repeated.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    /// Sets several headers.
    pub fn headers<K, V>(mut self, headers: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<String>,
        V: Into<String>,
    {
        self.headers
            .extend(headers.into_iter().map(|(k, v)| (k.into(), v.into())));
        self
    }
}

impl fmt::Debug for HeaderTransform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeaderTransform")
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// A response the proxy sends without contacting the origin.
///
/// The status must be between 200 and 599. A body is not allowed with 204,
/// 205 or 304 and needs a nonempty content type, and headers cannot repeat a
/// name (in any case) or set `connection`, `content-length`, `keep-alive`,
/// `proxy-connection`, `trailer`, `transfer-encoding` or `upgrade`, which
/// the proxy manages.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub struct ProxyResponse {
    status: StatusCode,
    headers: BTreeMap<String, String>,
    body: Option<(String, String)>,
}

impl ProxyResponse {
    /// An empty response with this status.
    pub fn new(status: StatusCode) -> Self {
        Self {
            status,
            headers: BTreeMap::new(),
            body: None,
        }
    }

    /// Sets the header `name` to `value`. May be repeated.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    /// Sends `body` with this content type.
    pub fn body(mut self, content_type: impl Into<String>, body: impl Into<String>) -> Self {
        self.body = Some((content_type.into(), body.into()));
        self
    }
}

/// Which requests a [`NetworkRule`] applies to: those that fit every
/// dimension that is set. At least one must be.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[must_use]
pub struct RequestMatch {
    path: Option<Matcher>,
    methods: Vec<Method>,
    query: Vec<KeyValue>,
    headers: Vec<KeyValue>,
}

/// A key matcher, a value matcher, or both.
#[derive(Clone, Debug, PartialEq, Eq)]
struct KeyValue {
    key: Option<Matcher>,
    value: Option<Matcher>,
}

impl RequestMatch {
    /// A match that has no dimensions yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests whose path matches.
    pub fn path(mut self, path: Matcher) -> Self {
        self.path = Some(path);
        self
    }

    /// Requests with this method. May be repeated for any of several.
    pub fn method(mut self, method: Method) -> Self {
        self.methods.push(method);
        self
    }

    /// Requests with a query parameter whose name and value match. May be
    /// repeated, as may the other `query_*` and `header*` setters.
    pub fn query(mut self, key: Matcher, value: Matcher) -> Self {
        self.query.push(KeyValue {
            key: Some(key),
            value: Some(value),
        });
        self
    }

    /// Requests with a query parameter whose name matches.
    pub fn query_key(mut self, key: Matcher) -> Self {
        self.query.push(KeyValue {
            key: Some(key),
            value: None,
        });
        self
    }

    /// Requests with a query parameter whose value matches.
    pub fn query_value(mut self, value: Matcher) -> Self {
        self.query.push(KeyValue {
            key: None,
            value: Some(value),
        });
        self
    }

    /// Requests with a header whose name and value match.
    pub fn header(mut self, name: Matcher, value: Matcher) -> Self {
        self.headers.push(KeyValue {
            key: Some(name),
            value: Some(value),
        });
        self
    }

    /// Requests with a header whose name matches.
    pub fn header_key(mut self, name: Matcher) -> Self {
        self.headers.push(KeyValue {
            key: Some(name),
            value: None,
        });
        self
    }

    /// Requests with a header whose value matches.
    pub fn header_value(mut self, value: Matcher) -> Self {
        self.headers.push(KeyValue {
            key: None,
            value: Some(value),
        });
        self
    }

    fn is_empty(&self) -> bool {
        self.path.is_none()
            && self.methods.is_empty()
            && self.query.is_empty()
            && self.headers.is_empty()
    }
}

/// How a request's path, or a query parameter's or header's name or value,
/// is compared.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Matcher {
    /// Equal to this string.
    Exact(String),
    /// Starting with this string.
    StartsWith(String),
    /// Matching this regular expression.
    Regex(String),
}

impl Matcher {
    /// Equal to `value`.
    pub fn exact(value: impl Into<String>) -> Self {
        Self::Exact(value.into())
    }

    /// Starting with `prefix`.
    pub fn starts_with(prefix: impl Into<String>) -> Self {
        Self::StartsWith(prefix.into())
    }

    /// Matching the regular expression `pattern`.
    pub fn regex(pattern: impl Into<String>) -> Self {
        Self::Regex(pattern.into())
    }
}

/// A sandbox's or session's network policy as the API reports it.
///
/// Header values and matcher values are never reported, so this cannot be
/// sent back as a [`NetworkPolicy`]. A policy in a shape this version cannot
/// read is [`Unknown`](Self::Unknown) rather than an error.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum NetworkPolicyInfo {
    /// Every destination is reachable.
    AllowAll,
    /// No outbound traffic.
    DenyAll,
    /// Only what the policy allows.
    Custom(CustomNetworkPolicyInfo),
    /// A policy this version cannot read, such as one with a new mode.
    Unknown,
}

/// What is reported about a custom network policy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CustomNetworkPolicyInfo {
    /// The allowed domains, including those that only have rules.
    pub allowed_domains: Vec<String>,
    /// The allowed IP ranges, if any were set.
    pub allowed_subnets: Option<Vec<String>>,
    /// The blocked IP ranges, if any were set.
    pub denied_subnets: Option<Vec<String>>,
    /// Rules that set headers.
    pub header_rules: Vec<HeaderRuleInfo>,
    /// Rules that forward requests.
    pub forward_rules: Vec<ForwardRuleInfo>,
    /// Rules that answer requests.
    pub response_rules: Vec<ResponseRuleInfo>,
}

impl CustomNetworkPolicyInfo {
    /// A policy with nothing reported; set the fields directly. For test
    /// doubles: the client builds these from responses.
    pub fn new() -> Self {
        Self::default()
    }
}

/// A rule that sets headers, without their values.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct HeaderRuleInfo {
    /// The domain or pattern it applies to.
    pub domain: String,
    /// The names of the headers it sets.
    pub header_names: Vec<String>,
    /// The request dimensions it matches on.
    pub matches: Vec<MatchDimension>,
}

impl HeaderRuleInfo {
    /// A rule for `domain` setting these headers, matching every request.
    pub fn new(domain: impl Into<String>, header_names: Vec<String>) -> Self {
        Self {
            domain: domain.into(),
            header_names,
            matches: Vec::new(),
        }
    }
}

/// A rule that forwards requests.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ForwardRuleInfo {
    /// The domain or pattern it applies to.
    pub domain: String,
    /// The proxy it forwards to.
    pub forward_url: String,
    /// The request dimensions it matches on.
    pub matches: Vec<MatchDimension>,
}

impl ForwardRuleInfo {
    /// A rule forwarding every request to `domain` to `forward_url`.
    pub fn new(domain: impl Into<String>, forward_url: impl Into<String>) -> Self {
        Self {
            domain: domain.into(),
            forward_url: forward_url.into(),
            matches: Vec::new(),
        }
    }
}

/// A rule that answers requests itself.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResponseRuleInfo {
    /// The domain or pattern it applies to.
    pub domain: String,
    /// The status it answers with.
    pub status: StatusCode,
    /// The request dimensions it matches on.
    pub matches: Vec<MatchDimension>,
}

impl ResponseRuleInfo {
    /// A rule answering every request to `domain` with `status`.
    pub fn new(domain: impl Into<String>, status: StatusCode) -> Self {
        Self {
            domain: domain.into(),
            status,
            matches: Vec::new(),
        }
    }
}

/// A part of a request that a rule's [`RequestMatch`] looks at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MatchDimension {
    /// The path.
    Path,
    /// The method.
    Method,
    /// The query string.
    Query,
    /// The headers.
    Headers,
    /// A dimension this version does not know.
    Unknown,
}

// --- wire format -------------------------------------------------------------

const PROXY_MANAGED_HEADERS: [&str; 7] = [
    "connection",
    "content-length",
    "keep-alive",
    "proxy-connection",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

fn object<'a>(entries: impl IntoIterator<Item = (&'a str, Value)>) -> Value {
    Value::Object(
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    )
}

fn string_map(map: &BTreeMap<String, String>) -> Value {
    Value::Object(
        map.iter()
            .map(|(key, value)| (key.clone(), Value::from(value.as_str())))
            .collect(),
    )
}

// @lat: [[sandbox#Wire Protocol#Sandbox Bodies]]
/// The `networkPolicy` object for `policy`, checked as vercel-py checks it.
pub(crate) fn to_json(policy: &NetworkPolicy) -> Result<Map<String, Value>> {
    let custom = match policy {
        NetworkPolicy::AllowAll => return Ok(mode("allow-all")),
        NetworkPolicy::DenyAll => return Ok(mode("deny-all")),
        NetworkPolicy::Custom(custom) => custom,
    };
    let mut allow = Map::new();
    for (domain, rules) in &custom.domains {
        let rules = rules
            .iter()
            .map(|rule| rule_json(domain, rule))
            .collect::<Result<Vec<_>>>()?;
        allow.insert(domain.clone(), rules.into());
    }
    let mut body = Map::from_iter([("allow".to_owned(), Value::Object(allow))]);
    if custom.allowed_subnets.is_some() || custom.denied_subnets.is_some() {
        let mut subnets = Map::new();
        if let Some(cidrs) = &custom.allowed_subnets {
            subnets.insert("allow".into(), cidrs.clone().into());
        }
        if let Some(cidrs) = &custom.denied_subnets {
            subnets.insert("deny".into(), cidrs.clone().into());
        }
        body.insert("subnets".into(), subnets.into());
    }
    Ok(body)
}

fn mode(mode: &str) -> Map<String, Value> {
    Map::from_iter([("mode".to_owned(), Value::from(mode))])
}

fn rule_json(domain: &str, rule: &NetworkRule) -> Result<Value> {
    let invalid =
        |why: &str| Error::invalid_input(format!("network policy rule for {domain:?} {why}"));
    let mut json = Map::new();
    if let Some(matching) = &rule.matching {
        if matching.is_empty() {
            return Err(invalid(
                "matches on nothing: set a path, method, query or header",
            ));
        }
        json.insert("match".into(), match_json(matching));
    }
    match &rule.action {
        Action::Transform(transforms) if transforms.is_empty() => {
            return Err(invalid("needs at least one header transform"));
        }
        Action::Transform(transforms) => {
            let mut wire = Vec::with_capacity(transforms.len());
            for transform in transforms {
                header_names(&transform.headers).map_err(invalid)?;
                let mut json = Map::new();
                if !transform.headers.is_empty() {
                    json.insert("headers".into(), string_map(&transform.headers));
                }
                wire.push(Value::Object(json));
            }
            json.insert("transform".into(), wire.into());
        }
        Action::Forward(url) => {
            check_forward_url(url).map_err(invalid)?;
            json.insert("forwardURL".into(), url.as_str().into());
        }
        Action::Respond(response) => {
            json.insert("response".into(), response_json(response).map_err(invalid)?);
        }
    }
    Ok(Value::Object(json))
}

/// The header names, lowercased; HTTP names are case-insensitive, so two
/// that differ only in case are refused.
fn header_names(headers: &BTreeMap<String, String>) -> Result<Vec<String>, &'static str> {
    let mut names: Vec<String> = Vec::new();
    for name in headers.keys() {
        let name = name.to_ascii_lowercase();
        if names.contains(&name) {
            return Err("repeats a header name");
        }
        names.push(name);
    }
    Ok(names)
}

fn check_forward_url(url: &str) -> Result<(), &'static str> {
    let url = reqwest::Url::parse(url).map_err(|_| "has a forward URL that does not parse")?;
    if url.scheme() != "https" {
        return Err("has a forward URL that is not https");
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("has a forward URL with credentials, a query or a fragment");
    }
    Ok(())
}

fn response_json(response: &ProxyResponse) -> Result<Value, &'static str> {
    let status = response.status;
    if !(200..=599).contains(&status.as_u16()) {
        return Err("has a response status outside 200 to 599");
    }
    if response.body.is_some()
        && matches!(
            status,
            StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::NOT_MODIFIED
        )
    {
        return Err("has a response body, which status 204, 205 and 304 do not allow");
    }
    for name in header_names(&response.headers)? {
        if PROXY_MANAGED_HEADERS.contains(&name.as_str()) {
            return Err("sets a response header the proxy manages");
        }
        if name == "content-type" && response.body.is_some() {
            return Err("sets a content-type header as well as the body's content type");
        }
    }
    let mut json = Map::from_iter([("statusCode".to_owned(), Value::from(status.as_u16()))]);
    if !response.headers.is_empty() {
        json.insert("headers".into(), string_map(&response.headers));
    }
    if let Some((content_type, body)) = &response.body {
        if content_type.is_empty() {
            return Err("has a response body without a nonempty content type");
        }
        json.insert("body".into(), body.as_str().into());
        json.insert("contentType".into(), content_type.as_str().into());
    }
    Ok(Value::Object(json))
}

fn match_json(matching: &RequestMatch) -> Value {
    let key_values = |pairs: &[KeyValue]| -> Value {
        pairs
            .iter()
            .map(|pair| {
                let mut json = Map::new();
                if let Some(key) = &pair.key {
                    json.insert("key".into(), matcher_json(key));
                }
                if let Some(value) = &pair.value {
                    json.insert("value".into(), matcher_json(value));
                }
                Value::Object(json)
            })
            .collect::<Vec<_>>()
            .into()
    };
    let mut json = Map::new();
    if let Some(path) = &matching.path {
        json.insert("path".into(), matcher_json(path));
    }
    if !matching.methods.is_empty() {
        let methods: Vec<Value> = matching
            .methods
            .iter()
            .map(|method| method.as_str().into())
            .collect();
        json.insert("method".into(), methods.into());
    }
    if !matching.query.is_empty() {
        json.insert("queryString".into(), key_values(&matching.query));
    }
    if !matching.headers.is_empty() {
        json.insert("headers".into(), key_values(&matching.headers));
    }
    Value::Object(json)
}

fn matcher_json(matcher: &Matcher) -> Value {
    let (key, value) = match matcher {
        Matcher::Exact(value) => ("exact", value),
        Matcher::StartsWith(value) => ("startsWith", value),
        Matcher::Regex(value) => ("regex", value),
    };
    object([(key, Value::from(value.as_str()))])
}

// @lat: [[sandbox#Wire Protocol#Sandbox Bodies]]
/// Decodes a response's `networkPolicy`, in any of the shapes vercel-py
/// reads. One this client cannot read is [`NetworkPolicyInfo::Unknown`]
/// rather than failing the response, so the API can add to it.
pub(crate) fn deserialize_info<'de, D>(
    deserializer: D,
) -> Result<Option<NetworkPolicyInfo>, D::Error>
where
    D: Deserializer<'de>,
{
    let Some(value) = Option::<Value>::deserialize(deserializer)? else {
        return Ok(None);
    };
    Ok(Some(
        parse_info(value).unwrap_or(NetworkPolicyInfo::Unknown),
    ))
}

fn parse_info(value: Value) -> Option<NetworkPolicyInfo> {
    serde_json::from_value::<WireInfo>(value).ok()?.into_info()
}

/// Every shape at once: the normalized one with `mode`, and the authored
/// one with `allow` and `subnets`, which some responses echo.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireInfo {
    mode: Option<String>,
    allow: Option<WireAllow>,
    subnets: Option<WireSubnetsInfo>,
    allowed_domains: Option<Vec<String>>,
    #[serde(rename = "allowedCIDRs")]
    allowed_cidrs: Option<Vec<String>>,
    #[serde(rename = "deniedCIDRs")]
    denied_cidrs: Option<Vec<String>>,
    injection_rules: Option<Vec<WireHeaderRule>>,
    forward_rules: Option<Vec<WireForwardRule>>,
    forwarding_rules: Option<Vec<WireForwardRule>>,
    response_rules: Option<Vec<WireResponseRule>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WireAllow {
    Domains(BTreeMap<String, Option<Vec<Map<String, Value>>>>),
    List(Vec<String>),
}

#[derive(Deserialize)]
struct WireSubnetsInfo {
    allow: Option<Vec<String>>,
    deny: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireHeaderRule {
    domain: String,
    header_names: Option<Vec<String>>,
    headers: Option<Map<String, Value>>,
    match_dimensions: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct WireForwardRule {
    domain: String,
    #[serde(rename = "forwardURL")]
    forward_url: Option<String>,
    #[serde(rename = "forwardUrl")]
    forward_url_camel: Option<String>,
    #[serde(rename = "matchDimensions")]
    match_dimensions: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireResponseRule {
    domain: String,
    status_code: u16,
    match_dimensions: Option<Vec<String>>,
}

impl WireInfo {
    fn into_info(self) -> Option<NetworkPolicyInfo> {
        let mut info = CustomNetworkPolicyInfo::new();
        if self.allow.is_some() || self.subnets.is_some() {
            info.allowed_domains = match self.allow {
                Some(WireAllow::Domains(domains)) => domains.into_keys().collect(),
                Some(WireAllow::List(domains)) => domains,
                None => Vec::new(),
            };
            if let Some(subnets) = self.subnets {
                info.allowed_subnets = subnets.allow;
                info.denied_subnets = subnets.deny;
            }
            return Some(NetworkPolicyInfo::Custom(info));
        }
        match self.mode.as_deref()? {
            "allow-all" | "default-allow" => return Some(NetworkPolicyInfo::AllowAll),
            "deny-all" | "default-deny" => return Some(NetworkPolicyInfo::DenyAll),
            "custom" => {}
            _ => return None,
        }
        for rule in self.injection_rules.unwrap_or_default() {
            let header_names = match (rule.header_names, rule.headers) {
                (Some(names), _) => names,
                (None, Some(headers)) => headers.into_iter().map(|(name, _)| name).collect(),
                (None, None) => Vec::new(),
            };
            let mut parsed = HeaderRuleInfo::new(rule.domain, header_names);
            parsed.matches = dimensions(rule.match_dimensions);
            info.header_rules.push(parsed);
        }
        for rule in self
            .forward_rules
            .or(self.forwarding_rules)
            .unwrap_or_default()
        {
            let url = rule.forward_url.or(rule.forward_url_camel)?;
            let mut parsed = ForwardRuleInfo::new(rule.domain, url);
            parsed.matches = dimensions(rule.match_dimensions);
            info.forward_rules.push(parsed);
        }
        for rule in self.response_rules.unwrap_or_default() {
            let status = StatusCode::from_u16(rule.status_code).ok()?;
            let mut parsed = ResponseRuleInfo::new(rule.domain, status);
            parsed.matches = dimensions(rule.match_dimensions);
            info.response_rules.push(parsed);
        }
        let rule_domains = info
            .header_rules
            .iter()
            .map(|rule| &rule.domain)
            .chain(info.forward_rules.iter().map(|rule| &rule.domain))
            .chain(info.response_rules.iter().map(|rule| &rule.domain))
            .cloned();
        let mut domains = Vec::new();
        for domain in self
            .allowed_domains
            .unwrap_or_default()
            .into_iter()
            .chain(rule_domains)
        {
            if !domains.contains(&domain) {
                domains.push(domain);
            }
        }
        info.allowed_domains = domains;
        info.allowed_subnets = self.allowed_cidrs;
        info.denied_subnets = self.denied_cidrs;
        Some(NetworkPolicyInfo::Custom(info))
    }
}

fn dimensions(names: Option<Vec<String>>) -> Vec<MatchDimension> {
    let mut parsed = Vec::new();
    for name in names.unwrap_or_default() {
        let dimension = match name.as_str() {
            "path" => MatchDimension::Path,
            "method" => MatchDimension::Method,
            "query" | "queryString" => MatchDimension::Query,
            "headers" => MatchDimension::Headers,
            _ => MatchDimension::Unknown,
        };
        if !parsed.contains(&dimension) {
            parsed.push(dimension);
        }
    }
    parsed
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn rejected(rule: NetworkRule) -> bool {
        let policy = CustomNetworkPolicy::new().rule("example.com", rule).into();
        matches!(to_json(&policy), Err(Error::InvalidInput(_)))
    }

    fn respond(response: ProxyResponse) -> NetworkRule {
        NetworkRule::respond(response)
    }

    // @lat: [[tests#vercel-sandbox#Network policies are checked as vercel-py checks them]]
    #[test]
    fn network_policies_are_checked_as_vercel_py_checks_them() {
        let status = |code| StatusCode::from_u16(code).unwrap();
        for bad in [
            NetworkRule::transform([]),
            NetworkRule::forward("https://p").when(RequestMatch::new()),
            NetworkRule::forward("http://p"),
            NetworkRule::forward("proxy.internal"),
            NetworkRule::forward("https://user:pw@p/"),
            NetworkRule::forward("https://p/?q=1"),
            NetworkRule::forward("https://p/#f"),
            NetworkRule::inject_headers([("Authorization", "a"), ("authorization", "b")]),
            respond(
                ProxyResponse::new(StatusCode::FORBIDDEN)
                    .header("Content-Type", "text/html")
                    .body("application/json", "{}"),
            ),
            respond(ProxyResponse::new(status(199))),
            respond(ProxyResponse::new(status(600))),
            respond(ProxyResponse::new(StatusCode::NO_CONTENT).body("text/plain", "x")),
            respond(ProxyResponse::new(StatusCode::RESET_CONTENT).body("text/plain", "")),
            respond(ProxyResponse::new(StatusCode::NOT_MODIFIED).body("text/plain", "x")),
            respond(
                ProxyResponse::new(StatusCode::FORBIDDEN)
                    .header("X-A", "1")
                    .header("x-a", "2"),
            ),
            respond(ProxyResponse::new(StatusCode::FORBIDDEN).header("Content-Length", "0")),
            respond(ProxyResponse::new(StatusCode::FORBIDDEN).header("connection", "close")),
            respond(ProxyResponse::new(StatusCode::OK).header("Transfer-Encoding", "chunked")),
            respond(ProxyResponse::new(StatusCode::OK).header("Keep-Alive", "timeout=5")),
            respond(ProxyResponse::new(StatusCode::OK).header("Proxy-Connection", "close")),
            respond(ProxyResponse::new(StatusCode::OK).header("Trailer", "x-checksum")),
            respond(ProxyResponse::new(StatusCode::OK).header("Upgrade", "websocket")),
            respond(ProxyResponse::new(StatusCode::OK).body("", "x")),
            respond(ProxyResponse::new(StatusCode::OK).body("", "")),
        ] {
            let debug = format!("{bad:?}");
            assert!(rejected(bad), "{debug}");
        }
        for good in [
            respond(ProxyResponse::new(StatusCode::OK)),
            respond(ProxyResponse::new(status(599)).body("text/plain", "x")),
            respond(ProxyResponse::new(StatusCode::NO_CONTENT).header("x-a", "1")),
            NetworkRule::transform([HeaderTransform::new()]),
            respond(ProxyResponse::new(StatusCode::OK).header("content-type", "text/html")),
            NetworkRule::forward("https://p/ingress/")
                .when(RequestMatch::new().query_value(Matcher::regex("."))),
        ] {
            let debug = format!("{good:?}");
            assert!(!rejected(good), "{debug}");
        }
    }

    // @lat: [[tests#vercel-sandbox#Network policies serialize to the wire shape]]
    #[test]
    fn network_policies_serialize_to_the_wire_shape() {
        assert_eq!(
            Value::from(to_json(&NetworkPolicy::AllowAll).unwrap()),
            json!({ "mode": "allow-all" })
        );
        assert_eq!(
            Value::from(to_json(&NetworkPolicy::DenyAll).unwrap()),
            json!({ "mode": "deny-all" })
        );
        assert_eq!(
            Value::from(to_json(&CustomNetworkPolicy::new().into()).unwrap()),
            json!({ "allow": {} })
        );

        let matching = RequestMatch::new()
            .path(Matcher::starts_with("/v1/"))
            .method(Method::POST)
            .query(Matcher::exact("stream"), Matcher::regex("^(true|false)$"))
            .header(
                Matcher::exact("authorization"),
                Matcher::starts_with("Bearer "),
            )
            .header_key(Matcher::exact("x-only-key"));
        let policy = CustomNetworkPolicy::new()
            .allow("example.com")
            .rule(
                "api.example.com",
                NetworkRule::transform([
                    HeaderTransform::new()
                        .header("Authorization", "Bearer secret")
                        .header("X-Trace", "one"),
                    HeaderTransform::new().header("X-Trace", "two"),
                ])
                .when(matching.clone()),
            )
            .rule(
                "api.example.com",
                NetworkRule::forward("https://forward-proxy.internal/ingress/")
                    .when(matching.clone()),
            )
            .rule(
                "api.example.com",
                NetworkRule::inject_headers([("X-Fallback", "fallback")]),
            )
            .rule(
                "api.example.com",
                NetworkRule::respond(
                    ProxyResponse::new(StatusCode::FORBIDDEN)
                        .header("X-Policy", "blocked")
                        .body("application/json", r#"{"error":"forbidden"}"#),
                )
                .when(matching),
            )
            .allow("example.com")
            .allow_subnet("10.0.0.0/8")
            .deny_subnet("10.1.0.0/16")
            .into();
        let matched = json!({
            "path": { "startsWith": "/v1/" },
            "method": ["POST"],
            "queryString": [{ "key": { "exact": "stream" }, "value": { "regex": "^(true|false)$" } }],
            "headers": [
                { "key": { "exact": "authorization" }, "value": { "startsWith": "Bearer " } },
                { "key": { "exact": "x-only-key" } },
            ],
        });
        assert_eq!(
            Value::from(to_json(&policy).unwrap()),
            json!({
                "allow": {
                    "example.com": [],
                    "api.example.com": [
                        {
                            "match": matched,
                            "transform": [
                                { "headers": { "Authorization": "Bearer secret", "X-Trace": "one" } },
                                { "headers": { "X-Trace": "two" } },
                            ],
                        },
                        { "match": matched, "forwardURL": "https://forward-proxy.internal/ingress/" },
                        { "transform": [{ "headers": { "X-Fallback": "fallback" } }] },
                        {
                            "match": matched,
                            "response": {
                                "statusCode": 403,
                                "headers": { "X-Policy": "blocked" },
                                "body": r#"{"error":"forbidden"}"#,
                                "contentType": "application/json",
                            },
                        },
                    ],
                },
                "subnets": { "allow": ["10.0.0.0/8"], "deny": ["10.1.0.0/16"] },
            })
        );
        let only_denied = CustomNetworkPolicy::new().deny_subnet("10.0.0.0/8").into();
        assert_eq!(
            Value::from(to_json(&only_denied).unwrap()),
            json!({ "allow": {}, "subnets": { "deny": ["10.0.0.0/8"] } })
        );

        // Injected header values are secrets.
        let debug = format!("{policy:?}");
        assert!(
            debug.contains("Authorization") && !debug.contains("Bearer secret"),
            "{debug}"
        );
    }

    fn parsed(value: Value) -> NetworkPolicyInfo {
        parse_info(value).unwrap_or(NetworkPolicyInfo::Unknown)
    }

    fn custom(value: Value) -> CustomNetworkPolicyInfo {
        match parsed(value) {
            NetworkPolicyInfo::Custom(info) => info,
            other => panic!("{other:?}"),
        }
    }

    // @lat: [[tests#vercel-sandbox#Network policies read back in every reported shape]]
    #[test]
    fn network_policies_read_back_in_every_reported_shape() {
        use MatchDimension::{Headers, Method, Path, Query};

        assert_eq!(
            parsed(json!({ "mode": "allow-all" })),
            NetworkPolicyInfo::AllowAll
        );
        assert_eq!(
            parsed(json!({ "mode": "deny-all", "extra": 1 })),
            NetworkPolicyInfo::DenyAll
        );
        assert_eq!(
            parsed(json!({ "mode": "default-allow" })),
            NetworkPolicyInfo::AllowAll
        );
        assert_eq!(
            parsed(json!({ "mode": "default-deny" })),
            NetworkPolicyInfo::DenyAll
        );

        let info = custom(json!({
            "mode": "custom",
            "allowedDomains": ["example.com", "api.example.com", "example.com"],
            "allowedCIDRs": ["10.0.0.0/8"],
            "deniedCIDRs": ["10.1.0.0/16"],
            "injectionRules": [
                {
                    "domain": "api.example.com",
                    "headerNames": ["Authorization", "X-Trace"],
                    "matchDimensions": ["path", "method", "queryString", "headers"],
                },
                { "domain": "headers.example.com", "headers": { "X-Fallback": "<redacted>" } },
            ],
            "forwardingRules": [
                { "domain": "fwd.example.com", "forwardUrl": "https://proxy/", "matchDimensions": ["query"] },
            ],
            "responseRules": [
                { "domain": "api.example.com", "statusCode": 403, "matchDimensions": ["path"] },
            ],
        }));
        let mut header_rule = HeaderRuleInfo::new(
            "api.example.com",
            vec!["Authorization".into(), "X-Trace".into()],
        );
        header_rule.matches = vec![Path, Method, Query, Headers];
        let mut forward_rule = ForwardRuleInfo::new("fwd.example.com", "https://proxy/");
        forward_rule.matches = vec![Query];
        let mut response_rule = ResponseRuleInfo::new("api.example.com", StatusCode::FORBIDDEN);
        response_rule.matches = vec![Path];
        let mut expected = CustomNetworkPolicyInfo::new();
        expected.allowed_domains = vec![
            "example.com".into(),
            "api.example.com".into(),
            "headers.example.com".into(),
            "fwd.example.com".into(),
        ];
        expected.allowed_subnets = Some(vec!["10.0.0.0/8".into()]);
        expected.denied_subnets = Some(vec!["10.1.0.0/16".into()]);
        expected.header_rules = vec![
            header_rule,
            HeaderRuleInfo::new("headers.example.com", vec!["X-Fallback".into()]),
        ];
        expected.forward_rules = vec![forward_rule];
        expected.response_rules = vec![response_rule];
        assert_eq!(info, expected);
        let info = custom(json!({
            "mode": "custom",
            "forwardRules": [{ "domain": "a", "forwardURL": "https://p/" }],
        }));
        assert_eq!(
            info.forward_rules,
            [ForwardRuleInfo::new("a", "https://p/")]
        );
        assert_eq!(info.allowed_subnets, None);

        // The authored shape, echoed back: a domain map or a domain list.
        let info = custom(json!({
            "allow": { "example.com": [], "api.example.com": [{ "forwardURL": "https://p/" }] },
            "subnets": { "deny": ["10.0.0.0/8"] },
        }));
        assert_eq!(info.allowed_domains, ["api.example.com", "example.com"]);
        assert_eq!(
            (info.allowed_subnets, info.denied_subnets),
            (None, Some(vec!["10.0.0.0/8".into()]))
        );
        let info = custom(json!({ "mode": "custom", "allow": ["example.com"] }));
        assert_eq!(info.allowed_domains, ["example.com"]);

        // What the API may add is kept as unknown or merged, not refused.
        let info = custom(json!({
            "mode": "custom",
            "forwardRules": null,
            "forwardingRules": [{ "domain": "a", "forwardURL": null, "forwardUrl": "https://p/" }],
            "injectionRules": [{ "domain": "b", "headers": { "X-Old": "" }, "headerNames": ["X-New"] }],
            "responseRules": [
                { "domain": "c", "statusCode": 700, "matchDimensions": ["body", "query", "queryString", "cookies"] },
            ],
        }));
        assert_eq!(
            info.forward_rules,
            [ForwardRuleInfo::new("a", "https://p/")]
        );
        assert_eq!(info.header_rules[0].header_names, ["X-New"]);
        assert_eq!(info.response_rules[0].status.as_u16(), 700);
        assert_eq!(
            info.response_rules[0].matches,
            [MatchDimension::Unknown, Query]
        );

        for unreadable in [
            json!("allow-all"),
            json!({}),
            json!({ "mode": "allow-some" }),
            json!({ "mode": "custom", "injectionRules": [{ "domain": "a", "headerNames": "X" }] }),
            json!({ "mode": "custom", "injectionRules": [{ "headerNames": [] }] }),
            json!({ "mode": "custom", "responseRules": [{ "domain": "a", "statusCode": "403" }] }),
            json!({ "mode": "custom", "responseRules": [{ "domain": "a", "statusCode": 1000 }] }),
            json!({ "mode": "custom", "forwardRules": [{ "domain": "a" }] }),
            json!({ "mode": "custom", "allowedDomains": "example.com" }),
            json!({ "allow": { "example.com": {} } }),
            json!({ "subnets": ["10.0.0.0/8"] }),
        ] {
            assert_eq!(
                parsed(unreadable.clone()),
                NetworkPolicyInfo::Unknown,
                "{unreadable}"
            );
        }
    }
}
