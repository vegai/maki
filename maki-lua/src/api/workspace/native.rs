use std::fmt::{self, Write};
use std::io::{Error as IoError, ErrorKind};
use std::ops::RangeInclusive;
use std::path::{Component, Path, PathBuf};

use maki_lua_macro::{lua_fn, lua_table};
use mlua::{Error as LuaError, Lua, LuaString, Result as LuaResult, Table, Value as LuaValue};
use rustix::fs::{AtFlags, CWD, FileType, statat};
use rustix::io::Errno;
use unicode_general_category::{GeneralCategory, get_general_category};

use super::checkout::{
    Error as CheckoutError, GIT_ENTRY, artifact_root, canonical_checkout_root, git_directory,
    path_string,
};
use super::fd::directory;
use super::private_dir::{PrivateDir, create_private_dir};
use super::{blobs, object_id_lengths__doc, snapshot, source::Source};
use crate::api::fs::blocking;
use crate::api::util::pair::{Pair, pair, try_pair};
use crate::plugin_permissions::PluginPermissions;

const OWNER_EXECUTE: u32 = 0o100;
const BMP_LIMIT: u32 = 0xffff;
const MAX_UTF8_BYTES: usize = 4;
const VARIATION_SELECTORS: &[RangeInclusive<u32>] = &[
    0x180b..=0x180d,
    0x180f..=0x180f,
    0xfe00..=0xfe0f,
    0xe0100..=0xe01ef,
];
/// Characters that draw nothing although their category usually draws: the
/// combining grapheme joiner, Khmer inherent vowels, the Hangul fillers and
/// the blank Braille pattern.
const BLANK_CHARACTERS: &[RangeInclusive<u32>] = &[
    0x034f..=0x034f,
    0x115f..=0x1160,
    0x17b4..=0x17b5,
    0x2800..=0x2800,
    0x3164..=0x3164,
    0xffa0..=0xffa0,
];

fn is_printable(character: char) -> bool {
    if character.is_ascii() {
        return !character.is_control();
    }
    let code = u32::from(character);
    !matches!(
        get_general_category(character),
        GeneralCategory::Control
            | GeneralCategory::Format
            | GeneralCategory::Surrogate
            | GeneralCategory::PrivateUse
            | GeneralCategory::Unassigned
            | GeneralCategory::LineSeparator
            | GeneralCategory::ParagraphSeparator
            | GeneralCategory::SpaceSeparator
    ) && !BLANK_CHARACTERS
        .iter()
        .chain(VARIATION_SELECTORS)
        .any(|range| range.contains(&code))
}

fn escape_bytes(escaped: &mut String, bytes: &[u8], shell: bool) -> fmt::Result {
    if shell {
        escaped.push_str("'$'");
    }
    for byte in bytes {
        write!(escaped, "\\{byte:03o}")?;
    }
    if shell {
        escaped.push_str("''");
    }
    Ok(())
}

/// Quote a path for Bash or escape invisible characters for display.
/// @param text string Raw path bytes.
/// @param shell boolean? Emit a Bash-quoted path.
/// @return (string) Escaped path.
#[lua_fn]
fn escape_path(lua: &Lua, text: LuaString, shell: Option<bool>) -> LuaResult<LuaString> {
    let shell = shell == Some(true);
    let bytes = text.as_bytes();
    let mut escaped = String::with_capacity(bytes.len());
    if shell {
        escaped.push('\'');
    }
    let mut previous: Option<char> = None;
    for chunk in bytes.utf8_chunks() {
        for character in chunk.valid().chars() {
            let visible = is_printable(character);
            if character.is_ascii() && character.is_control() {
                escape_bytes(&mut escaped, &[character as u8], shell)
                    .map_err(LuaError::external)?;
            } else if visible
                || previous.is_some_and(|base| !base.is_ascii())
                    && VARIATION_SELECTORS
                        .iter()
                        .any(|range| range.contains(&u32::from(character)))
            {
                match (character, shell) {
                    ('\'', true) => escaped.push_str("'\\''"),
                    ('\\', false) => escaped.push_str("\\\\"),
                    _ => escaped.push(character),
                }
            } else if shell {
                escape_bytes(
                    &mut escaped,
                    character.encode_utf8(&mut [0; MAX_UTF8_BYTES]).as_bytes(),
                    true,
                )
                .map_err(LuaError::external)?;
            } else {
                let code = u32::from(character);
                if code <= BMP_LIMIT {
                    write!(escaped, "\\u{code:04x}")
                } else {
                    write!(escaped, "\\U{code:08x}")
                }
                .map_err(LuaError::external)?;
            }
            previous = visible.then_some(character);
        }
        if !chunk.invalid().is_empty() {
            escape_bytes(&mut escaped, chunk.invalid(), shell).map_err(LuaError::external)?;
            previous = None;
        }
    }
    if shell {
        escaped.push('\'');
    }
    lua.create_string(escaped)
}

