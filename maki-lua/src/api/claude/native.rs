use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

use maki_lua_macro::{lua_fn, lua_table};
use mlua::{Lua, Result as LuaResult, Table};

use super::launch::{self, Launch};
use super::{HOME_STATE_PREFIX, home_state_prefix__doc};
use crate::api::fs::{blocking, path_text};
use crate::api::util::pair::{Pair, pair, try_pair};
use crate::api::workspace::checkout::{Error as CheckoutError, path_string};
use crate::plugin_permissions::PluginPermissions;

/// Report credentials that a coding worker could read from its shell environment.
/// @param env table Child environment.
/// @return (string?) Reason to refuse the coding call.
#[lua_fn]
fn shell_secret_problem(_lua: &Lua, env: HashMap<String, String>) -> LuaResult<Option<String>> {
    Ok(launch::shell_secret_problem(&env))
}

/// Existing home state and temporary copies that must be hidden from workers.
/// @param home string Home directory.
/// @return (table?, string?) State filenames, or nil and the error.
#[lua_fn(guard = FsRead)]
async fn home_state_files(_lua: Lua, home: PathBuf) -> LuaResult<Pair<Vec<String>>> {
    Ok(pair(
        blocking(move || {
            let entries = match fs::read_dir(&home) {
                Ok(entries) => entries,
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
                Err(error) => return Err(CheckoutError::path("list", &home)(error)),
            };
            let mut files = Vec::new();
            for entry in entries {
                let entry = entry.map_err(CheckoutError::path("list", &home))?;
                let name = entry.file_name();
                if name
                    .as_encoded_bytes()
                    .starts_with(HOME_STATE_PREFIX.as_bytes())
                {
                    files.push(
                        path_text(name.into())
                            .map_err(CheckoutError::path("use", &entry.path()))?,
                    );
                }
            }
            Ok(files)
        })
        .await?,
    ))
}

/// Find what a Claude Code launch from {cwd} must protect and where its private
/// files can go, and check the files Claude Code reads whatever its setting
/// sources say: user, project and local settings, and the global config's
/// `env` and project `allowedTools`. A fallback scratch base is created with
/// mode 0700 when TMPDIR is unusable, even when `conflicts` is not empty.
///
/// `configured` and the `CLAUDE_CONFIG_DIR` in {environ} must be exactly what
/// the child gets: set the child's `CLAUDE_CONFIG_DIR` to a non-empty
/// `configured`, else leave the inherited one. An empty value counts as
/// unset, so drop an empty `CLAUDE_CONFIG_DIR` from the child's environment.
/// {environ} must also carry the parent's `TMPDIR`, which picks the scratch
/// base. The `allowedTools` check covers {cwd} and its ancestors, so pass
/// the original checkout, not a snapshot of it. `denied` also holds a
/// worktree's or submodule's external Git directory.
/// @param environ table Parent environment variables, `TMPDIR` included.
/// @param configured string? Explicit config directory.
/// @param cwd string Session directory: the original checkout, not a snapshot.
/// @return (table?, string?) `config_dir` (the config directory Claude Code reads), `denied` (protected checkout directories), `scratch_base` and `conflicts` (one line per refused file or key, empty when none), or nil and the error.
#[lua_fn(guard = [FsRead, FsWrite])]
async fn prepare_launch(
    lua: Lua,
    environ: HashMap<String, String>,
    configured: Option<PathBuf>,
    cwd: PathBuf,
) -> LuaResult<Pair<Table>> {
    let Launch {
        config_dir,
        denied,
        scratch_base,
        conflicts,
    } = try_pair!(blocking(move || launch::prepare_launch(&environ, configured, &cwd)).await?);
    let result = lua.create_table()?;
    result.set("config_dir", try_pair!(path_string(config_dir)))?;
    result.set(
        "denied",
        try_pair!(
            denied
                .into_iter()
                .map(path_string)
                .collect::<Result<Vec<_>, _>>()
        ),
    )?;
    result.set("scratch_base", try_pair!(path_string(scratch_base)))?;
    result.set("conflicts", conflicts)?;
    Ok((Some(result), None))
}

lua_table! {
    /// Claude Code launch checks: the files Claude Code reads whatever its
    /// setting sources say, the shell environment of a coding worker, and
    /// the home state to hide from it. Linux only. On other systems the
    /// table holds only `unsupported`, a message string, and
    /// `home_state_prefix`.
    ///
    /// ```lua
    /// local launch, err = maki.claude.prepare_launch(maki.uv.os_environ(), nil, cwd)
    /// if not launch then
    ///   return { llm_output = err, is_error = true }
    /// end
    /// if #launch.conflicts > 0 then
    ///   return { llm_output = table.concat(launch.conflicts, "\n"), is_error = true }
    /// end
    /// ```
    "maki.claude" => pub(super) fn create_claude_fns(perms: &PluginPermissions), DOCS [
        shell_secret_problem, home_state_files(perms), prepare_launch(perms),
        manual home_state_prefix,
    ]
}

#[cfg(test)]
mod tests {
    use std::fs;

    use mlua::{Lua, ObjectLike, Value as LuaValue};
    use tempfile::tempdir;
    use test_case::test_case;

    use super::{HOME_STATE_PREFIX, create_claude_fns};
    use crate::plugin_permissions::{Permission, PluginPermissions};
    use crate::test_support::runtime;

    #[test_case("home_state_files", Permission::FsRead ; "home_state_requires_read")]
    #[test_case("prepare_launch", Permission::FsRead ; "prepare_launch_requires_read")]
    #[test_case("prepare_launch", Permission::FsWrite ; "prepare_launch_requires_write")]
    fn claude_helpers_enforce_permissions(name: &str, permission: Permission) {
        let lua = Lua::new();
        let mut permissions = PluginPermissions::trusted();
        permissions.set(permission, false);
        let table = create_claude_fns(&lua, &permissions).unwrap();
        let error = runtime()
            .block_on(table.call_async_function::<LuaValue>(name, ()))
            .unwrap_err();
        assert!(error.to_string().contains(permission.manifest_key()));
    }

    #[test]
    fn home_state_files_include_temporary_copies() {
        let home = tempdir().unwrap();
        let names =
            ["", ".backup", ".tmp.42.random"].map(|suffix| format!("{HOME_STATE_PREFIX}{suffix}"));
        for name in &names {
            fs::write(home.path().join(name), "state").unwrap();
        }
        fs::write(home.path().join("unrelated"), "other").unwrap();
        let lua = Lua::new();
        let table = create_claude_fns(&lua, &PluginPermissions::trusted()).unwrap();
        let (found, error): (Option<Vec<String>>, Option<String>) = runtime()
            .block_on(table.call_async_function("home_state_files", home.path()))
            .unwrap();
        assert_eq!(error, None);
        let mut found = found.unwrap();
        found.sort();
        assert_eq!(found, names);
    }
}
