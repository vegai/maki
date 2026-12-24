use std::collections::VecDeque;
use std::fmt::{Arguments, Write};
use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, Instant};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use maki_agent::tools::{GLOB_TOOL_NAME, GREP_TOOL_NAME};
use mlua::{AnyUserData, Lua, LuaSerdeExt, Result as LuaResult, Table, Value};
use regex::RegexBuilder;
use rustix::fs::{Dir, FileType, OFlags};
use serde::Deserialize;
use tokio::task::spawn_blocking;
use tokio_util::sync::CancellationToken;

use super::{
    LINE_BYTES, MAX_LINES, OUTPUT_BYTES, READ_FLAGS, Source, UNAVAILABLE, contents, open_relative,
    source_file, verify_root,
};
use crate::api::util::pair::{Pair, err_pair, pair};

const PATTERN_BYTES: usize = 256;
const PATH_BYTES: usize = 1024;
const REGEX_BYTES: usize = 256 * 1024;
const MAX_ENTRIES: usize = 16_384;
const SCAN_BYTES: u64 = 16 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(2);
const TOO_BROAD: &str = "Search limit reached. Narrow the path, pattern or result limit.";
const SKIPPED: &str = "[Skipped inaccessible, mounted, hard-linked, oversized or non-text entries]";
const CLIPPED: &str = "… [line clipped]";
const INVALID: &str = "Invalid search pattern or limit";
const SKIP: [&str; 4] = ["target", "node_modules", ".venv", "__pycache__"];

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Tool {
    Glob,
    Grep,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    tool: Tool,
    pattern: String,
    path: Option<String>,
    include: Option<String>,
    limit: Option<u64>,
}

fn pattern(value: &str) -> Result<&str, &'static str> {
    if value.is_empty() || value.len() > PATTERN_BYTES || value.contains(char::is_control) {
        return Err(INVALID);
    }
    Ok(value)
}

fn glob(value: &str) -> Result<GlobSet, &'static str> {
    let value = pattern(value)?;
    if value.starts_with('/') || value.split('/').any(|part| matches!(part, "" | "." | "..")) {
        return Err(INVALID);
    }
    let mut set = GlobSetBuilder::new();
    set.add(
        GlobBuilder::new(value)
            .literal_separator(true)
            .build()
            .map_err(|_| INVALID)?,
    );
    set.build().map_err(|_| INVALID)
}

#[derive(Default)]
struct Hits {
    output: String,
    count: u64,
}

impl Hits {
    fn push(&mut self, line: Arguments<'_>, limit: Option<u64>) -> Result<bool, &'static str> {
        if self.count > 0 {
            self.output.push('\n');
        }
        self.output.write_fmt(line).map_err(|_| TOO_BROAD)?;
        self.count += 1;
        if self.count > MAX_LINES || self.output.len() > OUTPUT_BYTES {
            return Err(TOO_BROAD);
        }
        Ok(Some(self.count) == limit)
    }
}

impl Query {
    fn run(self, source: &Source, stop: &CancellationToken) -> Result<String, &'static str> {
        let deadline = Instant::now() + TIMEOUT;
        let check = || {
            if stop.is_cancelled() || Instant::now() >= deadline {
                return Err(TOO_BROAD);
            }
            Ok(())
        };
        if self.limit.is_some_and(|n| !(1..=MAX_LINES).contains(&n)) {
            return Err(INVALID);
        }
        let (filter, regex) = match self.tool {
            Tool::Glob if self.include.is_none() => (Some(self.pattern.as_str()), None),
            Tool::Glob => return Err(INVALID),
            Tool::Grep => {
                let regex = RegexBuilder::new(pattern(&self.pattern)?)
                    .size_limit(REGEX_BYTES)
                    .dfa_size_limit(REGEX_BYTES)
                    .build()
                    .map_err(|_| INVALID)?;
                (self.include.as_deref(), Some(regex))
            }
        };
        let files = filter.map(glob).transpose()?;
        let basename = filter.is_some_and(|p| !p.contains('/'));
        let root = self.path.as_deref().unwrap_or(".");
        let prefix = if root == "." {
            String::new()
        } else if root.len() <= PATH_BYTES
            && source.accepts(root)
            && !root.split('/').any(|name| SKIP.contains(&name))
        {
            format!("{root}/")
        } else {
            return Err(UNAVAILABLE);
        };
        let flags = if regex.is_some() {
            READ_FLAGS
        } else {
            OFlags::PATH
        };
        let mut remaining = SCAN_BYTES + 1;
        let mut hits = Hits::default();
        let mut skipped = false;
        let skipped_dir = walk(source, &prefix, check, |path, name| {
            let candidate = if basename {
                name
            } else {
                &path[prefix.len()..]
            };
            if files.as_ref().is_some_and(|set| !set.is_match(candidate)) {
                return Ok(false);
            }
            let Ok(file) = source_file(&source.dir, path, flags) else {
                skipped = true;
                return Ok(false);
            };
            let Some(regex) = &regex else {
                return hits.push(format_args!("{path}"), self.limit);
            };
            let text = contents(file, &mut remaining);
            if remaining == 0 {
                return Err(TOO_BROAD);
            }
            let Ok(text) = text else {
                skipped = true;
                return Ok(false);
            };
            for (i, line) in text.lines().enumerate() {
                check()?;
                if !regex.is_match(line) {
                    continue;
                }
                let end = line.floor_char_boundary(LINE_BYTES as usize);
                let suffix = if end < line.len() { CLIPPED } else { "" };
                if hits.push(
                    format_args!("{path}:{}:{}{suffix}", i + 1, &line[..end]),
                    self.limit,
                )? {
                    return Ok(true);
                }
            }
            Ok(false)
        })?;
        if skipped || skipped_dir {
            if !hits.output.is_empty() {
                hits.output.push('\n');
            }
            hits.output.push_str(SKIPPED);
        }
        Ok(hits.output)
    }
}

