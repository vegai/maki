use std::collections::HashMap;
use std::fs::{self, DirBuilder};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf, absolute};

use maki_storage::permissions::{PERMISSION_BITS, PRIVATE_DIR_MODE};
use rustix::process::geteuid;
use thiserror::Error;
use tracing::debug;

use super::checks::{
    CLAUDE_DIR, CONFIG_DIR_ENV, OAUTH_TOKEN_ENV, PROXY_ENV, file_conflicts,
    global_config_conflicts, global_config_path, local_settings_dirs, skipped_settings,
};
use crate::api::workspace::checkout::{self, inside_checkout, resolve_missing};

const HOME_ENV: &str = "HOME";
const TMPDIR_ENV: &str = "TMPDIR";
const RUNTIME_DIR_ENV: &str = "XDG_RUNTIME_DIR";
const CACHE_HOME_ENV: &str = "XDG_CACHE_HOME";
const UNIX_TEMP_DIR: &str = "/tmp";
const FALLBACK_TEMP_DIR: &str = "/var/tmp";
const DEFAULT_CACHE_DIR: &str = ".cache";
const SCRATCH_DIRECTORY: &str = "maki/claude-code";
const FALLBACK_SCRATCH_PREFIX: &str = "maki-claude-code-";

#[derive(Debug, Error)]
pub(super) enum LaunchError {
    #[error(transparent)]
    Checkout(#[from] checkout::Error),
    #[error(
        "maki cannot find the Claude Code config directory. Pass one, or set CLAUDE_CONFIG_DIR or HOME."
    )]
    NoConfigDir,
    #[error("the Claude Code config directory {} is not an absolute path", .0.display())]
    RelativeConfigDir(PathBuf),
    #[error("maki cannot create a private scratch directory outside the project (requested {}). Set TMPDIR to an existing writable directory outside the project.", .0.display())]
    NoScratch(PathBuf),
}

pub(super) struct Launch {
    pub config_dir: PathBuf,
    pub denied: Vec<PathBuf>,
    pub scratch_base: PathBuf,
    pub conflicts: Vec<String>,
}

