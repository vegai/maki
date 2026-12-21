use std::fs::{self, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::{Mutex, OnceLock, PoisonError};

use maki_lua_macro::{lua_class, lua_fn};
use maki_storage::permissions::PRIVATE_DIR_MODE;
use mlua::{Error as LuaError, Lua, Result as LuaResult, UserDataFields, UserDataRefMut};
use rustix::io::Errno;
use rustix::process::{Pid, geteuid, test_kill_process};
use tempfile::TempDir;
use tracing::{debug, warn};

use super::checkout::{Error, inside_checkout, path_string, resolve_checkout};
use crate::api::fs::{blocking, path_text};
use crate::api::util::pair::{Pair, pair};
use crate::runtime::off_thread;

const DIR_PREFIX: &str = "maki-private.";
const OWNER_SEPARATOR: char = '-';
const PID_NAMESPACE: &str = "/proc/self/ns/pid";
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";

/// Removes its directory on `close`, or when dropped. The drop calls no Lua,
/// so it is safe inside a GC sweep, and on a runtime thread it leaves the
/// removal to the blocking pool.
pub(crate) struct PrivateDir {
    dir: Option<TempDir>,
    pub(crate) path: String,
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            off_thread(move || drop(dir));
        }
    }
}

/// Remove the directory and everything in it. A directory that is already
/// gone, and extra calls, count as success. The handle lets go of the
/// directory even when removal fails, so the error names what is left.
/// @return (boolean?, string?) True, or nil and the error.
#[lua_fn]
async fn close(_lua: Lua, mut this: UserDataRefMut<PrivateDir>) -> LuaResult<Pair<bool>> {
    let dir = this.dir.take();
    drop(this);
    let Some(dir) = dir else {
        return Ok((Some(true), None));
    };
    let removed = blocking(move || {
        let path = dir.keep();
        match fs::remove_dir_all(&path) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                Err(format!("maki cannot remove {}: {error}", path.display()))
            }
            _ => Ok(true),
        }
    })
    .await?;
    Ok(pair(removed))
}

/// Remove the directory only if it is empty, and keep it otherwise. Either
/// way the handle lets go of it, so a later `close` does nothing. A kept
/// directory stays until a later maki of the same boot sweeps it once this
/// maki has exited.
/// @return (string?) The path of a kept directory, or nil once it is gone.
#[lua_fn]
async fn close_empty(_lua: Lua, mut this: UserDataRefMut<PrivateDir>) -> LuaResult<Option<String>> {
    let dir = this.dir.take();
    drop(this);
    let Some(dir) = dir else {
        return Ok(None);
    };
    let kept = blocking(move || {
        let path = dir.keep();
        match fs::remove_dir(&path) {
            Err(error) if error.kind() != ErrorKind::NotFound => Some(path),
            _ => None,
        }
    })
    .await?;
    kept.map(path_text).transpose().map_err(LuaError::external)
}

fn private_dir_fields<F: UserDataFields<PrivateDir>>(fields: &mut F) {
    fields.add_field_method_get("path", |_, this| Ok(this.path.clone()));
}

lua_class! {
    /// A private directory from `maki.workspace.private_dir`. It is removed
    /// on `close()`, and when the handle is garbage collected.
    ///
    /// Fields: `path` (the canonical path, read-only, kept after `close`).
    "maki.workspace.PrivateDir" => PrivateDir, PRIVATE_DIR_DOCS [close, close_empty] fields private_dir_fields
}

/// Private to the user from the moment it exists. Returns the resolved path,
/// because a link on the way to `base` could make a directory inside
/// `project` look like it is outside.
pub(crate) fn create_private_dir(
    base: &Path,
    project: &Path,
    denied: &[PathBuf],
) -> Result<PrivateDir, Error> {
    let (project, denied) = resolve_checkout(project, denied)?;
    let base = base.canonicalize().map_err(Error::path("resolve", base))?;
    if inside_checkout(&base, &project, &denied) {
        return Err(Error::PrivateInProject(base));
    }
    sweep_once(&base);
    let prefix = dir_prefix();
    let mut builder = tempfile::Builder::new();
    builder.prefix(&prefix);
    builder.permissions(Permissions::from_mode(PRIVATE_DIR_MODE));
    let dir = builder
        .tempdir_in(&base)
        .map_err(Error::path("make a private directory in", &base))?;
    let path = dir
        .path()
        .canonicalize()
        .map_err(Error::path("resolve", dir.path()))?;
    if inside_checkout(&path, &project, &denied) {
        return Err(Error::PrivateInProject(path));
    }
    let shown = path_string(path)?;
    Ok(PrivateDir {
        dir: Some(dir),
        path: shown,
    })
}

