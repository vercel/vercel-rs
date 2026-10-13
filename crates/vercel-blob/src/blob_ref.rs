//! [`BlobRef`]: which blob an operation targets.

use std::fmt;

use reqwest::Url;

use crate::{Error, Folder, HeadBlob, ListBlob, PutBlob, Result};

/// A blob, by URL or by pathname within the store.
///
/// Operations that target an existing blob (`head`, `get`, `delete`, `copy`)
/// accept `impl Into<BlobRef>`, so any of these work:
///
/// ```no_run
/// # async fn run(client: vercel_blob::BlobClient) -> vercel_blob::Result<()> {
/// use vercel_blob::BlobRef;
///
/// let put = client.put("reports/q3.csv", "a,b\n").send().await?;
/// client.head(&put).send().await?; // a previous result
/// client.head("reports/q3.csv").send().await?; // a pathname
/// client.head(put.url.as_str()).send().await?; // a URL string
/// client.head(BlobRef::pathname("https-is-a-folder/x")).send().await?; // never parsed as a URL
/// # Ok(()) }
/// ```
///
/// Strings starting with `http://` or `https://` are URLs, anything else is a
/// pathname; use [`BlobRef::pathname`] for a pathname that looks like a URL.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct BlobRef(Repr);

#[derive(Clone, PartialEq, Eq, Hash)]
enum Repr {
    Url(Url),
    Pathname(String),
    /// A string that looked like a URL but cannot be used; reported on send.
    InvalidUrl {
        raw: String,
        reason: &'static str,
    },
}

/// What a [`BlobRef`] resolves to once validated.
pub(crate) enum Target<'a> {
    Url(&'a Url),
    Pathname(&'a str),
}

impl BlobRef {
    /// A blob by URL.
    pub fn url(url: Url) -> Self {
        Self(Repr::Url(url))
    }

    /// A blob by pathname; never interpreted as a URL.
    pub fn pathname(pathname: impl Into<String>) -> Self {
        Self(Repr::Pathname(pathname.into()))
    }

    /// The URL, if this refers to a blob by URL.
    pub fn as_url(&self) -> Option<&Url> {
        match &self.0 {
            Repr::Url(url) => Some(url),
            _ => None,
        }
    }

    /// The pathname, if this refers to a blob by pathname.
    pub fn as_pathname(&self) -> Option<&str> {
        match &self.0 {
            Repr::Pathname(pathname) => Some(pathname),
            _ => None,
        }
    }

    /// Validates the reference.
    pub(crate) fn target(&self) -> Result<Target<'_>> {
        match &self.0 {
            Repr::Url(url) => Ok(Target::Url(url)),
            Repr::Pathname(pathname) if pathname.is_empty() => {
                Err(Error::invalid_input("url or pathname is required"))
            }
            Repr::Pathname(pathname) => {
                crate::pathname::reject_dot_segments(pathname)?;
                Ok(Target::Pathname(pathname))
            }
            Repr::InvalidUrl { raw, reason } => Err(Error::invalid_input(format!(
                "invalid blob URL {raw}: {reason}"
            ))),
        }
    }

    /// The value the API accepts for `url=` / `urls`: the URL or the pathname.
    pub(crate) fn wire_value(&self) -> Result<String> {
        Ok(match self.target()? {
            Target::Url(url) => url.as_str().to_owned(),
            Target::Pathname(pathname) => pathname.to_owned(),
        })
    }
}

/// The URL that makes browsers save a blob instead of displaying it: its URL
/// with `download=1`, which the CDN answers with `Content-Disposition:
/// attachment`. Like `getDownloadUrl` in `@vercel/blob`.
///
/// Results already have it (`put.download_url`, `head.download_url`, ...);
/// this is for a URL you stored. Other query parameters are kept, and applying
/// it twice changes nothing. A download URL is itself a target for `get`,
/// `head`, `copy` and `delete`.
///
/// A private blob's download URL still needs the store's token, so a browser
/// cannot open it directly: serve it through your app instead, where
/// `client.get(..)` streams it with the same `Content-Disposition`.
///
/// ```
/// let url = vercel_blob::download_url("https://store.public.blob.vercel-storage.com/q3.csv?v=2")?;
/// assert_eq!(url, "https://store.public.blob.vercel-storage.com/q3.csv?v=2&download=1");
/// # Ok::<(), vercel_blob::Error>(())
/// ```
///
/// # Errors
///
/// [`Error::InvalidInput`] for a pathname (a URL needs the store's host:
/// use the `download_url` of a `head` result), an invalid URL, or a URL
/// outside Vercel Blob.
pub fn download_url(blob: impl Into<BlobRef>) -> Result<String> {
    let blob = blob.into();
    match blob.target()? {
        Target::Url(url) if crate::pathname::is_blob_host(url) => {
            Ok(crate::pathname::download_url(url))
        }
        Target::Url(_) => Err(Error::invalid_input(
            "the URL does not point to a Vercel Blob store",
        )),
        Target::Pathname(_) => Err(Error::invalid_input(
            "a download URL needs the blob's URL, not its pathname; use the `download_url` of a `head` result",
        )),
    }
}

