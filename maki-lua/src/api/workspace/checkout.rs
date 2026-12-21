use std::fs::{self, File};
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf, absolute};

use maki_storage::paths::normalize_path;
use rustix::fs::{Mode, OFlags, open};
use thiserror::Error;

use crate::api::fs::path_text;

pub(crate) const GIT_ENTRY: &str = ".git";
pub(crate) const GITDIR_PREFIX: &str = "gitdir:";
pub(crate) const COMMONDIR: &str = "commondir";
pub(crate) const MAX_GIT_PATH_BYTES: u64 = 4096;
pub(crate) const GIT_PATH_TOO_LARGE: &str = "Git path file exceeds the byte limit";
pub(crate) const NOT_A_FILE: &str = "path is not a regular file";
pub(crate) const IN_PROJECT: &str = "is in the project";
const INVALID_GIT_POINTER: &str = "checkout has an invalid Git directory pointer";
const LINK_TO_NOWHERE: &str = "is a link to a missing target";

#[derive(Debug, Error)]
pub(crate) enum Error {
    #[error("maki cannot {what} {}: {source}", .path.display())]
    Path {
        what: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    #[error("the artifact directory {} {}", .0.display(), IN_PROJECT)]
    ArtifactInProject(PathBuf),
    #[error("{} {}, so it cannot hold a private directory", .0.display(), IN_PROJECT)]
    PrivateInProject(PathBuf),
}

impl Error {
    pub(crate) fn path<'a>(
        what: &'static str,
        path: &'a Path,
    ) -> impl FnOnce(io::Error) -> Self + 'a {
        move |source| Self::Path {
            what,
            path: path.to_owned(),
            source,
        }
    }
}

/// [`path_text`] whose error names the path.
pub(crate) fn path_string(path: PathBuf) -> Result<String, Error> {
    path_text(path.clone()).map_err(Error::path("use", &path))
}

pub(crate) fn inside_checkout(path: &Path, project: &Path, denied: &[PathBuf]) -> bool {
    path.starts_with(project) || denied.iter().any(|dir| path.starts_with(dir))
}

fn resolve_dir(dir: &Path) -> Result<PathBuf, Error> {
    absolute(dir)
        .and_then(|dir| resolve_missing(&dir))
        .map_err(Error::path("resolve", dir))
}

/// Resolves {project} and every {denied} dir, missing tails included, so that
/// neither a link nor a relative spelling lets a path inside them through.
pub(crate) fn resolve_checkout(
    project: &Path,
    denied: &[PathBuf],
) -> Result<(PathBuf, Vec<PathBuf>), Error> {
    let denied = denied
        .iter()
        .map(|dir| resolve_dir(dir))
        .collect::<Result<_, _>>()?;
    Ok((resolve_dir(project)?, denied))
}

/// Reads at most {max_bytes} of a regular file without following it into a
/// FIFO or device, which could block forever.
pub(crate) fn limited_text(
    path: &Path,
    max_bytes: u64,
    too_large: &'static str,
) -> io::Result<String> {
    let file = File::from(open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(ErrorKind::InvalidData, NOT_A_FILE));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("{too_large} ({max_bytes} bytes)"),
        ));
    }
    String::from_utf8(bytes).map_err(|error| io::Error::new(ErrorKind::InvalidData, error))
}

pub(crate) fn git_directory(entry: &Path) -> io::Result<PathBuf> {
    if fs::metadata(entry)?.is_dir() {
        return Ok(entry.to_owned());
    }
    let text = limited_text(entry, MAX_GIT_PATH_BYTES, GIT_PATH_TOO_LARGE)?;
    let pointed = text
        .trim()
        .strip_prefix(GITDIR_PREFIX)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| io::Error::other(INVALID_GIT_POINTER))?;
    Ok(normalize_path(
        &entry.parent().unwrap_or(entry).join(pointed),
    ))
}

pub(crate) fn checkout_root(cwd: &Path) -> Result<PathBuf, Error> {
    for dir in cwd.ancestors() {
        let git = dir.join(GIT_ENTRY);
        match fs::metadata(&git) {
            Ok(_) => return Ok(dir.to_owned()),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(source) => return Err(Error::path("examine", &git)(source)),
        }
    }
    Ok(cwd.to_owned())
}

pub(crate) fn canonical_checkout_root(cwd: &Path) -> Result<PathBuf, Error> {
    let resolved = cwd.canonicalize().map_err(Error::path("resolve", cwd))?;
    checkout_root(&resolved)
}

