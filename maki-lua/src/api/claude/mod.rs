#[cfg(target_os = "linux")]
mod checks;
#[cfg(target_os = "linux")]
mod launch;
#[cfg(target_os = "linux")]
mod native;

use mlua::{Lua, Result as LuaResult, Table};

use crate::docs::FnDoc;
#[cfg(not(target_os = "linux"))]
use crate::docs::{DocKind, ModuleDoc};
use crate::plugin_permissions::PluginPermissions;

#[cfg(target_os = "linux")]
pub(crate) use native::DOCS;

const HOME_STATE_PREFIX: &str = ".claude.json";
#[cfg(not(target_os = "linux"))]
const UNSUPPORTED_SYSTEM: &str = "maki.claude works only on Linux";

#[allow(non_upper_case_globals)]
const home_state_prefix__doc: FnDoc = FnDoc::value(
    "home_state_prefix",
    "The name prefix of Claude Code's state files in the home directory, \
including the temporary copies it writes next to them.",
);

#[cfg(not(target_os = "linux"))]
#[allow(non_upper_case_globals)]
const unsupported__doc: FnDoc = FnDoc::value(
    "unsupported",
    "Why this system has no Claude Code launch checks.",
);

#[cfg(not(target_os = "linux"))]
pub(crate) const DOCS: ModuleDoc = ModuleDoc {
    name: "maki.claude",
    kind: DocKind::Table,
    desc: UNSUPPORTED_SYSTEM,
    fns: &[unsupported__doc, home_state_prefix__doc],
};

pub(crate) fn create_claude_table(lua: &Lua, perms: &PluginPermissions) -> LuaResult<Table> {
    #[cfg(target_os = "linux")]
    let table = native::create_claude_fns(lua, perms)?;
    #[cfg(not(target_os = "linux"))]
    let table = {
        let _ = perms;
        let table = lua.create_table()?;
        table.set(unsupported__doc.name, UNSUPPORTED_SYSTEM)?;
        table
    };
    table.set(home_state_prefix__doc.name, HOME_STATE_PREFIX)?;
    Ok(table)
}
