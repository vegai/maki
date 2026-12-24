//! Package-owned ACP files. The digest is compiled into the matching executable.
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use color_eyre::eyre::{Result, ensure, eyre};
use maki_agent::external::sha256_hex;
use maki_config::PluginsConfig;
use maki_pack::lockfile::Lockfile;
use maki_pack::paths::revision_dir;

use crate::pack::{DiscoveredPackage, Origin, lockfile_path, site_dir};
use crate::plugin_permissions::load_requested_permissions;

pub const NAME: &str = "acp";
const DIGEST: Option<&str> = option_env!("MAKI_ACP_DIGEST");
const API: &str = "1";
const MANIFEST: &str = "runtime.sha256";
const LEGACY: &str = "ACP override predates compatibility checks. Update its source and run /packupdate acp, or migrate to the bundled plugin.";

// A package upgrade can replace lazy modules between two turns.
static BUNDLE: OnceLock<Bundle> = OnceLock::new();

pub(crate) struct Bundle {
    dir: PathBuf,
    files: HashMap<PathBuf, String>,
}

impl Bundle {
    fn file(&self, name: &str) -> Result<&str> {
        self.files
            .get(&self.dir.join(name))
            .map(String::as_str)
            .ok_or_else(|| eyre!("missing ACP file {name}"))
    }

    pub(crate) fn entrypoints(&self) -> Vec<PathBuf> {
        let dir = self.dir.join("plugin");
        let mut files: Vec<_> = self
            .files
            .keys()
            .filter(|path| {
                path.parent() == Some(&dir) && path.extension().is_some_and(|ext| ext == "lua")
            })
            .cloned()
            .collect();
        files.sort();
        files
    }

    pub(crate) fn module(&self, path: &Path) -> Option<String> {
        self.files.get(path).cloned()
    }
}

pub(crate) fn pinned(dir: &Path) -> Option<&'static Bundle> {
    BUNDLE.get().filter(|bundle| bundle.dir == dir)
}

pub(crate) fn read(dir: &Path, path: &Path) -> io::Result<String> {
    match pinned(dir) {
        Some(bundle) => bundle
            .module(path)
            .ok_or_else(|| ErrorKind::NotFound.into()),
        None => fs::read_to_string(path),
    }
}

pub fn included() -> bool {
    DIGEST.is_some()
}

fn directory() -> Result<PathBuf> {
    let exe = env::current_exe()?;
    Ok(exe
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| eyre!("missing install prefix"))?
        .join("share/maki/acp"))
}

fn valid_revision(revision: &str) -> bool {
    revision.len() == 40 && revision.bytes().all(|c| c.is_ascii_hexdigit())
}

fn release(bundle: &Bundle) -> Result<(&str, &str)> {
    let file = bundle.file("release")?;
    let (rev, edition) = file
        .trim()
        .split_once(' ')
        .ok_or_else(|| eyre!("invalid ACP release metadata"))?;
    ensure!(
        valid_revision(rev) && matches!(edition, "vibe" | "private"),
        "invalid ACP release"
    );
    Ok((rev, edition))
}

fn check_api(dir: &Path) -> Result<bool> {
    let api = match fs::read_to_string(dir.join("acp-api")) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    ensure!(
        api.trim() == API,
        "incompatible ACP plugin, expected API {API}. Upgrade Maki and ACP together"
    );
    Ok(true)
}

fn compatibility(dir: &Path) -> Result<&'static str> {
    Ok(if check_api(dir)? {
        "compatible"
    } else {
        "compatibility unknown"
    })
}

fn verify(dir: &Path, digest: &str) -> Result<Bundle> {
    let manifest = fs::read_to_string(dir.join(MANIFEST))?;
    ensure!(
        sha256_hex(manifest.as_bytes()) == digest,
        "mismatched ACP release"
    );
    let mut sources = HashMap::new();
    let mut files = HashSet::from([dir.join(MANIFEST)]);
    for line in manifest.lines() {
        let (expected, name) = line
            .split_once("  ")
            .ok_or_else(|| eyre!("invalid ACP manifest"))?;
        let path = dir.join(name);
        files.insert(path.clone());
        ensure!(
            path.symlink_metadata()?.is_file(),
            "invalid ACP file {name}"
        );
        let bytes = fs::read(&path)?;
        ensure!(sha256_hex(&bytes) == expected, "mismatched ACP file {name}");
        sources.insert(path, String::from_utf8(bytes)?);
    }
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                dirs.push(entry.path());
            } else {
                ensure!(files.remove(&entry.path()), "unexpected ACP file");
            }
        }
    }
    ensure!(files.is_empty(), "incomplete ACP runtime");
    let bundle = Bundle {
        dir: dir.to_owned(),
        files: sources,
    };
    ensure!(
        bundle.file("acp-api")?.trim() == API,
        "incompatible ACP runtime"
    );
    Ok(bundle)
}

fn revision(dir: &Path) -> String {
    dir.file_name()
        .and_then(|s| s.to_str())
        .filter(|s| valid_revision(s))
        .map_or_else(|| "unknown".into(), |s| s[..12].to_owned())
}

fn managed_pin() -> Result<Option<String>> {
    let Some(path) = lockfile_path().filter(|path| path.exists()) else {
        return Ok(None);
    };
    let lock: Lockfile = serde_json::from_slice(&fs::read(path)?)?;
    let Some(entry) = lock.get(NAME) else {
        return Ok(None);
    };
    ensure!(valid_revision(&entry.rev), "invalid ACP pin");
    Ok(Some(entry.rev.clone()))
}

