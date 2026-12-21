use std::env;
use std::time::{SystemTime, UNIX_EPOCH};

use maki_lua_macro::{lua_fn, lua_table};
use mlua::{Lua, Result as LuaResult, Table};

use crate::plugin_permissions::PluginPermissions;

/// Return the current working directory as an absolute path. Like `vim.uv.cwd`.
///
/// @return (string?) Current working directory, or nil if it cannot be determined.
/// @example
/// local cwd = maki.uv.cwd()
/// if cwd then print("working in: " .. cwd) end
#[lua_fn(guard = FsRead)]
fn cwd(_lua: &Lua) -> LuaResult<Option<String>> {
    Ok(env::current_dir()
        .ok()
        .and_then(|p| p.to_str().map(String::from)))
}

/// Return the current user's home directory. Like `vim.uv.os_homedir`.
///
/// @return (string?) Home directory path, or nil if it cannot be determined.
/// @example
/// local home = maki.uv.os_homedir() -- e.g. "/home/user"
#[lua_fn(guard = FsRead)]
fn os_homedir(_lua: &Lua) -> LuaResult<Option<String>> {
    Ok(maki_storage::paths::home().and_then(|p| p.to_str().map(String::from)))
}

/// Look up the environment variable {name}. Like `vim.uv.os_getenv`.
/// Returns nil when the variable is not set.
///
/// @param name string Name of the environment variable.
/// @param inherited boolean? When true, ignore values loaded from global and project `.env` files.
/// @return (string?) Variable value, or nil if not set.
/// @example
/// local editor = maki.uv.os_getenv("EDITOR") or "vi"
#[lua_fn(guard = Env)]
fn os_getenv(_lua: &Lua, name: String, inherited: Option<bool>) -> LuaResult<Option<String>> {
    Ok(if inherited.unwrap_or(false) {
        maki_config::inherited_env(&name)
    } else {
        env::var(&name).ok()
    })
}

/// Return every environment variable as a `{ NAME = value }` table, like
/// `vim.uv.os_environ`. Variables whose name or value is not UTF-8 are left
/// out.
///
/// @param inherited boolean? When true, omit variables loaded from .env files.
/// @return (table) Environment variables, with the name as the key.
/// @example
/// for name in pairs(maki.uv.os_environ()) do print(name) end
#[lua_fn(guard = Env)]
fn os_environ(lua: &Lua, inherited: Option<bool>) -> LuaResult<Table> {
    lua.create_table_from(env::vars_os().filter_map(|(name, value)| {
        let name = name.into_string().ok()?;
        if inherited.unwrap_or(false) && maki_config::inherited_env(&name).is_none() {
            return None;
        }
        Some((name, value.into_string().ok()?))
    }))
}

/// Return the wall clock time since the Unix epoch. Like
/// `vim.uv.gettimeofday`.
///
/// @return (integer, integer) Seconds, and the microseconds within that second.
/// @example
/// local sec, usec = maki.uv.gettimeofday()
/// local now_ms = sec * 1000 + usec // 1000
#[lua_fn]
fn gettimeofday(_lua: &Lua) -> LuaResult<(u64, u32)> {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    Ok((since_epoch.as_secs(), since_epoch.subsec_micros()))
}

lua_table! {
    /// System and environment utilities, modelled after `vim.uv`.
    ///
    /// Provides access to the working directory, home directory, environment
    /// variables and the wall clock. None of these functions throw.
    ///
    /// Filesystem location queries (`cwd`, `os_homedir`) need `fs_read`, while
    /// `os_getenv` and `os_environ` read the process environment, which can
    /// hold secrets, so they need `env`.
    ///
    /// ```lua
    /// local home = maki.uv.os_homedir()
    /// ```
    "maki.uv" => pub(crate) fn create_uv_table(perms: &PluginPermissions), DOCS [
        cwd(perms), os_homedir(perms), os_getenv(perms), os_environ(perms), gettimeofday,
    ]
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use std::env;

    use mlua::{Function, Lua, Result as LuaResult, Table};

    use super::create_uv_table;
    use crate::plugin_permissions::PluginPermissions;

    const PERMISSION_DENIED: &str = "permission denied: 'env'";

    fn os_environ_with(perms: &PluginPermissions) -> LuaResult<HashMap<String, String>> {
        let lua = Lua::new();
        let table = create_uv_table(&lua, perms)?;
        table
            .get::<Function>("os_environ")?
            .call::<Table>(())?
            .pairs::<String, String>()
            .collect()
    }

    #[test]
    fn os_environ_returns_the_utf8_process_environment() {
        let expected: HashMap<String, String> = env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .collect();
        assert!(!expected.is_empty());
        assert_eq!(
            os_environ_with(&PluginPermissions::trusted()).unwrap(),
            expected
        );
    }

    #[test]
    fn os_environ_needs_the_env_permission() {
        let error = os_environ_with(&PluginPermissions::denied()).unwrap_err();
        assert!(error.to_string().contains(PERMISSION_DENIED), "{error}");
    }
}
