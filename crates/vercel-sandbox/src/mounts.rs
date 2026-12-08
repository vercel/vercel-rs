//! Validating and serializing a sandbox's Drive mounts.

use serde_json::{Map, Value};
use vercel_drives::DriveMount;

use crate::{Error, Result};

const MAX_MOUNTS: usize = 4;
const MAX_PATH_LEN: usize = 256;
const RESERVED_PATHS: [&str; 2] = ["/run/cell", "/run/vercel/share"];

// @lat: [[sandbox#Wire Protocol#Sandbox Bodies]]
/// The `mounts` object for `mounts`, which a sandbox in `project_id` and
/// (when one was asked for) `region` can mount.
pub(crate) fn serialize(
    mounts: &[(String, DriveMount)],
    project_id: &str,
    region: Option<&str>,
) -> Result<Map<String, Value>> {
    if mounts.len() > MAX_MOUNTS {
        return Err(Error::invalid_input(format!(
            "a sandbox can mount at most {MAX_MOUNTS} Drives"
        )));
    }
    let paths = mounts
        .iter()
        .map(|(path, _)| canonical_path(path))
        .collect::<Result<Vec<_>>>()?;
    for (index, left) in paths.iter().enumerate() {
        for right in &paths[index + 1..] {
            if left == right || is_ancestor(left, right) || is_ancestor(right, left) {
                return Err(Error::invalid_input(format!(
                    "Drive mount paths {left:?} and {right:?} overlap"
                )));
            }
        }
    }

    let mut serialized = Map::new();
    let mut names: Vec<&str> = Vec::new();
    let mut drive_region: Option<&str> = None;
    for (path, (_, mount)) in paths.into_iter().zip(mounts) {
        let name = mount.name();
        if names.contains(&name) {
            return Err(Error::invalid_input(format!(
                "Drive {name:?} can be mounted only once"
            )));
        }
        names.push(name);
        if let Some(drive_project) = mount.project_id()
            && project_id.starts_with("prj_")
            && drive_project != project_id
        {
            return Err(Error::invalid_input(format!(
                "Drive {name:?} belongs to project {drive_project:?}, not the sandbox's \
                 project {project_id:?}"
            )));
        }
        if let Some(this) = mount.region() {
            if drive_region.is_some_and(|other| other != this) {
                return Err(Error::invalid_input(
                    "all mounted Drives must be in the same region",
                ));
            }
            drive_region = Some(this);
        }
        serialized.insert(
            path,
            Value::Object(Map::from_iter([
                ("drive".to_owned(), Value::from(name)),
                ("mode".to_owned(), Value::from(mount.mode().as_str())),
            ])),
        );
    }
    if let (Some(region), Some(drive_region)) = (region, drive_region)
        && region != drive_region
    {
        return Err(Error::invalid_input(format!(
            "sandbox region {region:?} does not match Drive region {drive_region:?}"
        )));
    }
    Ok(serialized)
}

fn canonical_path(path: &str) -> Result<String> {
    let invalid = |why: &str| Error::invalid_input(format!("Drive mount path {path:?} {why}"));
    if !path.starts_with('/') {
        return Err(invalid("must be absolute"));
    }
    if path.contains('\0') {
        return Err(invalid("cannot contain NUL characters"));
    }
    let mut canonical = String::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(invalid("cannot contain `..` components")),
            part => {
                canonical.push('/');
                canonical.push_str(part);
            }
        }
    }
    if canonical.is_empty() {
        return Err(invalid("cannot be the filesystem root"));
    }
    if canonical.chars().count() > MAX_PATH_LEN {
        return Err(invalid("is longer than 256 characters"));
    }
    if RESERVED_PATHS.contains(&canonical.as_str()) {
        return Err(invalid("is reserved"));
    }
    Ok(canonical)
}

fn is_ancestor(ancestor: &str, path: &str) -> bool {
    path.strip_prefix(ancestor)
        .is_some_and(|rest| rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_canonical() {
        assert_eq!(
            canonical_path("//data/./cache/").ok(),
            Some("/data/cache".into())
        );
        for bad in [
            "data",
            "/",
            "/./",
            "/a/../b",
            "/run/cell",
            "/run/vercel/share/",
        ] {
            assert!(canonical_path(bad).is_err(), "{bad}");
        }
        assert!(canonical_path(&format!("/{}", "a".repeat(255))).is_ok());
        assert!(canonical_path(&format!("/{}", "a".repeat(256))).is_err());
    }

    #[test]
    fn ancestors_are_whole_components() {
        assert!(is_ancestor("/data", "/data/cache"));
        assert!(!is_ancestor("/data", "/database"));
        assert!(!is_ancestor("/data", "/data"));
    }
}