impl fmt::Debug for BlobRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Repr::Url(url) => f.debug_tuple("Url").field(&url.as_str()).finish(),
            Repr::Pathname(pathname) => f.debug_tuple("Pathname").field(pathname).finish(),
            Repr::InvalidUrl { raw, .. } => f.debug_tuple("InvalidUrl").field(raw).finish(),
        }
    }
}

impl fmt::Display for BlobRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Repr::Url(url) => f.write_str(url.as_str()),
            Repr::Pathname(raw) | Repr::InvalidUrl { raw, .. } => f.write_str(raw),
        }
    }
}

impl From<String> for BlobRef {
    fn from(value: String) -> Self {
        if crate::pathname::is_url(&value) {
            // Parsing would resolve `..` to another blob; refuse instead.
            if crate::pathname::raw_url_has_dot_segment(&value) {
                return Self(Repr::InvalidUrl {
                    raw: value,
                    reason: "its path has `.` or `..` segments, which resolve to a different blob",
                });
            }
            match Url::parse(&value) {
                Ok(url) => Self(Repr::Url(url)),
                Err(_) => Self(Repr::InvalidUrl {
                    raw: value,
                    reason: "it does not parse",
                }),
            }
        } else {
            Self(Repr::Pathname(value))
        }
    }
}

impl From<&str> for BlobRef {
    fn from(value: &str) -> Self {
        Self::from(value.to_owned())
    }
}

impl From<&String> for BlobRef {
    fn from(value: &String) -> Self {
        Self::from(value.as_str())
    }
}

impl From<Url> for BlobRef {
    fn from(url: Url) -> Self {
        Self::url(url)
    }
}

impl From<&Url> for BlobRef {
    fn from(url: &Url) -> Self {
        Self::url(url.clone())
    }
}

impl From<&BlobRef> for BlobRef {
    fn from(value: &BlobRef) -> Self {
        value.clone()
    }
}

macro_rules! from_result {
    ($($ty:ty),*) => {$(
        impl From<&$ty> for BlobRef {
            fn from(value: &$ty) -> Self {
                Self::from(value.url.as_str())
            }
        }
        impl From<$ty> for BlobRef {
            fn from(value: $ty) -> Self {
                Self::from(value.url)
            }
        }
    )*};
}
from_result!(PutBlob, HeadBlob, ListBlob, Folder);

impl From<&crate::GetBlob> for BlobRef {
    /// The downloaded blob, e.g. to `delete` it while keeping the body.
    fn from(download: &crate::GetBlob) -> Self {
        Self::from(download.url())
    }
}

#[cfg(feature = "blocking")]
impl From<&crate::blocking::GetBlob> for BlobRef {
    fn from(download: &crate::blocking::GetBlob) -> Self {
        Self::from(download.url())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_strings() {
        let url = BlobRef::from("https://s.public.blob.vercel-storage.com/a.txt");
        assert!(url.as_url().is_some());
        assert_eq!(BlobRef::from("dir/a.txt").as_pathname(), Some("dir/a.txt"));
        assert_eq!(
            BlobRef::pathname("https://looks-like-a-url").as_pathname(),
            Some("https://looks-like-a-url")
        );
        assert!(matches!(
            BlobRef::from("https://bad host/x").target(),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            BlobRef::from("").target(),
            Err(Error::InvalidInput(_))
        ));
    }

    // @lat: [[tests#vercel-blob#Targets never resolve to a different blob]]
    #[test]
    fn targets_never_resolve_to_a_different_blob() {
        for dotted in [
            BlobRef::from("https://s.private.blob.vercel-storage.com/p/dot/../parent.txt"),
            BlobRef::from("https://s.private.blob.vercel-storage.com/p/%2e%2e/parent.txt"),
            BlobRef::from("p/dot/../parent.txt"),
            BlobRef::pathname("p/./x.txt"),
        ] {
            let err = dotted.target().map(|_| ()).unwrap_err();
            assert!(
                err.to_string().contains("different blob"),
                "{dotted:?}: {err}"
            );
        }
        // Dots inside names are ordinary characters.
        BlobRef::from("https://s.public.blob.vercel-storage.com/p/..b/.hidden")
            .target()
            .unwrap();
    }

    #[test]
    fn converts_results() {
        let put = PutBlob::new(
            "https://s.public.blob.vercel-storage.com/a.txt",
            "https://s.public.blob.vercel-storage.com/a.txt?download=1",
            "a.txt",
            "text/plain",
            "inline",
        );
        assert_eq!(BlobRef::from(&put).to_string(), put.url);
        assert_eq!(BlobRef::from(&put).wire_value().unwrap(), put.url);
    }
}
