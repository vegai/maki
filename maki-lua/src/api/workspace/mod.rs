#[cfg(target_os = "linux")]
mod blobs;
#[cfg(target_os = "linux")]
pub(crate) mod checkout;
#[cfg(target_os = "linux")]
mod fd;
#[cfg(target_os = "linux")]
mod native;
#[cfg(target_os = "linux")]
pub(crate) mod private_dir;
#[cfg(target_os = "linux")]
mod snapshot;
#[cfg(target_os = "linux")]
pub(crate) mod source;

use mlua::{Lua, Result as LuaResult, Table};

use crate::docs::FnDoc;
#[cfg(not(target_os = "linux"))]
use crate::docs::{DocKind, ModuleDoc};
use crate::plugin_permissions::PluginPermissions;

#[cfg(target_os = "linux")]
pub(crate) use native::DOCS;

/// SHA-1 and SHA-256 hex lengths. An id names a stage file, and a plugin
/// checks its manifests with the same set.
const OBJECT_ID_LENGTHS: &[usize] = &[40, 64];
#[cfg(not(target_os = "linux"))]
const UNSUPPORTED_SYSTEM: &str = "maki.workspace works only on Linux";

#[allow(non_upper_case_globals)]
const object_id_lengths__doc: FnDoc = FnDoc::value(
    "object_id_lengths",
    "The hex lengths of a Git object id: 40 for SHA-1 and 64 for SHA-256.",
);

#[cfg(not(target_os = "linux"))]
#[allow(non_upper_case_globals)]
const unsupported__doc: FnDoc =
    FnDoc::value("unsupported", "Why this system has no workspace helpers.");

#[cfg(not(target_os = "linux"))]
pub(crate) const DOCS: ModuleDoc = ModuleDoc {
    name: "maki.workspace",
    kind: DocKind::Table,
    desc: UNSUPPORTED_SYSTEM,
    fns: &[unsupported__doc, object_id_lengths__doc],
};

pub(crate) fn create_workspace_table(lua: &Lua, perms: &PluginPermissions) -> LuaResult<Table> {
    #[cfg(target_os = "linux")]
    let table = native::create_workspace_fns(lua, perms)?;
    #[cfg(not(target_os = "linux"))]
    let table = {
        let _ = perms;
        let table = lua.create_table()?;
        table.set(unsupported__doc.name, UNSUPPORTED_SYSTEM)?;
        table
    };
    table.set(object_id_lengths__doc.name, OBJECT_ID_LENGTHS)?;
    Ok(table)
}