/// Resolve the checkout's Git directory, for example to share a lock across
/// worktree spellings. Pass an absolute path: a relative one resolves
/// against maki's process directory, not the session's.
/// @param project string Absolute checkout directory or one of its subdirectories.
/// @return (string?, string?) Git directory, or nil and the error.
#[lua_fn(guard = FsRead)]
async fn project_git_dir(_lua: Lua, project: PathBuf) -> LuaResult<Pair<String>> {
    Ok(pair(
        blocking(move || {
            let git = canonical_checkout_root(&project)?.join(GIT_ENTRY);
            git_directory(&git)
                .map_err(CheckoutError::path("read", &git))
                .and_then(path_string)
        })
        .await?,
    ))
}

/// Move Git metadata out of a stopped worker's snapshot and restore its
/// trusted root pointer. Embedded repositories are quarantined with their
/// configs disabled. Directory links are not followed. Pass absolute paths:
/// a relative one resolves against maki's process directory, not the
/// session's.
/// @param snapshot string Absolute snapshot directory.
/// @param quarantine string Absolute private directory for preserved metadata.
/// @param git string Absolute trusted artifact repository.
/// @param prune_links boolean Remove escaping links before the worker starts.
/// @return (table?, string?) Metadata and repository paths, or nil and the error.
#[lua_fn(guard = FsWrite)]
async fn sanitize_git(
    lua: Lua,
    snapshot: PathBuf,
    quarantine: PathBuf,
    git: PathBuf,
    prune_links: bool,
) -> LuaResult<Pair<Table>> {
    let result =
        blocking(move || snapshot::sanitize_snapshot(&snapshot, &quarantine, &git, prune_links))
            .await?;
    let paths = try_pair!(result);
    let result = lua.create_table()?;
    result.set("git_metadata", paths.git_metadata)?;
    result.set("repositories", paths.repositories)?;
    result.set("private_files", paths.private_files)?;
    result.set("dropped_links", paths.dropped_links)?;
    Ok((Some(result), None))
}

/// Unpack a `git cat-file --batch` output file into private stage files.
/// Pass absolute paths: a relative one resolves against maki's process
/// directory, not the session's.
/// @param batch string Absolute path of the batch output file.
/// @param stage string Absolute path of the stage directory.
/// @param hashes table Requested object ids in batch order.
/// @return (boolean?, string?) True, or nil and the error.
#[lua_fn(guard = FsWrite)]
async fn unpack_blobs(
    _lua: Lua,
    batch: PathBuf,
    stage: PathBuf,
    hashes: Vec<String>,
) -> LuaResult<Pair<bool>> {
    Ok(pair(
        blocking(move || {
            blobs::unpack(&batch, &stage, &hashes)
                .map(|()| true)
                .map_err(|error| {
                    format!(
                        "maki cannot unpack {} into {}: {error}",
                        batch.display(),
                        stage.display()
                    )
                })
        })
        .await?,
    ))
}

/// Resolve an artifact root, including a missing tail, outside the checkout
/// that holds {cwd} and outside every {denied} dir. A link to a missing
/// target on the way to any of the paths fails the call, because the target
/// could be made later inside the checkout. Pass absolute paths: a relative
/// one resolves against maki's process directory, not the session's.
/// @param root string Absolute artifact root.
/// @param cwd string Absolute session directory.
/// @param denied table Absolute protected checkout directories.
/// @return (string?, string?) Resolved path, or nil and the error.
#[lua_fn(guard = FsRead)]
async fn resolve_root(
    _lua: Lua,
    root: PathBuf,
    cwd: PathBuf,
    denied: Vec<PathBuf>,
) -> LuaResult<Pair<String>> {
    Ok(pair(
        blocking(move || artifact_root(&root, &cwd, &denied).and_then(path_string)).await?,
    ))
}

