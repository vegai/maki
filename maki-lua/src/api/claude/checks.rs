//! The static file check: settings and global-config entries that Claude Code
//! applies whatever `--setting-sources` says, and that could change its login
//! route, its tool permissions or the environment maki chose for it.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use maki_storage::paths::normalize_path;
use serde_json::Value;

use super::HOME_STATE_PREFIX;
use crate::api::workspace::checkout::{
    COMMONDIR, Error, GIT_ENTRY, GIT_PATH_TOO_LARGE, MAX_GIT_PATH_BYTES, checkout_root,
    git_directory, limited_text,
};

pub(super) const OAUTH_TOKEN_ENV: &str = "CLAUDE_CODE_OAUTH_TOKEN";
pub(super) const CONFIG_DIR_ENV: &str = "CLAUDE_CONFIG_DIR";
pub(super) const PROXY_ENV: &[&str] = &["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"];
pub(super) const CLAUDE_DIR: &str = ".claude";
const ROUTE_ENV: &[&str] = &["CLAUDE_CODE_API_BASE_URL", OAUTH_TOKEN_ENV, CONFIG_DIR_ENV];
const ROUTE_ENV_PREFIXES: &[&str] = &["CLAUDE_CODE_USE_", "ANTHROPIC_"];
const HARMLESS_ENV: &[&str] = &[
    "CLAUDE_CODE_USE_COWORK_PLUGINS",
    "CLAUDE_CODE_USE_NATIVE_FILE_SEARCH",
    "CLAUDE_CODE_USE_POWERSHELL_TOOL",
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL_NAME",
    "ANTHROPIC_DEFAULT_FABLE_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_FABLE_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_CUSTOM_MODEL_OPTION",
    "ANTHROPIC_CUSTOM_MODEL_OPTION_NAME",
    "ANTHROPIC_CUSTOM_MODEL_OPTION_DESCRIPTION",
    "ANTHROPIC_CUSTOM_MODEL_OPTION_SUPPORTED_CAPABILITIES",
];
/// A settings `env` block is applied after startup, so these could undo the
/// launch environment maki chose.
const LAUNCH_ENV: &[&str] = &[
    "CLAUDE_CODE_DISABLE_ATTACHMENTS",
    "CLAUDE_CODE_DISABLE_WORKFLOWS",
    "CLAUDE_CODE_DISABLE_BACKGROUND_TASKS",
];
const ROUTE_SETTINGS: &[&str] = &[
    "apiKeyHelper",
    "awsAuthRefresh",
    "awsCredentialExport",
    "gcpAuthRefresh",
    "forceLoginOrgUUID",
];
const LOGIN_METHOD_KEY: &str = "forceLoginMethod";
const SUBSCRIPTION_LOGIN_METHOD: &str = "claudeai";
const ENV_KEY: &str = "env";
const PROJECTS_KEY: &str = "projects";
pub(super) const ALLOWED_TOOLS_KEY: &str = "allowedTools";
pub(super) const SETTINGS_FILE: &str = "settings.json";
pub(super) const LOCAL_SETTINGS_FILE: &str = "settings.local.json";
pub(super) const GLOBAL_CONFIG_FILE: &str = ".config.json";
pub(super) const UNREADABLE_FILE: &str = "maki cannot read it";
const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;
/// The global config also holds the history of every project, so it grows far
/// past a settings file.
const MAX_GLOBAL_CONFIG_BYTES: u64 = 16 * 1024 * 1024;
const SETTINGS_TOO_LARGE: &str = "settings file exceeds the byte limit";
const GLOBAL_CONFIG_TOO_LARGE: &str = "global config exceeds the byte limit";
const NOT_AN_OBJECT: &str = "is not a JSON object";

/// A new `CLAUDE_CODE_USE_*` cloud switch fails closed, and only the model
/// variables that Claude Code knows pass as `ANTHROPIC_*`.
fn routes_login(name: &str) -> bool {
    ROUTE_ENV.contains(&name)
        || (ROUTE_ENV_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
            && !HARMLESS_ENV.contains(&name))
}