/// Scope owners to this boot and pid namespace, including on shared temporary filesystems.
fn dir_prefix() -> String {
    if let Some(namespace) = owner_namespace() {
        return format!("{DIR_PREFIX}{namespace}{OWNER_SEPARATOR}{}.", process::id());
    }
    DIR_PREFIX.to_owned()
}

fn owner_namespace() -> Option<&'static str> {
    static OWNER: OnceLock<Option<String>> = OnceLock::new();
    OWNER
        .get_or_init(|| {
            let namespace = fs::metadata(PID_NAMESPACE).ok()?.ino();
            let boot = fs::read_to_string(BOOT_ID).ok()?;
            Some(format!("{}-{namespace}", boot.trim()))
        })
        .as_deref()
}

/// A sweep can take a long time. Run it outside the async threads and scan each
/// base once.
fn sweep_once(base: &Path) {
    static SWEPT: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    let mut swept = SWEPT.lock().unwrap_or_else(PoisonError::into_inner);
    if swept.iter().any(|dir| dir == base) {
        return;
    }
    swept.push(base.to_owned());
    let base = base.to_owned();
    off_thread(move || sweep_dead_owners(&base));
}

/// Removes the private directories in `base` whose maki is gone. A signal
/// can kill maki before the directory's destructor runs. Only the user's own
/// directories from this boot and pid namespace go, and a link is never followed.
fn sweep_dead_owners(base: &Path) {
    let (Ok(entries), Some(namespace)) = (fs::read_dir(base), owner_namespace()) else {
        return;
    };
    let uid = geteuid().as_raw();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(owner) = name
            .to_str()
            .and_then(|name| name.strip_prefix(DIR_PREFIX))
            .and_then(|rest| rest.split_once('.'))
            .and_then(|(owner, _)| owner.rsplit_once(OWNER_SEPARATOR))
            .filter(|(owner_namespace, _)| *owner_namespace == namespace)
            .and_then(|(_, pid)| pid.parse().ok())
            .and_then(Pid::from_raw)
        else {
            continue;
        };
        let path = entry.path();
        let owned =
            fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir() && meta.uid() == uid);
        if !owned || test_kill_process(owner) != Err(Errno::SRCH) {
            continue;
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => debug!(
                path = %path.display(),
                owner = owner.as_raw_nonzero(),
                "workspace: removed a dead maki's private directory"
            ),
            Err(error) => warn!(
                path = %path.display(),
                %error,
                "workspace: could not remove a dead maki's private directory"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::process;

    use tempfile::tempdir;

    use super::{DIR_PREFIX, OWNER_SEPARATOR, owner_namespace, sweep_dead_owners};

    /// A maki killed before its destructor ran leaves its directory behind.
    /// Only the directories of a maki that is gone are swept, in this pid
    /// namespace and boot, where its pid names the same maki. A link to a directory
    /// stays, and so does what it points to.
    #[test]
    fn a_dead_makis_private_dir_is_swept() {
        let base = tempdir().unwrap();
        let mut exited = process::Command::new("true").spawn().unwrap();
        exited.wait().unwrap();
        let namespace = owner_namespace().unwrap();
        let named = |namespace: &str, pid: u32, tail: &str| {
            base.path().join(format!(
                "{DIR_PREFIX}{namespace}{OWNER_SEPARATOR}{pid}.{tail}"
            ))
        };
        let dead = named(namespace, exited.id(), "x");
        let alive = named(namespace, process::id(), "x");
        let elsewhere = named(&format!("{namespace}-other"), exited.id(), "x");
        let (boot, pid_namespace) = namespace.rsplit_once(OWNER_SEPARATOR).unwrap();
        let other_boot = named(&format!("{boot}-other-{pid_namespace}"), exited.id(), "x");
        let other = base.path().join("unrelated");
        let target = tempdir().unwrap();
        for dir in [&dead, &alive, &elsewhere, &other_boot, &other] {
            fs::create_dir(dir).unwrap();
            fs::write(dir.join("mcp.json"), "{}").unwrap();
        }
        let link = named(namespace, exited.id(), "link");
        symlink(target.path(), &link).unwrap();

        sweep_dead_owners(base.path());

        assert!(!dead.exists(), "the dead maki's directory stayed");
        for kept in [&alive, &elsewhere, &other_boot, &other, &link] {
            assert!(kept.exists(), "{kept:?} went");
        }
    }
}