/// Inspect import targets in one call. Missing entries are false. Pass
/// absolute paths: a relative one resolves against maki's process directory,
/// not the session's.
/// @param paths table Absolute checkout file paths.
/// @return (table?, string?) Regular and owner-executable flags, or nil and an I/O error.
#[lua_fn(guard = FsRead)]
async fn checkout_files(lua: Lua, paths: Vec<PathBuf>) -> LuaResult<Pair<Table>> {
    let values = try_pair!(
        blocking(move || paths
            .iter()
            .map(|path| checkout_status(path))
            .collect::<Result<Vec<_>, _>>())
        .await?
    );
    let values = values
        .into_iter()
        .map(|meta| match meta {
            Some((regular, executable)) => lua
                .create_table_from([("regular", regular), ("executable", executable)])
                .map(LuaValue::Table),
            None => Ok(LuaValue::Boolean(false)),
        })
        .collect::<LuaResult<Vec<_>>>()?;
    Ok((Some(lua.create_sequence_from(values)?), None))
}

fn checkout_status(path: &Path) -> Result<Option<(bool, bool)>, CheckoutError> {
    match checkout_file(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error)
            if error.kind() == ErrorKind::NotADirectory
                || error.raw_os_error() == Some(Errno::LOOP.raw_os_error()) =>
        {
            Ok(Some((false, false)))
        }
        Err(error) => Err(CheckoutError::path("examine", path)(error)),
    }
}

/// The regular and owner-executable flags of {path}. Its parents are opened
/// without following links, so a linked parent fails with `ELOOP` instead of
/// reporting a file outside the checkout.
fn checkout_file(path: &Path) -> Result<(bool, bool), IoError> {
    let name = path.file_name().ok_or(Errno::INVAL)?;
    let mut dir = directory(&CWD, if path.has_root() { "/" } else { "." })?;
    for component in path.parent().into_iter().flat_map(Path::components) {
        if component != Component::RootDir {
            dir = directory(&dir, component.as_os_str())?;
        }
    }
    let stat = statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    let regular = FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile;
    Ok((regular, regular && stat.st_mode & OWNER_EXECUTE != 0))
}

/// Make a directory that only the user can use, under {base} and outside the
/// checkout. Its name carries this maki's boot, pid namespace and pid, so a
/// later maki of the same boot sweeps the directories of a maki that died
/// before removing them. A link to a missing target on the way to {project}
/// or a {denied} dir fails the call. Pass absolute paths: a relative one
/// resolves against maki's process directory, not the session's.
/// @param base string Absolute parent directory outside the checkout.
/// @param project string Absolute checkout root.
/// @param denied table Absolute other protected checkout directories.
/// @return (maki.workspace.PrivateDir?, string?) Handle, whose `path` field holds the canonical path, or nil and the error.
#[lua_fn(guard = FsWrite)]
async fn private_dir(
    _lua: Lua,
    base: PathBuf,
    project: PathBuf,
    denied: Vec<PathBuf>,
) -> LuaResult<Pair<PrivateDir>> {
    Ok(pair(
        blocking(move || create_private_dir(&base, &project, &denied)).await?,
    ))
}

/// Pin a directory for the read-only tools of a CLI session or worker.
/// Pass the returned handle to `turn:external_source` or `ctx:external_source`.
/// Use the project root for Plan and the private copy for Build. The peer
/// supplies only a relative file name. Links and nested mounts are refused.
/// @param root string Absolute directory selected by the plugin.
/// @param denied table Project-relative globs to exclude, including directories.
/// @return (userdata?, string?) Opaque source handle or nil and an error.
#[lua_fn(guard = FsRead)]
async fn open_source(_lua: Lua, root: PathBuf, denied: Vec<String>) -> LuaResult<Pair<Source>> {
    Ok(pair(blocking(move || Source::open(root, denied)).await?))
}