/// Returns only the names, because `env` can hold secrets.
fn env_conflicts(settings: &Value) -> Vec<String> {
    let Some(env) = settings.get(ENV_KEY).and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut names: Vec<&String> = env
        .keys()
        .filter(|name| {
            let upper = name.to_ascii_uppercase();
            routes_login(&upper) || LAUNCH_ENV.contains(&upper.as_str())
        })
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| format!("{ENV_KEY}.{name}"))
        .collect()
}

fn settings_conflicts(settings: &Value) -> Vec<String> {
    let mut keys: Vec<String> = ROUTE_SETTINGS
        .iter()
        .filter(|key| settings.get(**key).is_some())
        .map(|key| (*key).to_owned())
        .collect();
    if settings
        .get(LOGIN_METHOD_KEY)
        .is_some_and(|method| method != SUBSCRIPTION_LOGIN_METHOD)
    {
        keys.push(LOGIN_METHOD_KEY.to_owned());
    }
    keys.extend(env_conflicts(settings));
    keys
}

/// A submodule has no `commondir` and returns `None`. Unreadable git paths must fail
/// because the primary checkout can contain local settings. Resolve paths lexically, as
/// Claude Code does.
fn main_checkout(git_file: &Path) -> io::Result<(Option<PathBuf>, PathBuf)> {
    let gitdir = git_directory(git_file)?;
    let common = match limited_text(
        &gitdir.join(COMMONDIR),
        MAX_GIT_PATH_BYTES,
        GIT_PATH_TOO_LARGE,
    ) {
        Ok(common) => common,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Ok((None, normalize_path(&gitdir)));
        }
        Err(e) => return Err(e),
    };
    let common = normalize_path(&gitdir.join(common.trim()));
    fs::metadata(&common)?;
    let main = common
        .parent()
        .filter(|_| common.file_name() == Some(GIT_ENTRY.as_ref()))
        .map(Path::to_path_buf);
    Ok((main, common))
}

/// Returns the directories whose `.claude/settings.local.json` Claude Code
/// can read from `cwd`: `cwd`, the repository root, and a worktree's primary
/// checkout. Also returns a worktree's or submodule's external Git directory.
pub(super) fn local_settings_dirs(cwd: &Path) -> Result<(Vec<PathBuf>, Option<PathBuf>), Error> {
    let mut dirs = vec![cwd.to_path_buf()];
    let root = checkout_root(cwd)?;
    let git = root.join(GIT_ENTRY);
    let Ok(meta) = fs::metadata(&git) else {
        return Ok((dirs, None));
    };
    if root != cwd {
        dirs.push(root);
    }
    if meta.is_dir() {
        return Ok((dirs, None));
    }
    let (main, git_dir) =
        main_checkout(&git).map_err(Error::path("examine the worktree of", &git))?;
    if let Some(main) = main
        && !dirs.contains(&main)
    {
        dirs.push(main);
    }
    Ok((dirs, Some(git_dir)))
}

/// Claude Code reads the project's `settings.json` only in the working
/// directory (checked on 2.1.284 from a subdirectory), but `settings.local.json`
/// in every dir of `local_dirs`.
pub(super) fn skipped_settings(
    config_dir: &Path,
    cwd: &Path,
    local_dirs: &[PathBuf],
) -> Vec<PathBuf> {
    let mut paths = vec![
        config_dir.join(SETTINGS_FILE),
        cwd.join(CLAUDE_DIR).join(SETTINGS_FILE),
    ];
    paths.extend(
        local_dirs
            .iter()
            .map(|dir| dir.join(CLAUDE_DIR).join(LOCAL_SETTINGS_FILE)),
    );
    paths
}

