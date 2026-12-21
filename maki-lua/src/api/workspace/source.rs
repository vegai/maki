mod search;

use std::fmt::Write;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use mlua::{AnyUserData, Lua, LuaSerdeExt, Result as LuaResult, Table, UserData, Value};
use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
use serde::Deserialize;
use tokio::task::spawn_blocking;

use crate::api::fs::source_page;
use crate::api::slot;
use crate::api::util::pair::{Pair, err_pair};

const FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LINES: u64 = 120;
const LINE_BYTES: u64 = 500;
const OUTPUT_BYTES: usize = 8192;
const TRUNCATED: &str = "\n[truncated]";
const UNAVAILABLE: &str = "Source unavailable";
const TOO_LARGE: &str =
    "Range exceeds 8 KiB or 500 bytes per line. Request fewer or shorter lines.";
const NO_INDEX: &str = "No index for this file. Request a line range.";
const INDEX_SLOT: &str = "index.source";
const READ_FLAGS: OFlags = OFlags::RDONLY.union(OFlags::NONBLOCK).union(OFlags::NOCTTY);

#[derive(Clone)]
pub(crate) struct Source {
    root: PathBuf,
    dir: Arc<File>,
    denied: Arc<GlobSet>,
}

impl UserData for Source {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    path: String,
    offset: Option<u64>,
    limit: Option<u64>,
    #[serde(default)]
    plain: bool,
}

enum View {
    Page(String),
    TooLarge,
    Index(String, String),
}

