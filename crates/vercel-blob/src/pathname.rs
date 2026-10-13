//! Pathname validation and blob URL helpers.

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use reqwest::Url;

use crate::{Access, Error, Result};

/// The longest pathname the service accepts, in characters.
pub(crate) const MAX_PATHNAME_LENGTH: usize = 950;

/// Host suffix of direct blob URLs.
const BLOB_HOST_SUFFIX: &str = "blob.vercel-storage.com";

/// Rejects pathnames that would be refused or could never be read back,
/// before sending anything. Applies to every write (put, copy target,
/// folders, multipart).
///
/// Beyond the other SDKs' checks (non-empty, length, `//`), this rejects
/// `.`/`..` segments (see [`reject_dot_segments`]) and control characters:
/// the service stores both, but the CDN answers `400 Not a valid path` for
/// control characters (C0, DEL and C1; verified live), so such a blob could
/// be written but never downloaded.
pub(crate) fn validate(pathname: &str) -> Result<()> {
    if pathname.is_empty() {
        return Err(Error::invalid_input("pathname is required"));
    }
    if pathname.chars().count() > MAX_PATHNAME_LENGTH {
        return Err(Error::invalid_input(format!(
            "pathname is too long, maximum length is {MAX_PATHNAME_LENGTH}"
        )));
    }
    if pathname.contains("//") {
        return Err(Error::invalid_input(
            "pathname cannot contain \"//\", please encode it if needed",
        ));
    }
    if pathname.chars().any(char::is_control) {
        return Err(Error::invalid_input(
            "pathname cannot contain control characters: such blobs cannot be downloaded",
        ));
    }
    reject_dot_segments(pathname)
}

/// Rejects `.` and `..` segments. URL parsers and the service itself resolve
/// them (`a/../b` is treated as `b`), so such a pathname addresses a
/// *different* blob: a `head` or `delete` of `dir/../file.txt` acts on
/// `file.txt` (verified live). Applies to writes and to every target.
pub(crate) fn reject_dot_segments(pathname: &str) -> Result<()> {
    if pathname
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return Err(Error::invalid_input(
            "pathname cannot contain `.` or `..` segments: they resolve to a different blob",
        ));
    }
    Ok(())
}

/// `true` if the raw path of a URL string has a dot segment, including the
/// escaped forms (`%2e`, `.%2e`, ...) that URL parsers also resolve. Checked
/// before parsing, since parsing silently rewrites the path to another blob.
///
/// Mirrors the URL standard's handling of the input: leading and trailing C0
/// controls and spaces are trimmed and tabs and newlines removed anywhere (so
/// `.\n.` is `..`), and in `http(s)` URLs `\\` separates like `/`, including
/// right after the host.
pub(crate) fn raw_url_has_dot_segment(raw: &str) -> bool {
    let cleaned: String = raw
        .trim_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let after_scheme = cleaned
        .split_once("://")
        .map_or(cleaned.as_str(), |(_, rest)| rest);
    // The authority ends at the first `/`, `\\`, `?` or `#`; a path only
    // follows the separators.
    let Some(start) = after_scheme.find(['/', '\\', '?', '#']) else {
        return false;
    };
    let rest = after_scheme.get(start..).unwrap_or_default();
    if rest.starts_with(['?', '#']) {
        return false;
    }
    let path = rest.split(['?', '#']).next().unwrap_or_default();
    path.split(['/', '\\']).any(|segment| {
        let segment = segment.to_ascii_lowercase().replace("%2e", ".");
        segment == "." || segment == ".."
    })
}

/// `true` if `value` is an absolute HTTP(S) URL rather than a pathname.
/// Schemes are case-insensitive (RFC 3986), so `HTTPS://` counts.
pub(crate) fn is_url(value: &str) -> bool {
    ["https://", "http://"].iter().any(|scheme| {
        value
            .get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    })
}

/// `true` if `url` points at a Vercel Blob store (`*.blob.vercel-storage.com`).
pub(crate) fn is_blob_host(url: &Url) -> bool {
    url.host_str().is_some_and(|host| {
        host.len() > BLOB_HOST_SUFFIX.len()
            && host
                .to_ascii_lowercase()
                .strip_suffix(BLOB_HOST_SUFFIX)
                .is_some_and(|rest| rest.ends_with('.'))
    })
}