lua_table! {
    /// Agent-neutral helpers for running a coding agent on a private copy of
    /// a checkout: path escaping, checkout and Git inspection, snapshot
    /// sanitizing, and private directories. Linux only. On other systems the
    /// table holds only `unsupported`, a message string, and
    /// `object_id_lengths`.
    ///
    /// ```lua
    /// local dir, err = maki.workspace.private_dir(base, root, {})
    /// if not dir then return err end
    /// local config = dir.path .. "/config.json"
    /// ```
    "maki.workspace" => pub(super) fn create_workspace_fns(perms: &PluginPermissions), DOCS [
        escape_path, project_git_dir(perms), sanitize_git(perms), unpack_blobs(perms),
        resolve_root(perms), checkout_files(perms), open_source(perms), private_dir(perms),
        manual object_id_lengths,
    ]
}

#[cfg(test)]
mod tests {
    use std::env::current_dir;
    use std::ffi::{OsStr, OsString};
    use std::fs::{self, Permissions};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use maki_storage::permissions::{PERMISSION_BITS, PRIVATE_DIR_MODE};
    use mlua::{
        AnyUserData, FromLuaMulti, IntoLuaMulti, Lua, ObjectLike, Table, Value as LuaValue,
    };
    use tempfile::{TempDir, tempdir, tempdir_in};
    use test_case::test_case;

    use super::{GIT_ENTRY, create_workspace_fns, is_printable};
    use crate::api::workspace::checkout::IN_PROJECT;
    use crate::plugin_permissions::{Permission, PluginPermissions};
    use crate::test_support::runtime;

    const LINKED: &str = "linked";
    const NESTED: &str = "src";
    const FILE_CONTENT: &str = "file";
    const PRINT_PATH: &str = "printf %s ";
    const NON_UTF8_DIR: &[u8] = b"nested\xff";

    enum BlockedParent {
        File,
        Looping,
        Symlinked,
    }

    fn native() -> (Lua, Table) {
        let lua = Lua::new();
        let table = create_workspace_fns(&lua, &PluginPermissions::trusted()).unwrap();
        (lua, table)
    }

    fn call_async<R: FromLuaMulti>(table: &Table, name: &str, args: impl IntoLuaMulti) -> R {
        runtime()
            .block_on(table.call_async_function(name, args))
            .unwrap()
    }

    #[test_case("project_git_dir", Permission::FsRead ; "git_dir_requires_read")]
    #[test_case("resolve_root", Permission::FsRead ; "resolve_root_requires_read")]
    #[test_case("checkout_files", Permission::FsRead ; "checkout_files_require_read")]
    #[test_case("open_source", Permission::FsRead ; "source_requires_read")]
    #[test_case("sanitize_git", Permission::FsWrite ; "sanitize_requires_write")]
    #[test_case("unpack_blobs", Permission::FsWrite ; "unpack_requires_write")]
    #[test_case("private_dir", Permission::FsWrite ; "private_dir_requires_write")]
    fn workspace_helpers_enforce_permissions(name: &str, permission: Permission) {
        let lua = Lua::new();
        let mut permissions = PluginPermissions::trusted();
        permissions.set(permission, false);
        let table = create_workspace_fns(&lua, &permissions).unwrap();
        let error = runtime()
            .block_on(table.call_async_function::<LuaValue>(name, ()))
            .unwrap_err();
        assert!(error.to_string().contains(permission.manifest_key()));
    }

    #[test_case(false ; "git_metadata")]
    #[test_case(true ; "repository")]
    fn quarantined_paths_keep_their_filename_bytes_in_lua(repository: bool) {
        let root = tempdir().unwrap();
        let snapshot = root.path().join("snapshot");
        let relative = PathBuf::from(OsStr::from_bytes(NON_UTF8_DIR));
        let directory = snapshot.join(&relative);
        fs::create_dir_all(&directory).unwrap();
        let (field, expected) = if repository {
            fs::create_dir(directory.join("objects")).unwrap();
            fs::write(directory.join("HEAD"), FILE_CONTENT).unwrap();
            ("repositories", relative)
        } else {
            fs::write(directory.join(GIT_ENTRY), FILE_CONTENT).unwrap();
            ("git_metadata", relative.join(GIT_ENTRY))
        };
        let (_lua, table) = native();
        let (result, error): (Option<Table>, Option<String>) = call_async(
            &table,
            "sanitize_git",
            (
                snapshot,
                root.path().join("quarantine"),
                root.path().join("git"),
                true,
            ),
        );
        assert_eq!(error, None);
        let paths: Vec<OsString> = result.unwrap().get(field).unwrap();
        assert_eq!(paths, [expected.into_os_string()]);
    }