/// The JSON object in {path}, `None` when it is missing. Anything else that
/// keeps maki from checking it is pushed to {found} as a conflict, because an
/// unreadable file could hold an API key helper.
fn json_object(
    path: &Path,
    max_bytes: u64,
    too_large: &'static str,
    found: &mut Vec<String>,
) -> Option<Value> {
    let shown = path.display();
    let text = match limited_text(path, max_bytes, too_large) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return None,
        Err(e) => {
            found.push(format!("{shown}: {UNREADABLE_FILE} ({e})"));
            return None;
        }
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(value) if value.is_object() => Some(value),
        Ok(_) => {
            found.push(format!("{shown}: {NOT_AN_OBJECT}"));
            None
        }
        Err(e) => {
            found.push(format!("{shown}: {e}"));
            None
        }
    }
}

pub(super) fn file_conflicts(paths: &[PathBuf]) -> Vec<String> {
    let mut found = Vec::new();
    for path in paths {
        if let Some(settings) =
            json_object(path, MAX_SETTINGS_BYTES, SETTINGS_TOO_LARGE, &mut found)
        {
            let shown = path.display();
            found.extend(
                settings_conflicts(&settings)
                    .into_iter()
                    .map(|key| format!("{shown}: {key}")),
            );
        }
    }
    found
}

/// The file Claude Code reads its global config from: `.config.json` in the
/// config dir when that exists, else `.claude.json` in {home}, which is `None`
/// when the config dir was given and then holds that file instead (checked on
/// 2.1.339).
pub(super) fn global_config_path(config_dir: &Path, home: Option<&Path>) -> PathBuf {
    let preferred = config_dir.join(GLOBAL_CONFIG_FILE);
    if !fs::metadata(&preferred).is_err_and(|error| error.kind() == ErrorKind::NotFound) {
        return preferred;
    }
    home.unwrap_or(config_dir).join(HOME_STATE_PREFIX)
}

fn allows_tools(entry: &Value) -> bool {
    match entry.get(ALLOWED_TOOLS_KEY) {
        None | Some(Value::Null) => false,
        Some(Value::Array(tools)) => !tools.is_empty(),
        Some(_) => true,
    }
}