/// An empty value counts as unset.
fn env_path(vars: &HashMap<String, String>, name: &str) -> Option<PathBuf> {
    vars.get(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub(super) fn shell_secret_problem(env: &HashMap<String, String>) -> Option<String> {
    for (name, value) in env {
        let upper = name.to_ascii_uppercase();
        if upper == OAUTH_TOKEN_ENV {
            return Some(format!(
                "Claude Code passes {name} to its shell, where a coding worker can read it. Remove the variable and log in with `claude auth login`, or use the read profile."
            ));
        }
        if !PROXY_ENV.contains(&upper.as_str()) {
            continue;
        }
        let authority = value
            .split_once("://")
            .map_or(value.as_str(), |(_, rest)| rest)
            .split('/')
            .next()
            .unwrap_or_default();
        if authority.contains('@') {
            return Some(format!(
                "Claude Code passes {name} to its shell, where a coding worker can read the login in its URL. Use a proxy without a login in the URL, or use the read profile."
            ));
        }
    }
    None
}

/// Finds what a Claude Code launch from {cwd} must protect and where its
/// private files can go, and checks every file Claude Code reads whatever its
/// setting sources say.
pub(super) fn prepare_launch(
    vars: &HashMap<String, String>,
    configured: Option<PathBuf>,
    cwd: &Path,
) -> Result<Launch, LaunchError> {
    let home = env_path(vars, HOME_ENV);
    let given_dir = configured
        .filter(|dir| !dir.as_os_str().is_empty())
        .or_else(|| env_path(vars, CONFIG_DIR_ENV));
    let (config_dir, global_home) = match (given_dir, home.as_deref()) {
        (Some(dir), _) => (dir, None),
        (None, Some(home)) => (home.join(CLAUDE_DIR), Some(home)),
        (None, None) => return Err(LaunchError::NoConfigDir),
    };
    if !config_dir.is_absolute() {
        return Err(LaunchError::RelativeConfigDir(config_dir));
    }
    let cwd = cwd
        .canonicalize()
        .map_err(checkout::Error::path("resolve", cwd))?;
    let (local_dirs, git_dir) = local_settings_dirs(&cwd)?;
    let mut conflicts = file_conflicts(&skipped_settings(&config_dir, &cwd, &local_dirs));
    let project_dirs: Vec<PathBuf> = cwd
        .ancestors()
        .map(Path::to_path_buf)
        .chain(with_canonical(local_dirs.iter().cloned()))
        .collect();
    conflicts.extend(global_config_conflicts(
        &global_config_path(&config_dir, global_home),
        &project_dirs,
    ));
    let denied = with_canonical(local_dirs.into_iter().chain(git_dir));
    let temp_dir = env_path(vars, TMPDIR_ENV).unwrap_or_else(|| PathBuf::from(UNIX_TEMP_DIR));
    let temp_dir = absolute(&temp_dir).map_err(checkout::Error::path(
        "resolve the temporary directory",
        &temp_dir,
    ))?;
    let fallbacks = [
        env_path(vars, RUNTIME_DIR_ENV),
        env_path(vars, CACHE_HOME_ENV).or_else(|| home.map(|home| home.join(DEFAULT_CACHE_DIR))),
    ]
    .into_iter()
    .flatten()
    .map(|root| root.join(SCRATCH_DIRECTORY))
    .chain([PathBuf::from(FALLBACK_TEMP_DIR)
        .join(format!("{FALLBACK_SCRATCH_PREFIX}{}", geteuid().as_raw()))])
    .collect();
    let scratch_base = scratch_base(&temp_dir, &cwd, &denied, fallbacks)?;
    Ok(Launch {
        config_dir,
        denied,
        scratch_base,
        conflicts,
    })
}

/// {dirs} with the canonical spelling of each that has another one. A main
/// checkout and an external Git directory are found lexically, as Claude Code
/// finds them, so a link on the way gives them two spellings.
fn with_canonical(dirs: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut spellings = Vec::new();
    for dir in dirs {
        let canonical = dir.canonicalize().ok();
        for spelling in [Some(dir), canonical].into_iter().flatten() {
            if !spellings.contains(&spelling) {
                spellings.push(spelling);
            }
        }
    }
    spellings
}

/// {preferred} when it is a directory outside the checkout, else the first
/// fallback that is, or can be made, a 0700 directory of this user.
fn scratch_base(
    preferred: &Path,
    cwd: &Path,
    denied: &[PathBuf],
    fallbacks: Vec<PathBuf>,
) -> Result<PathBuf, LaunchError> {
    let outside = |path: &Path| path.to_str().is_some() && !inside_checkout(path, cwd, denied);
    if let Ok(base) = preferred.canonicalize()
        && base.is_dir()
        && outside(&base)
    {
        return Ok(base);
    }
    for path in fallbacks {
        let Ok(resolved) = resolve_missing(&path) else {
            continue;
        };
        if !outside(&resolved) {
            continue;
        }
        let mut builder = DirBuilder::new();
        builder.recursive(true);
        builder.mode(PRIVATE_DIR_MODE);
        if builder.create(&path).is_err() {
            continue;
        }
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        let mode = metadata.permissions().mode() & PERMISSION_BITS;
        if metadata.uid() != geteuid().as_raw() || mode != PRIVATE_DIR_MODE {
            debug!(
                path = %path.display(),
                uid = metadata.uid(),
                mode,
                "claude: skipping scratch fallback with unsafe ownership or permissions"
            );
            continue;
        }
        if let Ok(base) = path.canonicalize()
            && outside(&base)
        {
            return Ok(base);
        }
    }
    Err(LaunchError::NoScratch(preferred.to_owned()))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::env;
    use std::ffi::OsStr;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};
    use std::slice;

    use maki_storage::permissions::{PERMISSION_BITS, PRIVATE_DIR_MODE};
    use rustix::process::geteuid;
    use serde_json::json;
    use tempfile::tempdir;
    use test_case::test_case;

    use super::{
        CONFIG_DIR_ENV, HOME_ENV, LaunchError, TMPDIR_ENV, prepare_launch, scratch_base,
        shell_secret_problem,
    };
    use crate::api::claude::HOME_STATE_PREFIX;
    use crate::api::claude::checks::{
        ALLOWED_TOOLS_KEY, CLAUDE_DIR, GLOBAL_CONFIG_FILE, LOCAL_SETTINGS_FILE, SETTINGS_FILE,
        UNREADABLE_FILE,
    };
    use crate::api::workspace::checkout::{COMMONDIR, GIT_ENTRY, GITDIR_PREFIX};

    const SECRET: &str = "worker-secret";
    const TOOL: &str = "Bash";
    const LINK: &str = "link";
    const UNREADABLE_MODE: u32 = 0o000;
    const RELATIVE_TEMP: &str = ".relative-temp";
    const SCRATCH_FALLBACK: &str = "fallback";
    const UNSAFE_SCRATCH_MODE: u32 = 0o755;

    #[test_case("CLAUDE_CODE_OAUTH_TOKEN", SECRET, true ; "token")]
    #[test_case("claude_code_oauth_token", SECRET, true ; "lowercase_token")]
    #[test_case("HTTPS_PROXY", "http://user:worker-secret@proxy:3128/", true ; "proxy_password")]
    #[test_case("http_proxy", "worker-secret@proxy:3128", true ; "proxy_without_scheme")]
    #[test_case("all_proxy", "socks5://user:worker-secret@proxy:1080", true ; "all_proxy_password")]
    #[test_case("HTTPS_PROXY", "http://proxy:3128/a@b", false ; "path_is_not_a_login")]
    #[test_case("PATH", "/bin", false ; "no_secret")]
    fn coding_shell_refuses_secrets_without_disclosing_them(
        name: &str,
        value: &str,
        refused: bool,
    ) {
        let problem = shell_secret_problem(&HashMap::from([(name.into(), value.into())]));
        assert_eq!(problem.is_some(), refused);
        if let Some(problem) = problem {
            assert!(problem.contains(name));
            assert!(!problem.contains(SECRET));
        }
    }

    #[test]
    fn a_relative_tmpdir_gives_an_absolute_scratch_base() {
        let root = tempdir().unwrap();
        let cwd = root.path().join("project");
        fs::create_dir(&cwd).unwrap();
        let relative = tempfile::Builder::new()
            .prefix(RELATIVE_TEMP)
            .tempdir_in(env::current_dir().unwrap())
            .unwrap();
        let name = relative.path().file_name().unwrap().to_str().unwrap();
        let prepared = prepare_launch(
            &HashMap::from([(TMPDIR_ENV.into(), name.into())]),
            Some(root.path().join("login")),
            &cwd,
        )
        .unwrap();
        assert_eq!(
            prepared.scratch_base,
            relative.path().canonicalize().unwrap()
        );
    }

    #[test_case(None, None => matches Err(LaunchError::NoConfigDir) ; "no_config_dir")]
    #[test_case(Some("cfg"), None => matches Err(LaunchError::RelativeConfigDir(_)) ; "relative_config_dir")]
    #[test_case(None, Some("home") => matches Err(LaunchError::RelativeConfigDir(_)) ; "relative_home")]
    fn the_config_dir_must_be_absolute(
        config: Option<&str>,
        home: Option<&str>,
    ) -> Result<(), LaunchError> {
        let cwd = tempdir().unwrap();
        let vars: HashMap<String, String> = [(CONFIG_DIR_ENV, config), (HOME_ENV, home)]
            .into_iter()
            .filter_map(|(name, value)| Some((name.to_owned(), value?.to_owned())))
            .collect();
        prepare_launch(&vars, None, cwd.path()).map(drop)
    }

    #[test]
    fn denied_holds_the_canonical_cwd_and_conflicts_name_the_file() {
        let root = tempdir().unwrap();
        let home = root.path().join("home");
        let cwd = root.path().join("project");
        fs::create_dir_all(cwd.join(CLAUDE_DIR)).unwrap();
        fs::create_dir(&home).unwrap();
        let local = cwd.join(CLAUDE_DIR).join(LOCAL_SETTINGS_FILE);
        fs::write(&local, r#"{"apiKeyHelper":"x"}"#).unwrap();
        fs::write(
            home.join(HOME_STATE_PREFIX),
            allowed_tools_for(&root.path().canonicalize().unwrap()),
        )
        .unwrap();
        let alias = root.path().join("alias");
        symlink(&cwd, &alias).unwrap();
        let prepared = prepare_launch(&home_vars(&home), None, &alias).unwrap();
        let cwd = cwd.canonicalize().unwrap();
        assert_eq!(prepared.denied, slice::from_ref(&cwd));
        assert_eq!(prepared.conflicts.len(), 2, "{:?}", prepared.conflicts);
        assert!(prepared.conflicts[0].starts_with(&cwd.join(CLAUDE_DIR).display().to_string()));
        assert!(prepared.conflicts[1].contains(ALLOWED_TOOLS_KEY));
    }

    fn home_vars(home: &Path) -> HashMap<String, String> {
        HashMap::from([(HOME_ENV.into(), home.to_str().unwrap().into())])
    }

    fn allowed_tools_for(project: &Path) -> String {
        json!({ "projects": { project.to_str().unwrap(): { ALLOWED_TOOLS_KEY: [TOOL] } } })
            .to_string()
    }

    /// The config dir in `CLAUDE_CONFIG_DIR` replaces `~/.claude`, and its
    /// missing global config replaces `~/.claude.json`. An empty `configured`
    /// is unset, so the child, which keeps `CLAUDE_CONFIG_DIR`, reads the same.
    #[test_case(None ; "not_configured")]
    #[test_case(Some(PathBuf::new()) ; "empty_configured")]
    fn the_config_dir_env_hides_the_home_config(configured: Option<PathBuf>) {
        let root = tempdir().unwrap();
        let home = root.path().join("home");
        let default_dir = home.join(CLAUDE_DIR);
        let given = root.path().join("given");
        let cwd = root.path().join("project");
        for dir in [&default_dir, &given, &cwd] {
            fs::create_dir_all(dir).unwrap();
        }
        let routed = json!({ "apiKeyHelper": "x", "env": { "ANTHROPIC_API_KEY": SECRET } });
        for file in [
            default_dir.join(GLOBAL_CONFIG_FILE),
            default_dir.join(SETTINGS_FILE),
            home.join(HOME_STATE_PREFIX),
        ] {
            fs::write(file, routed.to_string()).unwrap();
        }
        let mut vars = home_vars(&home);
        vars.insert(CONFIG_DIR_ENV.into(), given.to_str().unwrap().into());
        let prepared = prepare_launch(&vars, configured, &cwd).unwrap();
        assert_eq!(prepared.conflicts, Vec::<String>::new());
        assert_eq!(prepared.config_dir, given);
    }

    #[test_case(true ; "a_directory")]
    #[test_case(false ; "an_unreadable_file")]
    fn a_global_config_maki_cannot_read_is_a_conflict(directory: bool) {
        if !directory && geteuid().is_root() {
            return;
        }
        let root = tempdir().unwrap();
        let (config_dir, cwd) = (root.path().join("config"), root.path().join("project"));
        fs::create_dir(&cwd).unwrap();
        let global = config_dir.join(GLOBAL_CONFIG_FILE);
        if directory {
            fs::create_dir_all(&global).unwrap();
        } else {
            fs::create_dir(&config_dir).unwrap();
            fs::write(&global, "{}").unwrap();
            fs::set_permissions(&global, fs::Permissions::from_mode(UNREADABLE_MODE)).unwrap();
        }
        let prepared = prepare_launch(&HashMap::new(), Some(config_dir), &cwd).unwrap();
        assert_eq!(prepared.conflicts.len(), 1, "{:?}", prepared.conflicts);
        assert!(
            prepared.conflicts[0].starts_with(&global.display().to_string())
                && prepared.conflicts[0].contains(UNREADABLE_FILE),
            "{:?}",
            prepared.conflicts
        );
    }

    /// The main checkout of a linked worktree is found lexically, so its
    /// entry, keyed by the canonical path, must refuse even when the worktree
    /// reaches it through a link.
    #[test_case(false ; "direct")]
    #[test_case(true ; "through_a_link")]
    fn a_worktrees_main_checkout_entry_cannot_allow_tools(linked: bool) {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (main, tree, home) = (root.join("main"), root.join("tree"), root.join("home"));
        let gitdir = main.join(GIT_ENTRY).join("worktrees/tree");
        fs::create_dir_all(&gitdir).unwrap();
        fs::write(gitdir.join(COMMONDIR), "../..\n").unwrap();
        fs::create_dir_all(&tree).unwrap();
        fs::create_dir(&home).unwrap();
        let reached = if linked {
            let link = root.join(LINK);
            symlink(&main, &link).unwrap();
            link
        } else {
            main.clone()
        };
        let pointed = reached.join(GIT_ENTRY).join("worktrees/tree");
        fs::write(
            tree.join(GIT_ENTRY),
            format!("{GITDIR_PREFIX} {}\n", pointed.display()),
        )
        .unwrap();
        fs::write(home.join(HOME_STATE_PREFIX), allowed_tools_for(&main)).unwrap();
        let prepared = prepare_launch(&home_vars(&home), None, &tree).unwrap();
        assert_eq!(prepared.conflicts.len(), 1, "{:?}", prepared.conflicts);
        assert!(prepared.conflicts[0].contains(ALLOWED_TOOLS_KEY));
        for denied in [&main, &main.join(GIT_ENTRY), &reached] {
            assert!(prepared.denied.contains(denied), "{:?}", prepared.denied);
        }
    }

    #[test_case(PRIVATE_DIR_MODE, true ; "private_fallback")]
    #[test_case(UNSAFE_SCRATCH_MODE, false ; "shared_fallback_is_refused")]
    fn scratch_fallback_requires_private_permissions(mode: u32, accepted: bool) {
        let project = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let fallback = outside.path().join(SCRATCH_FALLBACK);
        fs::create_dir(&fallback).unwrap();
        fs::set_permissions(&fallback, fs::Permissions::from_mode(mode)).unwrap();
        let result = scratch_base(project.path(), project.path(), &[], vec![fallback.clone()]);
        if accepted {
            assert_eq!(result.unwrap(), fallback.canonicalize().unwrap());
        } else {
            assert!(matches!(result, Err(LaunchError::NoScratch(path)) if path == project.path()));
            assert_eq!(
                fs::metadata(&fallback).unwrap().permissions().mode() & PERMISSION_BITS,
                mode
            );
        }
    }

    #[test_case(false ; "non_utf8_preferred_target")]
    #[test_case(true ; "non_utf8_fallback_target")]
    fn scratch_skips_paths_whose_resolved_names_are_not_utf8(fallback: bool) {
        let project = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let invalid = outside.path().join(OsStr::from_bytes(b"scratch-\xff"));
        fs::create_dir(&invalid).unwrap();
        fs::set_permissions(&invalid, fs::Permissions::from_mode(PRIVATE_DIR_MODE)).unwrap();
        let alias = outside.path().join("alias");
        symlink(&invalid, &alias).unwrap();
        let safe = outside.path().join(SCRATCH_FALLBACK);
        let preferred: PathBuf = if fallback {
            project.path().to_owned()
        } else {
            alias
        };
        let result = scratch_base(&preferred, project.path(), &[], vec![invalid, safe.clone()]);
        assert_eq!(result.unwrap(), safe.canonicalize().unwrap());
    }
}