    #[test_case(b"a'\\\n\xff\xc3\xa9", "a'\\\\\\012\\377é" ; "mixed_valid_and_invalid_utf8")]
    #[test_case(b"a\xe2\x80\xae\xff", "a\\u202e\\377" ; "bidi_and_invalid_byte")]
    fn path_escaping_preserves_shell_bytes_and_printable_unicode(bytes: &[u8], display: &str) {
        let (lua, table) = native();
        let input = lua.create_string(bytes).unwrap();
        let shown: String = table.call_function("escape_path", (&input, false)).unwrap();
        assert_eq!(shown, display);
        let quoted: String = table.call_function("escape_path", (input, true)).unwrap();
        let output = Command::new("bash")
            .args(["-c", &format!("{PRINT_PATH}{quoted}")])
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        assert_eq!(output.stdout, bytes);
    }

    #[test_case('é', true ; "accented_letter")]
    #[test_case('\u{301}', true ; "combining_accent")]
    #[test_case('\u{94d}', true ; "virama")]
    #[test_case('\u{fe0f}', false ; "emoji_variation_selector")]
    #[test_case('\u{e0100}', false ; "supplemental_variation_selector")]
    #[test_case('\u{180b}', false ; "mongolian_variation_selector")]
    #[test_case('\u{200b}', false ; "zero_width_space")]
    #[test_case('\u{202e}', false ; "bidi_override")]
    #[test_case('\u{2028}', false ; "line_separator")]
    #[test_case('\u{80}', false ; "control")]
    #[test_case('\u{a0}', false ; "no_break_space")]
    #[test_case('\u{34f}', false ; "combining_grapheme_joiner")]
    #[test_case('\u{3164}', false ; "hangul_filler")]
    #[test_case('\u{115f}', false ; "hangul_choseong_filler")]
    #[test_case('\u{ffa0}', false ; "halfwidth_hangul_filler")]
    #[test_case('\u{17b4}', false ; "khmer_inherent_vowel")]
    #[test_case('\u{2800}', false ; "braille_blank")]
    fn printability_identifies_standalone_visible_characters(character: char, expected: bool) {
        assert_eq!(is_printable(character), expected);
    }

    #[test_case(0x180b ; "mongolian")]
    #[test_case(0x180f ; "fourth_mongolian")]
    #[test_case(0xfe0f ; "emoji")]
    #[test_case(0xe0100 ; "supplemental")]
    fn variation_selectors_need_a_non_ascii_predecessor(code: u32) {
        let (_lua, table) = native();
        for previous in [None, Some('n')] {
            let input = format!(
                "{}{}",
                previous.map(String::from).unwrap_or_default(),
                char::from_u32(code).unwrap()
            );
            let escaped: String = table.call_function("escape_path", input.clone()).unwrap();
            assert_ne!(escaped, input);
        }
    }

    fn checkout_flags(table: &Table, path: PathBuf) -> Table {
        let (meta, error): (Option<Table>, Option<String>) =
            call_async(table, "checkout_files", vec![path]);
        assert_eq!(error, None);
        meta.unwrap().get(1).unwrap()
    }

    #[test_case(BlockedParent::File ; "file_parent")]
    #[test_case(BlockedParent::Looping ; "looping_parent")]
    #[test_case(BlockedParent::Symlinked ; "symlinked_parent")]
    fn checkout_targets_with_blocked_parents_are_conflicts(blocked: BlockedParent) {
        let (root, outside) = (tempdir().unwrap(), tempdir().unwrap());
        let parent = root.path().join(NESTED);
        match blocked {
            BlockedParent::File => fs::write(&parent, FILE_CONTENT).unwrap(),
            BlockedParent::Looping => symlink(NESTED, &parent).unwrap(),
            BlockedParent::Symlinked => {
                fs::write(outside.path().join(LINKED), FILE_CONTENT).unwrap();
                symlink(outside.path(), &parent).unwrap();
            }
        }
        let (_lua, table) = native();
        let meta = checkout_flags(&table, parent.join(LINKED));
        assert!(!meta.get::<bool>("regular").unwrap());
    }