/// The access level encoded in a blob URL's host
/// (`<store>.<access>.blob.vercel-storage.com`), if it names one.
pub(crate) fn access_from_url(url: &Url) -> Option<Access> {
    if !is_blob_host(url) {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    match host.split('.').nth(1)? {
        "public" => Some(Access::Public),
        "private" => Some(Access::Private),
        _ => None,
    }
}

/// The store id embedded in a read-write token
/// (`vercel_blob_rw_<storeId>_<secret>`), if it is a valid host label.
pub(crate) fn store_id(token: &str) -> Option<&str> {
    token
        .split('_')
        .nth(3)
        .filter(|id| !id.is_empty() && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'))
}

/// What `encodeURIComponent` escapes: everything but ASCII alphanumerics and
/// `-_.!~*'()`. The Blob service builds blob URLs this way, one `/`-separated
/// segment at a time, so ours match its URLs (and CDN cache keys) exactly.
/// It also keeps `%` and `\` literal instead of an escape or a separator.
pub(crate) const URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

/// Encodes a pathname for a URL path: each `/`-separated segment is escaped,
/// only real separators stay `/`.
///
/// `.` and `..` segments are rejected: URL parsers normalise them away (even
/// when escaped as `%2e`), so such a URL could never address the blob.
pub(crate) fn encode_path(pathname: &str) -> Result<String> {
    reject_dot_segments(pathname)?;
    let segments: Vec<String> = pathname
        .split('/')
        .map(|segment| utf8_percent_encode(segment, URI_COMPONENT).to_string())
        .collect();
    Ok(segments.join("/"))
}

/// The pathname a blob URL addresses: its path, percent-decoded, without the
/// leading `/`; the inverse of [`encode_path`].
pub(crate) fn pathname_of(url: &Url) -> String {
    let path = url.path().trim_start_matches('/');
    percent_decode_str(path).decode_utf8_lossy().into_owned()
}

/// `https://<storeId>.<access>.blob.vercel-storage.com/<pathname>`.
pub(crate) fn blob_url(store_id: &str, pathname: &str, access: Access) -> Result<Url> {
    // Built from the already-encoded path so the parser cannot reinterpret it
    // (`Url::set_path` keeps `%XX` and turns `\` into `/`).
    let path = encode_path(pathname.trim_start_matches('/'))?;
    let url = Url::parse(&format!(
        "https://{store_id}.{}.{BLOB_HOST_SUFFIX}/{path}",
        access.as_str()
    ))
    .map_err(|_| Error::invalid_input("invalid store id"))?;
    let expected = format!("{store_id}.{}.{BLOB_HOST_SUFFIX}", access.as_str());
    if !url
        .host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case(&expected))
    {
        return Err(Error::invalid_input("invalid store id"));
    }
    Ok(url)
}

/// Sets `key=value` in the query, replacing any existing value.
pub(crate) fn set_query(url: &mut Url, key: &str, value: &str) {
    let others: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| k != key)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let mut pairs = url.query_pairs_mut();
    pairs.clear();
    for (k, v) in &others {
        pairs.append_pair(k, v);
    }
    pairs.append_pair(key, value);
}