fn walk(
    source: &Source,
    prefix: &str,
    check: impl Fn() -> Result<(), &'static str>,
    mut visit: impl FnMut(&str, &str) -> Result<bool, &'static str>,
) -> Result<bool, &'static str> {
    let mut skipped = false;
    let mut pending = VecDeque::from([prefix.to_owned()]);
    let mut entries = 0;
    while let Some(dir) = pending.pop_front() {
        check()?;
        let path = if dir.is_empty() { "." } else { &dir };
        let file = match open_relative(&source.dir, path, OFlags::RDONLY | OFlags::DIRECTORY) {
            Ok(file) => file,
            Err(err)
                if dir != prefix
                    && matches!(
                        err.kind(),
                        ErrorKind::NotFound
                            | ErrorKind::PermissionDenied
                            | ErrorKind::CrossesDevices
                    ) =>
            {
                skipped = true;
                continue;
            }
            Err(_) => return Err(UNAVAILABLE),
        };
        let mut children = Vec::new();
        for entry in Dir::new(file).map_err(|_| UNAVAILABLE)? {
            check()?;
            let entry = entry.map_err(|_| UNAVAILABLE)?;
            entries += 1;
            if entries > MAX_ENTRIES {
                return Err(TOO_BROAD);
            }
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            if !matches!(name, "." | "..") {
                children.push((name.to_owned(), entry.file_type()));
            }
        }
        children.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        for (name, mut kind) in children {
            check()?;
            let path = format!("{dir}{name}");
            if path.len() > PATH_BYTES || !source.accepts(&path) {
                continue;
            }
            if kind == FileType::Unknown {
                let Ok(meta) = open_relative(&source.dir, &path, OFlags::PATH)
                    .and_then(|file| file.metadata())
                else {
                    skipped = true;
                    continue;
                };
                if meta.is_dir() {
                    kind = FileType::Directory;
                }
                if meta.is_file() {
                    kind = FileType::RegularFile;
                }
            }
            if kind == FileType::Directory && !SKIP.contains(&name.as_str()) {
                pending.push_back(format!("{path}/"));
            } else if kind == FileType::RegularFile && visit(&path, &name)? {
                check()?;
                return Ok(skipped);
            }
        }
    }
    check()?;
    Ok(skipped)
}