    #[test]
    fn a_linked_target_is_neither_regular_nor_executable() {
        let root = tempdir().unwrap();
        let path = root.path().join(LINKED);
        symlink(root.path(), &path).unwrap();
        let (_lua, table) = native();
        let meta = checkout_flags(&table, path);
        assert!(!meta.get::<bool>("regular").unwrap());
        assert!(!meta.get::<bool>("executable").unwrap());
    }

    #[test_case(0o700, true ; "owner_execute")]
    #[test_case(0o750, true ; "owner_and_group_execute")]
    #[test_case(0o650, false ; "group_execute_only")]
    #[test_case(0o4600, false ; "setuid_without_execute")]
    fn checkout_metadata_uses_the_owners_execute_bit(mode: u32, executable: bool) {
        let root = tempdir().unwrap();
        let path = root.path().join(LINKED);
        fs::write(&path, FILE_CONTENT).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
        let (_lua, table) = native();
        let meta = checkout_flags(&table, path);
        assert!(meta.get::<bool>("regular").unwrap());
        assert_eq!(meta.get::<bool>("executable").unwrap(), executable);
    }

    #[test_case("" ; "checkout")]
    #[test_case(NESTED ; "subdirectory")]
    #[test_case(LINKED ; "symlink")]
    fn checkout_git_directory_is_shared_across_spellings(path: &str) {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join(GIT_ENTRY)).unwrap();
        fs::create_dir(root.path().join(NESTED)).unwrap();
        symlink(root.path(), root.path().join(LINKED)).unwrap();
        let (_lua, table) = native();
        let (directory, error): (Option<String>, Option<String>) =
            call_async(&table, "project_git_dir", root.path().join(path));
        assert_eq!(error, None);
        assert_eq!(
            directory.unwrap(),
            root.path()
                .canonicalize()
                .unwrap()
                .join(GIT_ENTRY)
                .to_str()
                .unwrap()
        );
    }

    fn private_dir(table: &Table, base: &Path, project: &Path) -> (AnyUserData, PathBuf) {
        let (dir, error): (Option<AnyUserData>, Option<String>) =
            call_async(table, "private_dir", (base, project, Vec::<PathBuf>::new()));
        assert_eq!(error, None);
        let dir = dir.unwrap();
        let path = dir.get("path").unwrap();
        (dir, path)
    }

    fn close(dir: &AnyUserData) -> (Option<bool>, Option<String>) {
        runtime()
            .block_on(dir.call_async_method("close", ()))
            .unwrap()
    }

    fn close_empty(dir: &AnyUserData) -> Option<PathBuf> {
        runtime()
            .block_on(dir.call_async_method("close_empty", ()))
            .unwrap()
    }

    #[test]
    fn close_removes_a_private_dir_with_its_contents() {
        let (base, project) = (tempdir().unwrap(), tempdir().unwrap());
        let (_lua, table) = native();
        let (dir, path) = private_dir(&table, base.path(), project.path());
        assert_eq!(path, path.canonicalize().unwrap());
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & PERMISSION_BITS,
            PRIVATE_DIR_MODE
        );
        fs::write(path.join(LINKED), FILE_CONTENT).unwrap();
        assert_eq!(close(&dir), (Some(true), None));
        assert!(!path.exists());
        assert_eq!(close(&dir), (Some(true), None));
    }

    #[test]
    fn close_succeeds_when_the_dir_is_already_gone() {
        let (base, project) = (tempdir().unwrap(), tempdir().unwrap());
        let (_lua, table) = native();
        let (dir, path) = private_dir(&table, base.path(), project.path());
        fs::remove_dir(&path).unwrap();
        assert_eq!(close(&dir), (Some(true), None));
    }

    #[test_case(false ; "empty")]
    #[test_case(true ; "not_empty")]
    fn close_empty_keeps_and_reports_a_dir_that_is_not_empty(filled: bool) {
        let (base, project) = (tempdir().unwrap(), tempdir().unwrap());
        let (_lua, table) = native();
        let (dir, path) = private_dir(&table, base.path(), project.path());
        if filled {
            fs::write(path.join(LINKED), FILE_CONTENT).unwrap();
        }
        assert_eq!(close_empty(&dir), filled.then(|| path.clone()));
        assert_eq!(path.exists(), filled);
        assert_eq!(close(&dir), (Some(true), None));
        assert_eq!(path.exists(), filled, "close after close_empty touched it");
    }

    #[test_case(false ; "base_in_the_project")]
    #[test_case(true ; "base_in_a_denied_dir")]
    fn a_private_dir_inside_the_checkout_is_refused(denied: bool) {
        let (project, protected) = (tempdir().unwrap(), tempdir().unwrap());
        let project = project.path().canonicalize().unwrap();
        let protected = protected.path().canonicalize().unwrap();
        let base = if denied { &protected } else { &project };
        let (_lua, table) = native();
        let (dir, error): (Option<AnyUserData>, Option<String>) = call_async(
            &table,
            "private_dir",
            (base.as_path(), project.as_path(), vec![protected.clone()]),
        );
        assert!(dir.is_none());
        assert!(error.unwrap().contains(IN_PROJECT));
        assert_eq!(fs::read_dir(base).unwrap().count(), 0);
    }

    enum Spelling {
        Linked,
        Relative,
    }

    /// A checkout in maki's process directory, so that it has a relative
    /// spelling, and that spelling of it.
    fn spelled_checkout(spelling: Spelling) -> (TempDir, TempDir, PathBuf) {
        let (checkout, links) = (
            tempdir_in(current_dir().unwrap()).unwrap(),
            tempdir().unwrap(),
        );
        let spelled = match spelling {
            Spelling::Linked => {
                let link = links.path().join(LINKED);
                symlink(checkout.path(), &link).unwrap();
                link
            }
            Spelling::Relative => PathBuf::from(checkout.path().file_name().unwrap()),
        };
        (checkout, links, spelled)
    }

    #[test_case(Spelling::Linked, false ; "linked_project")]
    #[test_case(Spelling::Relative, false ; "relative_project")]
    #[test_case(Spelling::Linked, true ; "linked_denied_dir")]
    #[test_case(Spelling::Relative, true ; "relative_denied_dir")]
    fn another_spelling_of_the_checkout_still_refuses_a_private_dir(
        spelling: Spelling,
        denied: bool,
    ) {
        let (checkout, _links, spelled) = spelled_checkout(spelling);
        let other = tempdir().unwrap();
        let base = checkout.path().canonicalize().unwrap().join(NESTED);
        fs::create_dir(&base).unwrap();
        let (project, denied) = if denied {
            (other.path().to_owned(), vec![spelled])
        } else {
            (spelled, Vec::new())
        };
        let (_lua, table) = native();
        let (dir, error): (Option<AnyUserData>, Option<String>) =
            call_async(&table, "private_dir", (base.as_path(), project, denied));
        assert!(dir.is_none());
        assert!(error.unwrap().contains(IN_PROJECT));
        assert_eq!(fs::read_dir(&base).unwrap().count(), 0);
    }

    #[test_case(Spelling::Linked, false ; "linked_cwd")]
    #[test_case(Spelling::Relative, false ; "relative_cwd")]
    #[test_case(Spelling::Linked, true ; "linked_denied_dir")]
    #[test_case(Spelling::Relative, true ; "relative_denied_dir")]
    fn another_spelling_of_the_checkout_still_refuses_an_artifact_root(
        spelling: Spelling,
        denied: bool,
    ) {
        let (checkout, _links, spelled) = spelled_checkout(spelling);
        let other = tempdir().unwrap();
        let root = checkout.path().canonicalize().unwrap().join(NESTED);
        let (cwd, denied) = if denied {
            (other.path().to_owned(), vec![spelled])
        } else {
            (spelled, Vec::new())
        };
        let (_lua, table) = native();
        let (resolved, error): (Option<String>, Option<String>) =
            call_async(&table, "resolve_root", (root, cwd, denied));
        assert_eq!(resolved, None);
        assert!(error.unwrap().contains(IN_PROJECT));
    }

    #[test]
    fn a_project_without_git_names_the_missing_entry() {
        let project = tempdir().unwrap();
        let (_lua, table) = native();
        let (directory, error): (Option<String>, Option<String>) =
            call_async(&table, "project_git_dir", project.path());
        assert_eq!(directory, None);
        let git = project.path().canonicalize().unwrap().join(GIT_ENTRY);
        assert!(error.unwrap().contains(&git.display().to_string()));
    }
}