pub fn version() -> Result<String> {
    let discovery = crate::pack::discover_installed(false);
    ensure!(
        !discovery
            .problems
            .iter()
            .any(|issue| issue.name.as_deref() == Some(NAME)),
        "unreadable manual ACP override. Repair or remove the override"
    );
    if let Some(pkg) = discovery.packages.iter().find(|p| p.name == NAME) {
        let status = compatibility(&pkg.dir)?;
        return Ok(format!(
            "manual override (revision and edition unknown, {status})"
        ));
    }
    if let Some(pin) = managed_pin()? {
        let dir = revision_dir(&site_dir()?, NAME, &pin);
        ensure!(dir.is_dir(), "missing managed pin {}", &pin[..12]);
        let status = compatibility(&dir)?;
        return Ok(format!(
            "managed pin {} (edition unknown, {status}, requires active declaration)",
            &pin[..12]
        ));
    }
    let Some(digest) = DIGEST else {
        return Ok("no bundled runtime or managed pin".into());
    };
    let dir = directory()?;
    let bundle = verify(&dir, digest)?;
    let (rev, edition) = release(&bundle)?;
    Ok(format!("bundled {edition} {} (compatible)", &rev[..12]))
}

pub fn resolve(
    config: &mut PluginsConfig,
    packages: &mut Vec<DiscoveredPackage>,
    overridden: bool,
    warnings: &mut Vec<String>,
) {
    if !config.packages.iter().any(|name| name == NAME) {
        return;
    }
    if packages.iter().filter(|p| p.name == NAME).count() > 1 {
        packages.retain(|p| p.name != NAME);
        warnings.push("Multiple ACP overrides. Keep one manual or managed installation.".into());
        return;
    }
    if let Some(pkg) = packages.iter().find(|p| p.name == NAME) {
        match check_api(&pkg.dir) {
            Ok(false) if included() => warnings.push(format!(
                "Maki ACP API {API}, plugin {}. {LEGACY}",
                revision(&pkg.dir)
            )),
            Err(e) => {
                packages.retain(|p| p.name != NAME);
                warnings.push(format!("skipping ACP override: {e}"));
            }
            _ => {}
        }
        return;
    }
    if !overridden && let Some(digest) = DIGEST {
        match managed_pin() {
            Ok(None) => {}
            Ok(Some(pin)) => {
                warnings.push(format!(
                    "ACP pin {} has no active declaration. Restore maki.pack.add or remove the stale acp lock entry.",
                    &pin[..12]
                ));
                return;
            }
            Err(err) => {
                warnings.push(format!(
                    "Cannot check for an ACP override. Check pack-lock.json: {err}"
                ));
                return;
            }
        }
        match packaged(config, digest) {
            Ok(pkg) => packages.push(pkg),
            Err(e) => warnings.push(format!(
                "bundled ACP unavailable: {e}. Restart after an upgrade or reinstall the matching Maki package."
            )),
        }
    }
}

fn packaged(config: &mut PluginsConfig, digest: &str) -> Result<DiscoveredPackage> {
    let dir = directory()?;
    let bundle = if let Some(bundle) = BUNDLE.get() {
        bundle
    } else {
        let verified = verify(&dir, digest)?;
        BUNDLE.get_or_init(|| verified)
    };
    ensure!(
        dir == bundle.dir,
        "ACP install prefix changed. Restart Maki"
    );
    let (_, edition) = release(bundle)?;
    let requested = load_requested_permissions(&dir)?;
    ensure!(
        requested
            .names()
            .iter()
            .all(|name| matches!(name.as_str(), "fs_read" | "fs_write" | "run" | "env"))
            && requested.providers().is_empty(),
        "ACP needs additional grants"
    );
    if edition == "private" {
        config
            .opts
            .entry(NAME.to_owned())
            .or_default()
            .entry("adapter_dir")
            .or_insert_with(|| {
                dir.with_file_name("bridge")
                    .to_string_lossy()
                    .into_owned()
                    .into()
            });
    }
    Ok(DiscoveredPackage {
        name: NAME.to_owned(),
        dir,
        eager: true,
        requested,
        origin: Origin::Bundled,
        revision_guard: None,
    })
}

#[cfg(test)]
mod tests {
    use super::{API, MANIFEST, sha256_hex, verify};
    use std::fs;
    use tempfile::tempdir;
    use test_case::test_case;

    #[test_case("module.lua", "return 2"; "replaced_module")]
    #[test_case("extra.lua", "return 3"; "extra_module")]
    #[test_case("acp-api", "unknown"; "changed_api")]
    fn verified_lua_stays_pinned_until_restart(file: &str, replacement: &str) {
        const MODULE: &str = "module.lua";
        const SOURCE: &str = "return 1";
        let root = tempdir().unwrap();
        let dir = root.path();
        let mut manifest = String::new();
        for (name, data) in [(MODULE, SOURCE), ("acp-api", API)] {
            fs::write(dir.join(name), data).unwrap();
            manifest.push_str(&format!("{}  {name}\n", sha256_hex(data.as_bytes())));
        }
        fs::write(dir.join(MANIFEST), &manifest).unwrap();
        let digest = sha256_hex(manifest.as_bytes());
        let pinned = verify(dir, &digest).unwrap();
        fs::write(dir.join(file), replacement).unwrap();
        assert_eq!(pinned.module(&dir.join(MODULE)).as_deref(), Some(SOURCE));
        assert!(pinned.module(&dir.join("extra.lua")).is_none());
        assert!(verify(dir, &digest).is_err());
    }
}