fn directory(path: &Path) -> io::Result<File> {
    Ok(openat2(
        CWD,
        path,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?
    .into())
}

impl Source {
    pub(super) fn open(root: PathBuf, patterns: Vec<String>) -> io::Result<Self> {
        if !root.is_absolute() || root.parent().is_none() || root.canonicalize()? != root {
            return Err(io::Error::other(UNAVAILABLE));
        }
        let mut denied = GlobSetBuilder::new();
        for pattern in patterns {
            denied.add(
                GlobBuilder::new(&pattern)
                    .literal_separator(true)
                    .build()
                    .map_err(io::Error::other)?,
            );
        }
        Ok(Self {
            dir: Arc::new(directory(&root)?),
            root,
            denied: Arc::new(denied.build().map_err(io::Error::other)?),
        })
    }

    fn owns_root(&self, project: &Path, edit: bool) -> bool {
        if edit {
            !self.root.starts_with(project) && !project.starts_with(&self.root)
        } else {
            self.root == project
        }
    }

    fn accepts(&self, path: &str) -> bool {
        !path.chars().any(char::is_control)
            && !path
                .split('/')
                .any(|part| matches!(part, "" | "." | ".." | ".git"))
            && !Path::new(path)
                .ancestors()
                .any(|parent| self.denied.is_match(parent))
    }
}

fn verify_root(dir: &File, root: &Path) -> io::Result<()> {
    let current = directory(root)?.metadata()?;
    let pinned = dir.metadata()?;
    if current.dev() != pinned.dev() || current.ino() != pinned.ino() {
        return Err(io::Error::other(UNAVAILABLE));
    }
    Ok(())
}

fn open_relative(dir: &File, path: &str, flags: OFlags) -> io::Result<File> {
    Ok(File::from(openat2(
        dir,
        path,
        flags | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?))
}

fn source_file(dir: &File, path: &str, flags: OFlags) -> io::Result<File> {
    let file = open_relative(dir, path, flags)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > FILE_BYTES {
        return Err(io::Error::other(UNAVAILABLE));
    }
    Ok(file)
}

fn read_text(dir: &File, root: &Path, path: &str) -> io::Result<String> {
    verify_root(dir, root)?;
    let file = source_file(dir, path, READ_FLAGS)?;
    let mut budget = FILE_BYTES + 1;
    contents(file, &mut budget)
}

fn contents(file: File, remaining: &mut u64) -> io::Result<String> {
    let mut text = String::new();
    let mut reader = file.take((FILE_BYTES + 1).min(*remaining));
    let bound = reader.limit();
    let result = reader.read_to_string(&mut text);
    let consumed = bound - reader.limit();
    *remaining = remaining.saturating_sub(consumed);
    result?;
    if consumed == bound || text.contains('\0') {
        return Err(io::Error::other(UNAVAILABLE));
    }
    Ok(text)
}

fn lines(source: &str, offset: u64, limit: u64) -> io::Result<String> {
    let (page, total, clipped) = source_page(source, offset, limit, LINE_BYTES)?;
    let mut out = String::new();
    for (number, line) in (offset..).zip(page) {
        let _ = writeln!(out, "{number}: {line}");
    }
    let _ = write!(out, "[{total} lines]");
    if clipped {
        let _ = write!(out, " [long lines clipped to {LINE_BYTES} bytes]");
    }
    Ok(out)
}

fn plain_lines(source: &str, offset: u64, limit: u64) -> View {
    let mut page = String::new();
    for line in source
        .split_inclusive('\n')
        .skip((offset - 1) as usize)
        .take(limit as usize)
    {
        let content = line
            .strip_suffix("\r\n")
            .or_else(|| line.strip_suffix('\n'))
            .unwrap_or(line);
        if content.len() > LINE_BYTES as usize || page.len() + line.len() > OUTPUT_BYTES {
            return View::TooLarge;
        }
        page.push_str(line);
    }
    View::Page(page)
}

pub(crate) async fn view(
    lua: &Lua,
    handle: AnyUserData,
    args: Table,
    project: &Path,
    edit: bool,
    allowed: impl Fn(&str) -> bool,
) -> LuaResult<Pair<String>> {
    if args.contains_key("tool")? {
        return search::view(lua, handle, args, project, edit, allowed).await;
    }
    let request = lua.from_value::<Request>(Value::Table(args))?;
    let tool = match (request.offset, request.limit) {
        (None, None) if !request.plain => "index",
        (Some(1..=FILE_BYTES), Some(1..=MAX_LINES)) => "read",
        _ => return Ok(err_pair(UNAVAILABLE)),
    };
    let (dir, root) = {
        let source = handle.borrow::<Source>()?;
        if !allowed(tool) || !source.owns_root(project, edit) || !source.accepts(&request.path) {
            return Ok(err_pair(UNAVAILABLE));
        }
        (Arc::clone(&source.dir), source.root.clone())
    };
    let result = spawn_blocking(move || {
        let text = read_text(&dir, &root, &request.path)?;
        match (request.offset, request.limit) {
            (Some(offset), Some(limit)) if request.plain => Ok(plain_lines(&text, offset, limit)),
            (Some(offset), Some(limit)) => lines(&text, offset, limit).map(View::Page),
            _ => Ok(View::Index(request.path, text)),
        }
    })
    .await;
    let mut text = match result {
        Ok(Ok(View::Page(page))) => page,
        Ok(Ok(View::TooLarge)) if allowed(tool) => return Ok(err_pair(TOO_LARGE)),
        Ok(Ok(View::Index(path, source))) if allowed(tool) => {
            let Some(indexer) = slot::owned_callable(lua, INDEX_SLOT, tool)? else {
                return Ok(err_pair(UNAVAILABLE));
            };
            let Some(skeleton) = indexer.call_async::<Option<String>>((path, source)).await? else {
                return Ok(err_pair(NO_INDEX));
            };
            skeleton
        }
        _ => return Ok(err_pair(UNAVAILABLE)),
    };
    if !allowed(tool) {
        return Ok(err_pair(UNAVAILABLE));
    }
    if text.len() > OUTPUT_BYTES {
        text.truncate(text.floor_char_boundary(OUTPUT_BYTES - TRUNCATED.len()));
        text.push_str(TRUNCATED);
    }
    Ok((Some(text), None))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;
    use std::os::unix::fs::symlink;

    use mlua::{Lua, LuaSerdeExt};
    use serde_json::json;
    use tempfile::tempdir;
    use test_case::test_case;

    use super::{
        FILE_BYTES, LINE_BYTES, MAX_LINES, OUTPUT_BYTES, Source, TOO_LARGE, TRUNCATED, UNAVAILABLE,
        read_text, view,
    };

    const FILE: &str = "source.rs";
    const TEXT: &str = "hidden\r\nvisible\r\nlast\n";

    #[test_case("../source.rs"; "parent")]
    #[test_case("/source.rs"; "absolute")]
    #[test_case("dir/.git/messages"; "git")]
    #[test_case("dir//source.rs"; "empty component")]
    #[test_case("dir/./source.rs"; "dot component")]
    #[test_case("dir/.env.local"; "denied glob")]
    #[test_case("secret/inner/file"; "denied parent")]
    #[test_case("dir/\nsource.rs"; "control character")]
    fn paths_stay_under_the_selected_root(path: &str) {
        let project = tempdir().unwrap();
        let private = tempdir().unwrap();
        let root = Source::open(
            project.path().into(),
            vec!["**/.env*".into(), "secret".into()],
        )
        .unwrap();
        assert!(root.accepts(FILE));
        assert!(root.owns_root(project.path(), false));
        assert!(!root.owns_root(project.path(), true));
        assert!(!root.owns_root(private.path(), false));
        assert!(root.owns_root(private.path(), true));
        assert!(!root.accepts(path));
    }

    #[test]
    fn source_cannot_follow_links_or_switch_to_a_replacement_directory() {
        let parent = tempdir().unwrap();
        let dir = parent.path().join("project");
        fs::create_dir(&dir).unwrap();
        let source = Source::open(dir.clone(), Vec::new()).unwrap();
        let read = |name| read_text(&source.dir, &source.root, name);
        fs::write(dir.join(FILE), TEXT).unwrap();
        assert_eq!(read(FILE).unwrap(), TEXT);
        symlink(FILE, dir.join("link")).unwrap();
        symlink(".", dir.join("dir")).unwrap();
        assert!(read("link").is_err());
        assert!(read("dir/source.rs").is_err());
        fs::hard_link(dir.join(FILE), parent.path().join("outside")).unwrap();
        assert!(read(FILE).is_err());
        fs::rename(&dir, parent.path().join("old")).unwrap();
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(FILE), TEXT).unwrap();
        assert!(read(FILE).is_err());
    }

    #[test_case(2, 1, false, Some("2: visible\n[3 lines]"); "numbered window")]
    #[test_case(2, 1, true, Some("visible\r\n"); "plain keeps the line ending")]
    #[test_case(2, 2, true, Some("visible\r\nlast\n"); "mixed line endings")]
    #[test_case(0, 1, true, None; "missing first line")]
    #[test_case(1, 0, false, None; "no unbounded reads")]
    #[test_case(1, MAX_LINES + 1, true, None; "too many lines")]
    #[tokio::test]
    async fn ranges_and_revocation(offset: u64, limit: u64, plain: bool, expected: Option<&str>) {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join(FILE), TEXT).unwrap();
        let lua = Lua::new();
        let handle = lua
            .create_userdata(Source::open(dir.path().into(), Vec::new()).unwrap())
            .unwrap();
        let args = lua
            .to_value(&json!({"path":FILE, "offset":offset, "limit":limit, "plain":plain}))
            .unwrap()
            .as_table()
            .unwrap()
            .clone();
        let (page, err) = view(
            &lua,
            handle.clone(),
            args.clone(),
            dir.path(),
            false,
            |_| true,
        )
        .await
        .unwrap();
        assert_eq!(page.as_deref(), expected);
        assert_eq!(err.as_deref(), expected.is_none().then_some(UNAVAILABLE));
        let allowed = Cell::new(true);
        let (page, err) = view(&lua, handle, args, dir.path(), false, |_| {
            allowed.replace(false)
        })
        .await
        .unwrap();
        assert!(page.is_none());
        assert_eq!(err.as_deref(), Some(UNAVAILABLE));
    }

    #[tokio::test]
    async fn output_retains_utf8_boundaries_and_refuses_binary_or_oversized_input() {
        let dir = tempdir().unwrap();
        let file = dir.path().join(FILE);
        let source = Source::open(dir.path().into(), Vec::new()).unwrap();
        fs::write(&file, b"binary\0content").unwrap();
        assert!(read_text(&source.dir, dir.path(), FILE).is_err());
        fs::File::create(&file)
            .unwrap()
            .set_len(FILE_BYTES + 1)
            .unwrap();
        assert!(read_text(&source.dir, dir.path(), FILE).is_err());
        fs::write(
            &file,
            format!("{}\n", "🍣".repeat(LINE_BYTES as usize)).repeat(MAX_LINES as usize),
        )
        .unwrap();
        let lua = Lua::new();
        let handle = lua.create_userdata(source).unwrap();
        let args = lua
            .to_value(&json!({"path":FILE, "offset":1, "limit":MAX_LINES}))
            .unwrap()
            .as_table()
            .unwrap()
            .clone();
        let page = view(
            &lua,
            handle.clone(),
            args.clone(),
            dir.path(),
            false,
            |_| true,
        )
        .await
        .unwrap()
        .0
        .unwrap();
        assert!(page.len() <= OUTPUT_BYTES && page.ends_with(TRUNCATED));
        assert!(page.contains("2: "));
        args.set("plain", true).unwrap();
        for (width, count) in [(LINE_BYTES, MAX_LINES), (LINE_BYTES + 1, 1)] {
            fs::write(
                &file,
                format!("{}\n", "x".repeat(width as usize)).repeat(count as usize),
            )
            .unwrap();
            let (page, err) = view(
                &lua,
                handle.clone(),
                args.clone(),
                dir.path(),
                false,
                |_| true,
            )
            .await
            .unwrap();
            assert!(page.is_none());
            assert_eq!(err.as_deref(), Some(TOO_LARGE));
        }
    }
}
