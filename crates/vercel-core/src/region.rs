//! Vercel regions, as the services that place resources take them.

use crate::env::Env;

/// Where a service places a new resource, such as a Drive or a sandbox.
///
/// `&str` and `String` convert into [`Region::Id`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Region {
    /// A region id, such as `"sfo1"`.
    Id(String),
    /// The region of the current Vercel Function (`VERCEL_REGION` in the
    /// client's context), when it runs on Vercel; otherwise no region is
    /// sent and the API places the resource.
    Current,
}

impl Region {
    /// The environment variable [`Region::Current`] reads.
    pub const ENV_VAR: &'static str = "VERCEL_REGION";

    /// The region id to send: the id itself, or for [`Region::Current`]
    /// `VERCEL_REGION` from `env`, if set.
    pub fn resolve(&self, env: &Env) -> Option<String> {
        match self {
            Self::Id(id) => Some(id.clone()),
            Self::Current => env.get(Self::ENV_VAR).map(Into::into),
        }
    }
}

impl From<&str> for Region {
    fn from(id: &str) -> Self {
        Self::Id(id.to_owned())
    }
}

impl From<String> for Region {
    fn from(id: String) -> Self {
        Self::Id(id)
    }
}