/// Canonicalizes the longest existing prefix of {path} and appends the rest.
/// A dangling link on the way is an error, because its target could be made
/// later inside the checkout.
pub(crate) fn resolve_missing(path: &Path) -> io::Result<PathBuf> {
    let mut existing = path;
    let mut missing = Vec::new();
    loop {
        match existing.canonicalize() {
            Ok(mut resolved) => {
                for name in missing.into_iter().rev() {
                    resolved.push(name);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                match fs::symlink_metadata(existing) {
                    Ok(_) => {
                        return Err(io::Error::new(
                            ErrorKind::NotFound,
                            format!("{} {LINK_TO_NOWHERE}", existing.display()),
                        ));
                    }
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
                let Some(name) = existing.file_name() else {
                    return Err(error);
                };
                missing.push(name);
                let Some(parent) = existing.parent() else {
                    return Err(error);
                };
                existing = parent;
            }
            Err(error) => return Err(error),
        }
    }
}

/// {root} resolved, refused inside the checkout root of {cwd} or a {denied} dir.
pub(crate) fn artifact_root(root: &Path, cwd: &Path, denied: &[PathBuf]) -> Result<PathBuf, Error> {
    let (cwd, denied) = resolve_checkout(cwd, denied)?;
    let project = checkout_root(&cwd)?;
    let resolved = resolve_dir(root)?;
    if inside_checkout(&resolved, &project, &denied) {
        return Err(Error::ArtifactInProject(resolved));
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::slice;

    use tempfile::tempdir;
    use test_case::test_case;

    use super::{Error, GIT_ENTRY, LINK_TO_NOWHERE, artifact_root};

    const MISSING_TAIL: &str = "missing/artifacts";

    #[test]
    fn a_missing_artifact_tail_resolves_under_its_canonical_parent() {
        let (base, project) = (tempdir().unwrap(), tempdir().unwrap());
        let alias = base.path().join("alias");
        let real = base.path().join("real");
        fs::create_dir(&real).unwrap();
        symlink(&real, &alias).unwrap();
        let resolved = artifact_root(&alias.join(MISSING_TAIL), project.path(), &[]).unwrap();
        assert_eq!(resolved, real.canonicalize().unwrap().join(MISSING_TAIL));
    }

    #[test_case(false ; "inside_the_project")]
    #[test_case(true ; "inside_a_denied_dir")]
    fn an_artifact_root_in_the_checkout_is_refused(denied: bool) {
        let (project, protected) = (tempdir().unwrap(), tempdir().unwrap());
        let project = project.path().canonicalize().unwrap();
        let protected = protected.path().canonicalize().unwrap();
        let inside = if denied { &protected } else { &project };
        let result = artifact_root(
            &inside.join(MISSING_TAIL),
            &project,
            slice::from_ref(&protected),
        );
        assert!(matches!(result, Err(Error::ArtifactInProject(path)) if path.starts_with(inside)));
    }

    #[test]
    fn an_artifact_root_beside_a_subdirectory_cwd_is_refused() {
        let project = tempdir().unwrap();
        let project = project.path().canonicalize().unwrap();
        fs::create_dir(project.join(GIT_ENTRY)).unwrap();
        let cwd = project.join("sub");
        fs::create_dir(&cwd).unwrap();
        let result = artifact_root(&project.join(MISSING_TAIL), &cwd, &[]);
        assert!(
            matches!(result, Err(Error::ArtifactInProject(path)) if path.starts_with(&project))
        );
    }

    enum Dangling {
        Root,
        Project,
        Denied,
    }

    #[test_case(Dangling::Root ; "through_the_root")]
    #[test_case(Dangling::Project ; "through_the_project")]
    #[test_case(Dangling::Denied ; "through_a_denied_dir")]
    fn a_dangling_link_on_the_way_is_refused(dangling: Dangling) {
        let (base, project) = (tempdir().unwrap(), tempdir().unwrap());
        let link = base.path().join("link");
        symlink(base.path().join("nowhere"), &link).unwrap();
        let through_link = link.join(MISSING_TAIL);
        let outside = base.path().join("artifacts");
        let (root, project, denied) = match dangling {
            Dangling::Root => (&through_link, project.path(), Vec::new()),
            Dangling::Project => (&outside, through_link.as_path(), Vec::new()),
            Dangling::Denied => (&outside, project.path(), vec![through_link.clone()]),
        };
        let error = artifact_root(root, project, &denied).unwrap_err();
        assert!(error.to_string().contains(LINK_TO_NOWHERE), "{error}");
    }
}