/// Claude Code applies the global config's `env` whatever the setting sources,
/// and the `allowedTools` of a project entry for the session dir, one of its
/// parents or its checkout never show in `get_settings`. A key also matches
/// through a link, so any spelling of one of {project_dirs} refuses.
pub(super) fn global_config_conflicts(path: &Path, project_dirs: &[PathBuf]) -> Vec<String> {
    let mut found = Vec::new();
    let Some(config) = json_object(
        path,
        MAX_GLOBAL_CONFIG_BYTES,
        GLOBAL_CONFIG_TOO_LARGE,
        &mut found,
    ) else {
        return found;
    };
    let shown = path.display();
    found.extend(
        env_conflicts(&config)
            .into_iter()
            .map(|key| format!("{shown}: {key}")),
    );
    if let Some(projects) = config.get(PROJECTS_KEY).and_then(Value::as_object) {
        let mut keys: Vec<&String> = projects
            .iter()
            .filter(|(key, entry)| {
                allows_tools(entry)
                    && (project_dirs.iter().any(|dir| Path::new(key) == dir)
                        || fs::canonicalize(key).is_ok_and(|key| project_dirs.contains(&key)))
            })
            .map(|(key, _)| key)
            .collect();
        keys.sort();
        found.extend(
            keys.into_iter()
                .map(|key| format!("{shown}: {PROJECTS_KEY}[{key}].{ALLOWED_TOOLS_KEY}")),
        );
    }
    found
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::ErrorKind;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    use rustix::fs::{CWD as AT_CWD, Mode, mkfifoat};
    use serde_json::{Value, json};
    use tempfile::{TempDir, tempdir};
    use test_case::test_case;

    use super::{
        ALLOWED_TOOLS_KEY, CLAUDE_DIR, COMMONDIR, Error, GIT_ENTRY, GLOBAL_CONFIG_FILE,
        GLOBAL_CONFIG_TOO_LARGE, HOME_STATE_PREFIX, MAX_GIT_PATH_BYTES, MAX_GLOBAL_CONFIG_BYTES,
        MAX_SETTINGS_BYTES, NOT_AN_OBJECT, SETTINGS_TOO_LARGE, UNREADABLE_FILE, file_conflicts,
        global_config_conflicts, global_config_path, limited_text, local_settings_dirs,
        settings_conflicts,
    };
    use crate::api::workspace::checkout::NOT_A_FILE;

    const SETTINGS_FIXTURE: &str = "settings.json";
    const SYNTAX_ERROR_AT: &str = "line 2 column 17";
    const TOOL: &str = "Bash";

    #[test]
    fn oversized_settings_fail_closed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FIXTURE);
        File::create(&path)
            .unwrap()
            .set_len(MAX_SETTINGS_BYTES + 1)
            .unwrap();
        assert!(file_conflicts(&[path])[0].contains(SETTINGS_TOO_LARGE));
    }

    #[test]
    fn oversized_utf8_settings_report_the_size_limit() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FIXTURE);
        let mut bytes = vec![b' '; MAX_SETTINGS_BYTES as usize];
        bytes.extend_from_slice("é".as_bytes());
        fs::write(&path, bytes).unwrap();
        let error = limited_text(&path, MAX_SETTINGS_BYTES, SETTINGS_TOO_LARGE).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("{SETTINGS_TOO_LARGE} ({MAX_SETTINGS_BYTES} bytes)")
        );
    }

    #[test_case(false ; "fifo")]
    #[test_case(true ; "device_symlink")]
    fn nonregular_settings_fail_without_waiting(device: bool) {
        let dir = tempdir().unwrap();
        let path = dir.path().join(SETTINGS_FIXTURE);
        if device {
            symlink("/dev/zero", &path).unwrap();
        } else {
            mkfifoat(AT_CWD, &path, Mode::RUSR | Mode::WUSR).unwrap();
        }
        assert!(file_conflicts(&[path])[0].contains(NOT_A_FILE));
    }

    #[test_case(json!({"apiKeyHelper":"/bin/helper","forceLoginMethod":"console","env":{"ANTHROPIC_API_KEY":"sk-ant-secret","ANTHROPIC_MODEL":"opus","FOO":"bar"}}) => json!(["apiKeyHelper", "forceLoginMethod", "env.ANTHROPIC_API_KEY"]) ; "credential_helper_and_env")]
    #[test_case(json!({"gcpAuthRefresh":"g","awsAuthRefresh":"a"}) => json!(["awsAuthRefresh", "gcpAuthRefresh"]) ; "cloud_credential_helpers")]
    #[test_case(json!({"env":{"CLAUDE_CODE_USE_VERTEX":"1","ANTHROPIC_BASE_URL":"u"}}) => json!(["env.ANTHROPIC_BASE_URL", "env.CLAUDE_CODE_USE_VERTEX"]) ; "cloud_routing_env")]
    #[test_case(json!({"forceLoginMethod":"claudeai"}) => json!([]) ; "subscription_login")]
    #[test_case(json!({"model":"opus"}) => json!([]) ; "no_login_keys")]
    #[test_case(json!({"awsCredentialExport":"a"}) => json!(["awsCredentialExport"]) ; "aws_credential_export")]
    #[test_case(json!({"forceLoginOrgUUID":"o"}) => json!(["forceLoginOrgUUID"]) ; "forced_login_org")]
    #[test_case(json!({"env":{"CLAUDE_CODE_API_BASE_URL":"u"}}) => json!(["env.CLAUDE_CODE_API_BASE_URL"]) ; "api_base_url_env")]
    #[test_case(json!({"env":{"CLAUDE_CONFIG_DIR":"/c"}}) => json!(["env.CLAUDE_CONFIG_DIR"]) ; "config_dir_env")]
    #[test_case(json!({"env":{"CLAUDE_CODE_DISABLE_ATTACHMENTS":"0"}}) => json!(["env.CLAUDE_CODE_DISABLE_ATTACHMENTS"]) ; "attachments_switch")]
    #[test_case(json!({"env":{"claude_code_disable_workflows":""}}) => json!(["env.claude_code_disable_workflows"]) ; "workflows_switch")]
    #[test_case(json!({"env":{"CLAUDE_CODE_DISABLE_BACKGROUND_TASKS":"0"}}) => json!(["env.CLAUDE_CODE_DISABLE_BACKGROUND_TASKS"]) ; "background_tasks_switch")]
    fn ignored_settings_cannot_select_a_different_route(settings: Value) -> Value {
        json!(settings_conflicts(&settings))
    }

    #[test]
    fn an_unreadable_or_odd_settings_file_counts_as_a_conflict() {
        let dir = tempdir().unwrap();
        let odd = dir.path().join("odd.json");
        fs::write(&odd, "[1]").unwrap();
        let unreadable = dir.path().join("dir.json");
        fs::create_dir(&unreadable).unwrap();
        let missing = dir.path().join("missing.json");
        let broken = dir.path().join("broken.json");
        fs::write(&broken, "{\n  \"apiKeyHelper\":").unwrap();
        let found = file_conflicts(&[odd, unreadable, missing, broken]);
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(found[0].ends_with(NOT_AN_OBJECT));
        assert!(found[1].contains(UNREADABLE_FILE));
        assert!(found[2].contains(SYNTAX_ERROR_AT), "{}", found[2]);
    }

    #[test]
    fn local_settings_reach_the_repository_root_and_a_worktrees_main_checkout() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let main = root.join("main");
        let tree = root.join("tree");
        let sub = tree.join("src");
        fs::create_dir_all(main.join(".git/worktrees/tree")).unwrap();
        fs::write(main.join(".git/worktrees/tree/commondir"), "../..\n").unwrap();
        fs::create_dir_all(&sub).unwrap();
        fs::write(
            tree.join(".git"),
            format!("gitdir: {}\n", main.join(".git/worktrees/tree").display()),
        )
        .unwrap();
        let (dirs, git_dir) = local_settings_dirs(&sub).unwrap();
        assert_eq!(dirs, [sub.clone(), tree, main.clone()]);
        assert_eq!(git_dir, Some(main.join(GIT_ENTRY)));
    }

    /// Returns a directory whose `.git` file holds `git_file`. Next to it are
    /// a superproject's submodule git directory and a primary checkout's
    /// worktree git directory, whose `commondir` file holds `commondir`.
    fn worktree(git_file: &[u8], commondir: Option<&[u8]>) -> (TempDir, PathBuf) {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let tree = root.join("wt");
        let gitdir = root.join("main/.git/worktrees/wt");
        fs::create_dir_all(root.join("super/.git/modules/sub")).unwrap();
        fs::create_dir_all(&gitdir).unwrap();
        if let Some(commondir) = commondir {
            fs::write(gitdir.join(COMMONDIR), commondir).unwrap();
        }
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join(GIT_ENTRY), git_file).unwrap();
        (dir, tree)
    }

    fn worktree_pointer(common: bool) -> (TempDir, PathBuf, PathBuf) {
        let (dir, tree) = worktree(b"gitdir: ../main/.git/worktrees/wt\n", Some(b"../..\n"));
        let path = if common {
            tree.join("../main/.git/worktrees/wt").join(COMMONDIR)
        } else {
            tree.join(GIT_ENTRY)
        };
        (dir, tree, path)
    }

    #[test_case(false ; "git_pointer")]
    #[test_case(true ; "commondir")]
    fn oversized_git_paths_fail_closed(common: bool) {
        let (_dir, tree, path) = worktree_pointer(common);
        File::create(path)
            .unwrap()
            .set_len(MAX_GIT_PATH_BYTES + 1)
            .unwrap();
        let error = local_settings_dirs(&tree).unwrap_err();
        assert!(
            matches!(error, Error::Path { source, .. } if source.kind() == ErrorKind::InvalidData)
        );
    }

    #[test_case(false, false ; "git_pointer_fifo")]
    #[test_case(false, true ; "git_pointer_device")]
    #[test_case(true, false ; "commondir_fifo")]
    #[test_case(true, true ; "commondir_device")]
    fn nonregular_git_paths_fail_without_waiting(common: bool, device: bool) {
        let (_dir, tree, path) = worktree_pointer(common);
        fs::remove_file(&path).unwrap();
        if device {
            symlink("/dev/zero", &path).unwrap();
        } else {
            mkfifoat(AT_CWD, &path, Mode::RUSR | Mode::WUSR).unwrap();
        }
        let error = local_settings_dirs(&tree).unwrap_err();
        assert!(matches!(error, Error::Path { source, .. } if source.to_string() == NOT_A_FILE));
    }

    /// Claude Code follows a `.git` link, so a link to a worktree's `.git`
    /// file still leads to the primary checkout.
    #[test]
    fn a_linked_git_file_still_reaches_the_main_checkout() {
        let (_dir, tree) = worktree(b"gitdir: ../main/.git/worktrees/wt\n", Some(b"../..\n"));
        let linked = tree.with_file_name("linked");
        fs::create_dir(&linked).unwrap();
        symlink(tree.join(GIT_ENTRY), linked.join(GIT_ENTRY)).unwrap();
        let main = tree.with_file_name("main");
        assert_eq!(local_settings_dirs(&linked).unwrap().0, [linked, main]);
    }

    /// A submodule does not use its superproject's local settings.
    #[test]
    fn a_submodule_adds_no_other_checkout() {
        let (_dir, tree) = worktree(b"gitdir: ../super/.git/modules/sub\n", None);
        assert_eq!(local_settings_dirs(&tree).unwrap().0, [tree]);
    }

    /// An unreadable worktree file, or a missing primary checkout, leaves
    /// that checkout's local settings unchecked, which is an error.
    #[test_case(b"gitdir: ../main/.git/worktrees/wt\n", Some(b"\xff") ; "an_unreadable_commondir")]
    #[test_case(b"gitdir: \xff\n", None ; "a_git_file_that_is_not_utf8")]
    #[test_case(b"gitdir: ../main/.git/worktrees/wt\n", Some(b"../../../moved/.git\n") ; "a_moved_primary_checkout")]
    fn a_worktree_that_cannot_be_read_is_an_error(git_file: &[u8], commondir: Option<&[u8]>) {
        let (_dir, tree) = worktree(git_file, commondir);
        let error = local_settings_dirs(&tree).unwrap_err();
        let git = tree.join(GIT_ENTRY);
        assert!(
            matches!(&error, Error::Path { path, .. } if *path == git),
            "{error}"
        );
    }

    enum GlobalConfig {
        Preferred,
        GivenDir,
        Home,
    }

    #[test_case(GlobalConfig::Preferred, true ; "config_json_wins_in_a_given_dir")]
    #[test_case(GlobalConfig::Preferred, false ; "config_json_wins_in_the_default_dir")]
    #[test_case(GlobalConfig::GivenDir, true ; "a_given_dir_replaces_home")]
    #[test_case(GlobalConfig::Home, false ; "home_without_a_given_dir")]
    fn the_global_config_path_follows_claude_code(expected: GlobalConfig, given: bool) {
        let home = tempdir().unwrap();
        let config_dir = home.path().join(CLAUDE_DIR);
        fs::create_dir(&config_dir).unwrap();
        fs::write(config_dir.join(HOME_STATE_PREFIX), "{}").unwrap();
        fs::write(home.path().join(HOME_STATE_PREFIX), "{}").unwrap();
        let want = match expected {
            GlobalConfig::Preferred => {
                let path = config_dir.join(GLOBAL_CONFIG_FILE);
                fs::write(&path, "{}").unwrap();
                path
            }
            GlobalConfig::GivenDir => config_dir.join(HOME_STATE_PREFIX),
            GlobalConfig::Home => home.path().join(HOME_STATE_PREFIX),
        };
        let default_home = (!given).then_some(home.path());
        assert_eq!(global_config_path(&config_dir, default_home), want);
    }

    fn global_config(value: &Value) -> (TempDir, PathBuf) {
        let dir = tempdir().unwrap();
        let path = dir.path().join(HOME_STATE_PREFIX);
        fs::write(&path, value.to_string()).unwrap();
        (dir, path)
    }

    #[test]
    fn the_global_config_env_follows_the_settings_rules() {
        let (_dir, path) = global_config(&json!({
            "env": {"ANTHROPIC_BASE_URL": "u", "CLAUDE_CODE_DISABLE_WORKFLOWS": "0", "EDITOR": "vi"},
            "apiKeyHelper": "ignored here",
        }));
        let found = global_config_conflicts(&path, &[]);
        let shown = path.display();
        assert_eq!(
            found,
            [
                format!("{shown}: env.ANTHROPIC_BASE_URL"),
                format!("{shown}: env.CLAUDE_CODE_DISABLE_WORKFLOWS"),
            ]
        );
    }

    #[test_case("/work/repo/src", json!([TOOL]), true ; "cwd_entry")]
    #[test_case("/work", json!([TOOL]), true ; "ancestor_entry")]
    #[test_case("/work/repo/", json!([TOOL]), true ; "git_root_entry_with_a_slash")]
    #[test_case("/main", json!([TOOL]), true ; "main_checkout_entry")]
    #[test_case("/work/repo/src", json!(TOOL), true ; "tools_that_are_not_a_list")]
    #[test_case("/work/repo/src", json!([]), false ; "empty_tools")]
    #[test_case("/work/repo/src", json!(null), false ; "null_tools")]
    #[test_case("/work/repo/src/deeper", json!([TOOL]), false ; "a_subdirectory_entry")]
    #[test_case("/elsewhere", json!([TOOL]), false ; "an_unrelated_entry")]
    fn project_entries_cannot_allow_tools(key: &str, tools: Value, refused: bool) {
        let (_dir, path) = global_config(&json!({
            "projects": { key: { ALLOWED_TOOLS_KEY: tools, "hasTrustDialogAccepted": true } },
        }));
        let cwd = Path::new("/work/repo/src");
        let dirs: Vec<PathBuf> = cwd
            .ancestors()
            .map(Path::to_path_buf)
            .chain([PathBuf::from("/main")])
            .collect();
        let found = global_config_conflicts(&path, &dirs);
        assert_eq!(!found.is_empty(), refused, "{found:?}");
        if refused {
            assert!(found[0].contains(ALLOWED_TOOLS_KEY), "{found:?}");
        }
    }

    #[test]
    fn a_project_key_spelled_through_a_link_refuses() {
        let root = tempdir().unwrap();
        let cwd = root.path().canonicalize().unwrap().join("cwd");
        fs::create_dir(&cwd).unwrap();
        let link = root.path().join("link");
        symlink(&cwd, &link).unwrap();
        let (_dir, path) = global_config(&json!({
            "projects": { link.to_str().unwrap(): { ALLOWED_TOOLS_KEY: [TOOL] } },
        }));
        let found = global_config_conflicts(&path, &[cwd]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains(ALLOWED_TOOLS_KEY), "{found:?}");
    }

    #[test]
    fn a_global_config_past_the_settings_cap_is_read() {
        let (_dir, path) = global_config(&json!({
            "history": "x".repeat(MAX_SETTINGS_BYTES as usize),
            "env": {"ANTHROPIC_API_KEY": "secret"},
        }));
        let found = global_config_conflicts(&path, &[]);
        assert_eq!(
            found,
            [format!("{}: env.ANTHROPIC_API_KEY", path.display())]
        );
    }

    #[test]
    fn an_oversized_global_config_fails_closed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join(HOME_STATE_PREFIX);
        File::create(&path)
            .unwrap()
            .set_len(MAX_GLOBAL_CONFIG_BYTES + 1)
            .unwrap();
        let found = global_config_conflicts(&path, &[]);
        assert!(found[0].contains(GLOBAL_CONFIG_TOO_LARGE), "{found:?}");
    }

    #[test]
    fn a_missing_global_config_has_no_conflicts() {
        let dir = tempdir().unwrap();
        assert!(global_config_conflicts(&dir.path().join(HOME_STATE_PREFIX), &[]).is_empty());
    }
}