/// The download variant of a blob URL (`?download=1`).
pub(crate) fn download_url(url: &Url) -> String {
    let mut url = url.clone();
    set_query(&mut url, "download", "1");
    url.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    // @lat: [[tests#vercel-blob#Pathnames that cannot be read back are rejected]]
    #[test]
    fn validates_pathnames() {
        validate("a/b.txt").unwrap();
        validate(&"é".repeat(MAX_PATHNAME_LENGTH)).unwrap();
        // Readable live: dots inside names, escaped dots, format characters.
        for ok in [
            "a/.hidden",
            "a/..b",
            "trailing.",
            "%2e%2e/x",
            "a\u{200B}b",
            "a\u{FEFF}b",
            "folder/",
        ] {
            validate(ok).unwrap();
        }
        for bad in [
            String::new(),
            "a//b".into(),
            "x".repeat(951),
            "dot/../parent.txt".into(),
            "dot/./current.txt".into(),
            "..".into(),
            "line\nbreak.txt".into(),
            "tab\t.txt".into(),
            "nul\0.txt".into(),
            "del\x7f.txt".into(),
            "nel\u{85}.txt".into(),
        ] {
            assert!(
                matches!(validate(&bad), Err(Error::InvalidInput(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn extracts_store_id() {
        assert_eq!(store_id("vercel_blob_rw_abc123_secret"), Some("abc123"));
        assert_eq!(store_id("vercel_blob_rw"), None);
        assert_eq!(store_id("vercel_blob_rw__secret"), None);
        assert_eq!(store_id("vercel_blob_rw_a/b_secret"), None);
    }

    #[test]
    fn builds_blob_urls() {
        let url = blob_url("abc", "/dir/my file#1.txt", Access::Private).unwrap();
        assert_eq!(
            url.as_str(),
            "https://abc.private.blob.vercel-storage.com/dir/my%20file%231.txt"
        );
        assert_eq!(
            download_url(&url),
            "https://abc.private.blob.vercel-storage.com/dir/my%20file%231.txt?download=1"
        );
        assert!(blob_url("a/b", "x", Access::Public).is_err());
    }

    // @lat: [[tests#vercel-blob#Pathnames map to URLs literally]]
    #[test]
    fn pathnames_map_to_urls_literally() {
        let url = |p: &str| blob_url("abc", p, Access::Public).unwrap();
        // Literal `%` and `\` must not become an escape or a separator.
        assert_eq!(url("a%20b.txt").path(), "/a%2520b.txt");
        assert_eq!(url("a\\b.txt").path(), "/a%5Cb.txt");
        assert_eq!(url("dir/q?x=1#y.txt").path(), "/dir/q%3Fx%3D1%23y.txt");
        assert_eq!(url("plus+sign.txt").path(), "/plus%2Bsign.txt");
        for pathname in [
            "a%20b.txt",
            "a\\b.txt",
            "dir/sub dir/hello world.txt",
            "naïve/ü€😀.txt",
            "q?x=1#frag.txt",
            "plus+sign & ampersand=.txt",
            "brackets[1]{2}|^`.txt",
            "trailing/",
        ] {
            let built = url(pathname);
            assert_eq!(pathname_of(&built), pathname, "round trip of {pathname:?}");
            assert_eq!(built.query(), None, "{pathname:?} leaked into the query");
            assert_eq!(
                built.fragment(),
                None,
                "{pathname:?} leaked into the fragment"
            );
        }
        for dots in ["a/../b", "./a", "a/.", ".."] {
            assert!(matches!(
                blob_url("abc", dots, Access::Public),
                Err(Error::InvalidInput(_))
            ));
        }
    }

    /// Whatever the detector accepts must keep its path through parsing: the
    /// parser resolves nothing it did not reject.
    #[test]
    fn accepted_urls_keep_their_segments() {
        let base = "https://s.public.blob.vercel-storage.com";
        let fragments = ["/", "\\", ".", "%2e", "%2E", "\t", "\n", "a", "?", "#"];
        // Every path of up to four fragments.
        let mut paths = vec![String::new()];
        for _ in 0..4 {
            paths = paths
                .iter()
                .flat_map(|p| fragments.iter().map(move |f| format!("{p}{f}")))
                .collect();
            for path in &paths {
                let raw = format!("{base}{path}");
                let Ok(url) = Url::parse(&raw) else { continue };
                if raw_url_has_dot_segment(&raw) {
                    continue;
                }
                // Count non-empty segments before and after parsing. Characters
                // before the first separator still belong to the host.
                let cleaned: String = path.chars().filter(|c| !matches!(c, '\t' | '\n')).collect();
                let raw_path = match cleaned.find(['/', '\\', '?', '#']) {
                    Some(i) if cleaned.get(i..).is_some_and(|r| r.starts_with(['/', '\\'])) => {
                        cleaned
                            .get(i..)
                            .unwrap_or_default()
                            .split(['?', '#'])
                            .next()
                            .unwrap_or_default()
                    }
                    _ => "",
                };
                let expected = raw_path
                    .split(['/', '\\'])
                    .filter(|s| !s.is_empty())
                    .count();
                let parsed = url.path().split('/').filter(|s| !s.is_empty()).count();
                assert_eq!(
                    parsed,
                    expected,
                    "{raw:?} was rewritten to {:?}",
                    url.path()
                );
            }
        }
    }

    #[test]
    fn detects_dot_segments_in_raw_urls() {
        let dotted = |raw: &str| raw_url_has_dot_segment(raw);
        assert!(dotted(
            "https://s.public.blob.vercel-storage.com/dot/../parent.txt"
        ));
        assert!(dotted("https://s.public.blob.vercel-storage.com/a/./b"));
        assert!(dotted(
            "https://s.public.blob.vercel-storage.com/a/%2E%2e/b"
        ));
        assert!(dotted("https://s.public.blob.vercel-storage.com/a/.%2e/b"));
        assert!(dotted("https://s.public.blob.vercel-storage.com/a\\..\\b"));
        // Backslashes right after the host, and characters the parser drops.
        assert!(dotted(
            "https://s.public.blob.vercel-storage.com\\..\\parent.txt"
        ));
        assert!(dotted(
            "https://s.public.blob.vercel-storage.com\\p\\..\\parent.txt"
        ));
        assert!(dotted(
            "https://s.public.blob.vercel-storage.com/p/.\n./parent.txt"
        ));
        assert!(dotted(
            "https://s.public.blob.vercel-storage.com/p/%2\te/parent.txt"
        ));
        assert!(dotted(" https://s.public.blob.vercel-storage.com/p/.. "));
        assert!(!dotted("https://s.public.blob.vercel-storage.com?x=/../y"));
        assert!(!dotted("https://s.public.blob.vercel-storage.com#/../y"));
        assert!(!dotted(
            "https://s.public.blob.vercel-storage.com/a/..b/.hidden"
        ));
        assert!(!dotted(
            "https://s.public.blob.vercel-storage.com/%252e%252e/x"
        ));
        assert!(!dotted(
            "https://s.public.blob.vercel-storage.com/a?next=../b"
        ));
        assert!(!dotted("https://s.public.blob.vercel-storage.com"));
    }

    #[test]
    fn decodes_url_paths() {
        let parsed =
            Url::parse("https://s.public.blob.vercel-storage.com/dir/hello%20world%E2%82%AC.txt")
                .unwrap();
        assert_eq!(pathname_of(&parsed), "dir/hello world€.txt");
    }

    #[test]
    fn recognises_blob_hosts() {
        let host = |u: &str| is_blob_host(&Url::parse(u).unwrap());
        assert!(host("https://abc.public.blob.vercel-storage.com/a"));
        assert!(host("https://ABC.Private.Blob.Vercel-Storage.com/a"));
        assert!(!host("https://blob.vercel-storage.com/a"));
        assert!(!host("https://evilblob.vercel-storage.com/a"));
        assert!(!host("https://abc.blob.vercel-storage.com.evil.com/a"));
        assert!(!host("http://127.0.0.1:8080/a"));
    }

    #[test]
    fn infers_access_from_urls() {
        let access = |u: &str| access_from_url(&Url::parse(u).unwrap());
        assert_eq!(
            access("https://s.private.blob.vercel-storage.com/a"),
            Some(Access::Private)
        );
        assert_eq!(
            access("https://S.PUBLIC.blob.vercel-storage.com/a"),
            Some(Access::Public)
        );
        assert_eq!(access("https://s.other.blob.vercel-storage.com/a"), None);
        assert_eq!(access("https://s.private.example.com/a"), None);
    }

    #[test]
    fn set_query_replaces_existing_values() {
        let mut url = Url::parse("https://h/p?download=0&x=1").unwrap();
        set_query(&mut url, "download", "1");
        assert_eq!(url.as_str(), "https://h/p?x=1&download=1");
    }
}