pub(super) async fn view(
    lua: &Lua,
    handle: AnyUserData,
    args: Table,
    project: &Path,
    edit: bool,
    allowed: impl Fn(&str) -> bool,
) -> LuaResult<Pair<String>> {
    let query = lua.from_value::<Query>(Value::Table(args))?;
    let tool = match query.tool {
        Tool::Glob => GLOB_TOOL_NAME,
        Tool::Grep => GREP_TOOL_NAME,
    };
    if !allowed(tool) {
        return Ok(err_pair(UNAVAILABLE));
    }
    let source = handle.borrow::<Source>()?.clone();
    if !source.owns_root(project, edit) {
        return Ok(err_pair(UNAVAILABLE));
    }
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let result = spawn_blocking(move || {
        let check = || verify_root(&source.dir, &source.root).map_err(|_| UNAVAILABLE);
        check()?;
        let output = query.run(&source, &cancel)?;
        check()?;
        Ok(output)
    })
    .await;
    Ok(if allowed(tool) {
        pair(result.unwrap_or(Err(UNAVAILABLE)))
    } else {
        err_pair(UNAVAILABLE)
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;
    use std::os::unix::fs::symlink;

    use maki_agent::tools::{GLOB_TOOL_NAME, GREP_TOOL_NAME};
    use mlua::{Lua, LuaSerdeExt};
    use serde_json::{Value as Json, json};
    use tempfile::tempdir;
    use test_case::test_case;
    use tokio_util::sync::CancellationToken;

    use super::{
        INVALID, MAX_LINES, Query, SCAN_BYTES, Source, TOO_BROAD, Tool, UNAVAILABLE, view, walk,
    };
    use crate::api::workspace::source::FILE_BYTES;

    const FILE: &str = "src/main.rs";
    const TEXT: &str = "pub fn first() {}\r\npub fn second() {}\n";

    #[test]
    fn search_skips_a_disappearing_child_but_requires_the_selected_root() {
        let project = tempdir().unwrap();
        let root = project.path();
        let child = root.join("child");
        fs::create_dir(&child).unwrap();
        fs::write(root.join("visible"), TEXT).unwrap();
        let source = Source::open(root.into(), Vec::new()).unwrap();
        walk(
            &source,
            "",
            || Ok(()),
            |_, _| {
                fs::remove_dir(&child).unwrap();
                Ok(false)
            },
        )
        .unwrap();
        assert_eq!(
            walk(&source, "child/", || Ok(()), |_, _| Ok(false)),
            Err(UNAVAILABLE)
        );
    }

    #[test]
    fn matching_long_utf8_line_does_not_hide_later_matches() {
        let dir = tempdir().unwrap();
        let text = format!(
            "match {}\nmatch again",
            "🦀".repeat(super::LINE_BYTES as usize)
        );
        fs::write(dir.path().join("file"), text).unwrap();
        let source = Source::open(dir.path().into(), Vec::new()).unwrap();
        let query: Query =
            serde_json::from_value(json!({"tool":"grep","pattern":"match"})).unwrap();
        let result = query.run(&source, &CancellationToken::new()).unwrap();
        assert!(result.contains(super::CLIPPED));
        assert!(result.ends_with("file:2:match again"));
    }

    #[test_case(json!({"tool":"glob","pattern":"*.rs"}), Ok("lib.rs\nsrc/main.rs"); "file_names_at_any_depth")]
    #[test_case(json!({"tool":"glob","pattern":"src/**/*.rs"}), Ok(FILE); "recursive_glob")]
    #[test_case(json!({"tool":"glob","path":"src","pattern":"*.rs"}), Ok(FILE); "directory_scoped")]
    #[test_case(json!({"tool":"grep","pattern":"^pub fn (first|second)","include":"src/*.rs"}), Ok("src/main.rs:1:pub fn first() {}\nsrc/main.rs:2:pub fn second() {}"); "matching_lines")]
    #[test_case(json!({"tool":"grep","pattern":"^pub","limit":1}), Ok("lib.rs:1:pub fn first() {}"); "explicit_limit")]
    #[test_case(json!({"tool":"grep","pattern":"PRIVATE"}), Ok(""); "excluded_files_do_not_match")]
    #[test_case(json!({"tool":"grep","pattern":"." ,"path":"link"}), Err(UNAVAILABLE); "symlink_directory")]
    #[test_case(json!({"tool":"grep","pattern":"." ,"path":"private"}), Err(UNAVAILABLE); "denied_directory")]
    #[test_case(json!({"tool":"grep","pattern":"PRIVATE","path":"target"}), Err(UNAVAILABLE); "generated_directory")]
    #[test_case(json!({"tool":"glob","pattern":"*.rs","path":"src/.venv/pkg"}), Err(UNAVAILABLE); "below_generated_directory")]
    #[test_case(json!({"tool":"glob","pattern":"../*"}), Err(INVALID); "parent_glob")]
    #[test_case(json!({"tool":"glob","pattern":"*","path":"/"}), Err(UNAVAILABLE); "absolute_root")]
    #[test_case(json!({"tool":"glob","pattern":"*","include":"*"}), Err(INVALID); "extra_glob")]
    #[test_case(json!({"tool":"grep","pattern":"["}), Err(INVALID); "invalid_regex")]
    #[test_case(json!({"tool":"grep","pattern":"a{500000}"}), Err(INVALID); "large_regex")]
    #[test_case(json!({"tool":"grep","pattern":"." ,"limit":0}), Err(INVALID); "zero_limit")]
    fn queries_stay_under_the_selected_root(request: Json, expected: Result<&str, &str>) {
        let project = tempdir().unwrap();
        let root = project.path();
        for dir in ["src/.venv/pkg", "private", ".git", "target"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in ["lib.rs", FILE] {
            fs::write(root.join(file), TEXT).unwrap();
        }
        for file in [
            "private/x.rs",
            ".git/x.rs",
            "src/.env.rs",
            "src/.venv/pkg/x.rs",
            "target/x.rs",
            "hard.rs",
        ] {
            fs::write(root.join(file), "PRIVATE").unwrap();
        }
        fs::hard_link(root.join("hard.rs"), root.join("alias.rs")).unwrap();
        symlink("private", root.join("link")).unwrap();
        symlink("private/x.rs", root.join("link.rs")).unwrap();
        fs::write(root.join("binary"), b"PRIVATE\0").unwrap();
        let source = Source::open(root.into(), vec!["**/.env*".into(), "private".into()]).unwrap();
        let query: Query = serde_json::from_value(request).unwrap();
        let result = query.run(&source, &CancellationToken::new());
        let result = result.as_deref().map_err(|e| *e);
        if matches!(expected, Ok("lib.rs\nsrc/main.rs" | "")) {
            assert!(result.unwrap().ends_with(super::SKIPPED));
        }
        assert_eq!(
            result.map(|text| text.trim_end_matches(super::SKIPPED).trim_end()),
            expected
        );
    }

    #[test_case(GREP_TOOL_NAME, false; "grep_checkout")]
    #[test_case(GLOB_TOOL_NAME, true; "glob_private_copy")]
    #[tokio::test]
    async fn queries_check_tool_and_directory_before_and_after(tool: &str, edit: bool) {
        let root = tempdir().unwrap();
        let dir = root.path().join("project");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("file"), "text").unwrap();
        let source = Source::open(dir.clone(), Vec::new()).unwrap();
        let project = if edit {
            root.path().join("other")
        } else {
            dir.clone()
        };
        let lua = Lua::new();
        let handle = lua.create_userdata(source).unwrap();
        let pattern = if tool == GLOB_TOOL_NAME { "*" } else { "." };
        let args = lua
            .to_value(&json!({"tool":tool,"pattern":pattern}))
            .unwrap()
            .as_table()
            .unwrap()
            .clone();
        let allowed = Cell::new(true);
        let answer = view(&lua, handle.clone(), args.clone(), &project, edit, |name| {
            assert_eq!(tool, name);
            allowed.replace(false)
        })
        .await
        .unwrap();
        assert_eq!(answer, (None, Some(UNAVAILABLE.into())));
        fs::rename(&dir, root.path().join("old")).unwrap();
        fs::create_dir(&dir).unwrap();
        let answer = view(&lua, handle, args, &project, edit, |_| true)
            .await
            .unwrap();
        assert_eq!(answer, (None, Some(UNAVAILABLE.into())));
    }

    #[test_case(false; "no_silent_line_clipping")]
    #[test_case(true; "no_partial_results_after_byte_limit")]
    fn oversized_scans_fail(large: bool) {
        let dir = tempdir().unwrap();
        let query = Query {
            tool: Tool::Grep,
            pattern: "match".into(),
            path: None,
            include: None,
            limit: None,
        };
        if large {
            for i in 0..=SCAN_BYTES / FILE_BYTES {
                fs::File::create(dir.path().join(i.to_string()))
                    .unwrap()
                    .set_len(FILE_BYTES)
                    .unwrap();
            }
        } else {
            fs::write(
                dir.path().join("rows"),
                "match\n".repeat(MAX_LINES as usize + 1),
            )
            .unwrap();
        }
        let source = Source::open(dir.path().into(), Vec::new()).unwrap();
        assert_eq!(
            query.run(&source, &CancellationToken::new()),
            Err(TOO_BROAD)
        );
    }
}
