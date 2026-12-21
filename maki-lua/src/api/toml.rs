use maki_lua_macro::{lua_fn, lua_table};
use mlua::{Lua, LuaSerdeExt, Result as LuaResult, Value};
use toml::Table;

use super::util::pair::{Pair, try_pair};

/// Parse a TOML document into Lua tables. Arrays use one-based indices.
/// Parse errors omit the source text so a malformed settings file cannot
/// expose its values in a diagnostic.
///
/// @param text string TOML document.
/// @return (table?, string?) Parsed document or nil and an error.
/// @example
/// local config = assert(maki.toml.decode("[worker]\nenabled = true"))
/// print(config.worker.enabled)
#[lua_fn]
fn decode(lua: &Lua, text: String) -> LuaResult<Pair<Value>> {
    let table = try_pair!(text.parse::<Table>().map_err(|_| "invalid TOML document"));
    Ok((Some(lua.to_value(&table)?), None))
}

lua_table! {
    /// Read TOML configuration.
    "maki.toml" => pub(crate) fn create_toml_table(), DOCS [
        decode,
    ]
}
