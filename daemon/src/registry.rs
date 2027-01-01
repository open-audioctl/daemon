//! Driver manifest discovery, precedence resolution, security enforcement, and directory watching.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use open_audioctl_contract::{DriverManifest, SCHEMA_VERSION_V1};

use crate::recommendations::Reason;

/// One watched manifest directory paired with its allowed executable prefix directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchDir {
    /// Directory containing `<vendor>.toml` manifests.
    pub manifest_dir: PathBuf,
    /// Directory under which canonicalized `exec` binaries MUST reside.
    pub allowed_exec_dir: PathBuf,
}

/// Validated, ready-to-spawn driver manifest entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledDriver {
    /// Validated `manifest.toml` contents.
    pub manifest: DriverManifest,
    /// Path to the winning `*.toml` manifest file.
    pub manifest_path: PathBuf,
    /// Canonicalized, security-checked executable path.
    pub canonical_exec: PathBuf,
    /// Fingerprint of manifest + binary metadata used to detect upgrades.
    pub revision_fingerprint: u64,
}

/// Diagnostic recorded when a manifest is rejected or conflicts with another manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestDiagnostic {
    /// Path of the offending manifest file.
    pub path: PathBuf,
    /// Concise reason for rejection.
    pub reason: String,
    driver_id: Option<String>,
    kind: Reason,
}

/// Snapshot of all valid installed drivers and any manifest diagnostics.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegistrySnapshot {
    /// Valid installed drivers keyed by canonical `driver_id`.
    pub drivers: BTreeMap<String, InstalledDriver>,
    /// Rejected or conflicting manifests.
    pub diagnostics: Vec<ManifestDiagnostic>,
    /// Winning manifests which shadow another valid installation of the same driver.
    pub(crate) overrides: BTreeSet<String>,
}

impl RegistrySnapshot {
    pub(crate) fn rejection(&self, driver_id: &str) -> Option<Reason> {
        self.diagnostics
            .iter()
            .find(|diagnostic| diagnostic.driver_id.as_deref() == Some(driver_id))
            .map(|diagnostic| diagnostic.kind)
    }
}

/// Manifest registry resolving driver manifests across watched directories in precedence order.
#[derive(Debug, Clone)]
pub struct ManifestRegistry {
    search_dirs: Vec<SearchDir>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RegistryMode {
    Live,
    Fixture,
}

impl ManifestRegistry {
    /// Construct a live-mode registry from standard XDG + system search directories:
    /// 1. `$XDG_DATA_HOME/open-audioctl/drivers` (default `~/.local/share/open-audioctl/drivers`)
    /// 2. `/usr/local/share/open-audioctl/drivers`
    /// 3. `/usr/share/open-audioctl/drivers`
    ///
    /// Live mode strictly ignores `OPEN_AUDIOCTL_MANIFEST_DIRS` and `OPEN_AUDIOCTL_PREFIX_MAP`.
    #[must_use]
    pub fn system_default() -> Self {
        let xdg = std::env::var("XDG_DATA_HOME").ok();
        let home = std::env::var("HOME").ok();
        Self::from_env_inputs(
            None,
            None,
            xdg.as_deref(),
            home.as_deref(),
            RegistryMode::Live,
        )
    }

    /// Construct a fixture-mode registry (used ONLY when `--fixture-dir` is passed).
    ///
    /// Honors `OPEN_AUDIOCTL_MANIFEST_DIRS` (colon-separated manifest directories replacing the
    /// default system search paths) and `OPEN_AUDIOCTL_PREFIX_MAP`
    /// (`<manifest_dir>=<allowed_exec_dir>;...`).
    #[must_use]
    pub fn for_fixture_mode() -> Self {
        let manifest_dirs = std::env::var("OPEN_AUDIOCTL_MANIFEST_DIRS").ok();
        let prefix_map = std::env::var("OPEN_AUDIOCTL_PREFIX_MAP").ok();
        let xdg = std::env::var("XDG_DATA_HOME").ok();
        let home = std::env::var("HOME").ok();
        Self::from_env_inputs(
            manifest_dirs.as_deref(),
            prefix_map.as_deref(),
            xdg.as_deref(),
            home.as_deref(),
            RegistryMode::Fixture,
        )
    }

    fn from_env_inputs(
        manifest_dirs_env: Option<&str>,
        prefix_map_env: Option<&str>,
        xdg_data_home: Option<&str>,
        home: Option<&str>,
        mode: RegistryMode,
    ) -> Self {
        let prefix_map = if mode == RegistryMode::Fixture {
            parse_prefix_map(prefix_map_env.unwrap_or_default())
        } else {
            BTreeMap::new()
        };
        let user_dirs = resolve_user_dirs(xdg_data_home, home);

        if mode == RegistryMode::Fixture
            && let Some(raw_dirs) = manifest_dirs_env
        {
            let custom_dirs: Vec<PathBuf> = raw_dirs
                .split(':')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect();
            if !custom_dirs.is_empty() {
                let search_dirs = custom_dirs
                    .into_iter()
                    .map(|manifest_dir| {
                        let allowed_exec_dir = prefix_map
                            .get(&manifest_dir)
                            .cloned()
                            .or_else(|| {
                                user_dirs.as_ref().and_then(|(u_mf, u_exec)| {
                                    (*u_mf == manifest_dir).then(|| u_exec.clone())
                                })
                            })
                            .unwrap_or_else(|| derive_exec_dir_from_manifest_dir(&manifest_dir));
                        SearchDir {
                            manifest_dir,
                            allowed_exec_dir,
                        }
                    })
                    .collect();
                return Self { search_dirs };
            }
        }

        let mut dirs = Vec::with_capacity(3);
        if let Some((user_manifests, default_user_exec)) = user_dirs {
            let allowed_exec_dir = prefix_map
                .get(&user_manifests)
                .cloned()
                .unwrap_or(default_user_exec);
            dirs.push(SearchDir {
                manifest_dir: user_manifests,
                allowed_exec_dir,
            });
        }

        let local_manifests = PathBuf::from("/usr/local/share/open-audioctl/drivers");
        dirs.push(SearchDir {
            allowed_exec_dir: prefix_map
                .get(&local_manifests)
                .cloned()
                .unwrap_or_else(|| PathBuf::from("/usr/local/lib/open-audioctl/drivers")),
            manifest_dir: local_manifests,
        });

        let sys_manifests = PathBuf::from("/usr/share/open-audioctl/drivers");
        dirs.push(SearchDir {
            allowed_exec_dir: prefix_map
                .get(&sys_manifests)
                .cloned()
                .unwrap_or_else(|| PathBuf::from("/usr/lib/open-audioctl/drivers")),
            manifest_dir: sys_manifests,
        });

        Self { search_dirs: dirs }
    }

    /// Construct a registry with explicit search directories (ordered highest to lowest priority).
    #[must_use]
    pub fn with_dirs(search_dirs: Vec<SearchDir>) -> Self {
        Self { search_dirs }
    }

    /// Return the configured search directories.
    #[must_use]
    pub fn search_dirs(&self) -> &[SearchDir] {
        &self.search_dirs
    }

    /// Scan all watched directories, validate manifests and executables, resolve precedence,
    /// and reject same-directory `driver_id` collisions.
    #[must_use]
    pub fn scan(&self) -> RegistrySnapshot {
        let mut result = RegistrySnapshot::default();
        let mut claimed_ids: BTreeSet<String> = BTreeSet::new();

        for search in &self.search_dirs {
            let Ok(entries) = fs::read_dir(&search.manifest_dir) else {
                continue;
            };
            let mut toml_paths: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|ext| ext == "toml"))
                .collect();
            toml_paths.sort();

            let mut dir_candidates: BTreeMap<String, Vec<InstalledDriver>> = BTreeMap::new();
            for path in toml_paths {
                match load_and_validate_manifest(&path, &search.allowed_exec_dir) {
                    Ok(installed) => {
                        dir_candidates
                            .entry(installed.manifest.driver_id.clone())
                            .or_default()
                            .push(installed);
                    }
                    Err(diagnostic) => result.diagnostics.push(diagnostic),
                }
            }

            for (driver_id, entries) in dir_candidates {
                if entries.len() > 1 {
                    // Duplicate driver_id in the SAME directory is a conflict: reject all of them.
                    for item in entries {
                        result.diagnostics.push(ManifestDiagnostic {
                            path: item.manifest_path,
                            driver_id: Some(driver_id.clone()),
                            kind: Reason::InvalidManifest,
                            reason: format!(
                                "duplicate driver_id {driver_id:?} within directory {}",
                                search.manifest_dir.display()
                            ),
                        });
                    }
                    claimed_ids.insert(driver_id);
                    continue;
                }
                if claimed_ids.contains(&driver_id) {
                    // Higher-precedence directory already claimed this driver_id.
                    if result.drivers.contains_key(&driver_id) {
                        result.overrides.insert(driver_id);
                    }
                    continue;
                }
                if let Some(installed) = entries.into_iter().next() {
                    claimed_ids.insert(driver_id.clone());
                    result.drivers.insert(driver_id, installed);
                }
            }
        }

        result
    }

    /// Compute a cheap metadata fingerprint over watched directories (including nearest existing
    /// parent when a watched dir does not exist yet), manifest files, and referenced executables.
    #[must_use]
    pub fn watch_fingerprint(&self) -> u64 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut h = DefaultHasher::new();
        for search in &self.search_dirs {
            search.manifest_dir.hash(&mut h);
            if let Ok(entries) = fs::read_dir(&search.manifest_dir) {
                true.hash(&mut h);
                let mut paths: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|ext| ext == "toml"))
                    .collect();
                paths.sort();
                for path in paths {
                    path.hash(&mut h);
                    hash_file_meta(&path, &mut h);
                    if let Ok(raw) = fs::read_to_string(&path)
                        && let Ok(manifest) = toml::from_str::<DriverManifest>(&raw)
                    {
                        manifest.exec.hash(&mut h);
                        hash_file_meta(Path::new(&manifest.exec), &mut h);
                    }
                }
            } else {
                false.hash(&mut h);
                // Also fingerprint nearest existing ancestor so first-time creation is noticed.
                let mut cur = search.manifest_dir.parent();
                while let Some(dir) = cur {
                    if let Ok(meta) = fs::metadata(dir) {
                        dir.hash(&mut h);
                        hash_meta(&meta, &mut h);
                        break;
                    }
                    cur = dir.parent();
                }
            }
        }
        h.finish()
    }
}

fn resolve_user_dirs(
    xdg_data_home: Option<&str>,
    home: Option<&str>,
) -> Option<(PathBuf, PathBuf)> {
    let xdg = xdg_data_home.map(str::trim).filter(|s| !s.is_empty());
    let home_dir = home.map(str::trim).filter(|s| !s.is_empty());

    let manifests = if let Some(xdg_dir) = xdg {
        PathBuf::from(xdg_dir).join("open-audioctl/drivers")
    } else {
        PathBuf::from(home_dir?).join(".local/share/open-audioctl/drivers")
    };

    // Match install-local.sh: user drivers live under $HOME/.local/lib/open-audioctl/drivers
    // whenever $HOME is set, falling back to $XDG_DATA_HOME/../lib/open-audioctl/drivers only
    // when $HOME is unset.
    let exec_dir = if let Some(h) = home_dir {
        PathBuf::from(h).join(".local/lib/open-audioctl/drivers")
    } else {
        let xdg_dir = xdg?;
        let xdg_path = PathBuf::from(xdg_dir);
        xdg_path
            .parent()
            .map_or_else(|| xdg_path.clone(), Path::to_path_buf)
            .join("lib/open-audioctl/drivers")
    };

    Some((manifests, exec_dir))
}

fn derive_exec_dir_from_manifest_dir(manifest_dir: &Path) -> PathBuf {
    let base = manifest_dir
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .unwrap_or(manifest_dir);
    base.join("lib/open-audioctl/drivers")
}

fn parse_prefix_map(raw: &str) -> BTreeMap<PathBuf, PathBuf> {
    let mut map = BTreeMap::new();
    for entry in raw.split(';').filter(|s| !s.trim().is_empty()) {
        if let Some((lhs, rhs)) = entry.split_once('=') {
            let k = PathBuf::from(lhs.trim());
            let v = PathBuf::from(rhs.trim());
            if !k.as_os_str().is_empty() && !v.as_os_str().is_empty() {
                map.insert(k, v);
            }
        }
    }
    map
}

fn load_and_validate_manifest(
    manifest_path: &Path,
    allowed_exec_dir: &Path,
) -> Result<InstalledDriver, ManifestDiagnostic> {
    let reject = |id: Option<&'_ str>, kind, reason| ManifestDiagnostic {
        path: manifest_path.to_owned(),
        driver_id: id.map(str::to_owned),
        kind,
        reason,
    };
    // Only fall back to the conventional <driver_id>.toml when parsing was impossible.
    let stem = manifest_path.file_stem().and_then(|stem| stem.to_str());
    let invalid = |reason| reject(stem, Reason::InvalidManifest, reason);
    let manifest_meta = fs::metadata(manifest_path).map_err(|err| {
        reject(
            stem,
            io_reason(&err, Reason::InvalidManifest),
            format!("failed to stat manifest: {err}"),
        )
    })?;
    if !manifest_meta.is_file() {
        return Err(invalid("manifest path is not a regular file".to_owned()));
    }
    if manifest_meta.permissions().mode() & 0o022 != 0 {
        return Err(invalid(
            "manifest file has insecure group/world write permissions".to_owned(),
        ));
    }

    let raw = fs::read_to_string(manifest_path).map_err(|err| {
        reject(
            stem,
            io_reason(&err, Reason::InvalidManifest),
            format!("failed reading manifest: {err}"),
        )
    })?;
    let manifest: DriverManifest = toml::from_str(&raw).map_err(|err| {
        let partial = toml::from_str::<toml::Table>(&raw).ok();
        let id = partial
            .as_ref()
            .and_then(|table| table.get("driver_id"))
            .and_then(toml::Value::as_str);
        reject(
            id.or(stem),
            Reason::InvalidManifest,
            format!("invalid manifest TOML: {err}"),
        )
    })?;

    let id = Some(manifest.driver_id.as_str());
    if let Err(errs) = manifest.validate() {
        let kind = if manifest.contract_version != SCHEMA_VERSION_V1 || manifest.schema_version != 1
        {
            Reason::Incompatible
        } else {
            Reason::InvalidManifest
        };
        return Err(reject(
            id,
            kind,
            format!("manifest validation failed: {}", errs.join("; ")),
        ));
    }

    let (canonical_exec, exec_meta) = resolve_and_verify_exec(&manifest.exec, allowed_exec_dir)
        .map_err(|(kind, reason)| reject(id, kind, reason))?;
    let revision_fingerprint = compute_entry_fingerprint(&manifest_meta, &exec_meta, &raw);
    Ok(InstalledDriver {
        manifest,
        manifest_path: manifest_path.to_path_buf(),
        canonical_exec,
        revision_fingerprint,
    })
}

fn io_reason(err: &std::io::Error, fallback: Reason) -> Reason {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        Reason::AccessDenied
    } else {
        fallback
    }
}

fn checked_driver_directory(allowed_exec_dir: &Path) -> Result<PathBuf, (Reason, String)> {
    let canonical = fs::canonicalize(allowed_exec_dir).map_err(|err| {
        (
            io_reason(&err, Reason::BinaryUnavailable),
            format!(
                "allowed driver directory {} unavailable: {err}",
                allowed_exec_dir.display()
            ),
        )
    })?;
    let meta = fs::metadata(&canonical).map_err(|err| {
        (
            io_reason(&err, Reason::BinaryUnavailable),
            format!("failed to stat allowed driver directory: {err}"),
        )
    })?;
    if !meta.is_dir() {
        return Err((
            Reason::BinaryUnavailable,
            "allowed driver prefix is not a directory".to_owned(),
        ));
    }
    if meta.permissions().mode() & 0o022 != 0 {
        return Err((
            Reason::InvalidManifest,
            "allowed driver directory has insecure group/world write permissions".to_owned(),
        ));
    }
    Ok(canonical)
}

fn resolve_and_verify_exec(
    raw_exec: &str,
    allowed_exec_dir: &Path,
) -> Result<(PathBuf, fs::Metadata), (Reason, String)> {
    let invalid = |message| (Reason::InvalidManifest, message);
    let unavailable =
        |err: &std::io::Error, message| (io_reason(err, Reason::BinaryUnavailable), message);
    let exec_path = Path::new(raw_exec);
    if !exec_path.is_absolute() {
        return Err(invalid(format!(
            "exec must be an absolute path: {raw_exec:?}"
        )));
    }
    let canonical_allowed = checked_driver_directory(allowed_exec_dir)?;
    if exec_path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(invalid(format!("exec {raw_exec:?} must not contain '..'")));
    }
    let Some(parent) = exec_path.parent() else {
        return Err(invalid(format!(
            "exec {raw_exec:?} has no parent directory"
        )));
    };
    let exec_parent = fs::canonicalize(parent).map_err(|err| {
        unavailable(
            &err,
            format!("exec parent directory unavailable: {raw_exec:?}"),
        )
    })?;
    if !exec_parent.starts_with(&canonical_allowed) {
        return Err(invalid(format!(
            "exec {raw_exec:?} must reside under {}",
            canonical_allowed.display()
        )));
    }

    let canonical_exec = fs::canonicalize(exec_path)
        .map_err(|err| unavailable(&err, format!("exec {raw_exec:?} cannot be resolved: {err}")))?;
    let in_drivers = canonical_exec.starts_with(&canonical_allowed);
    let in_releases = canonical_allowed
        .parent()
        .map(|p| p.join("releases"))
        .and_then(|r| fs::canonicalize(r).ok())
        .is_some_and(|rel_root| {
            let Ok(rel_tail) = canonical_exec.strip_prefix(&rel_root) else {
                return false;
            };
            let Some(exec_dir) = canonical_exec.parent() else {
                return false;
            };
            if exec_dir == rel_root || rel_tail.components().next().is_none() {
                return false;
            }
            // Verify non-group/world-writable permissions on releases/ and every subdirectory
            // down to canonical_exec (including the immediate release subdirectory).
            let mut cur = exec_dir;
            loop {
                let ok = fs::metadata(cur)
                    .is_ok_and(|m| m.is_dir() && (m.permissions().mode() & 0o022 == 0));
                if !ok {
                    return false;
                }
                if cur == rel_root {
                    return true;
                }
                let Some(parent) = cur.parent() else {
                    return false;
                };
                cur = parent;
            }
        });
    if !in_drivers && !in_releases {
        return Err(invalid(format!(
            "exec {} escapes allowed driver prefix {}",
            canonical_exec.display(),
            canonical_allowed.display()
        )));
    }

    let exec_meta = fs::metadata(&canonical_exec)
        .map_err(|err| unavailable(&err, format!("failed to stat exec: {err}")))?;
    if !exec_meta.is_file() {
        return Err((
            Reason::BinaryUnavailable,
            "exec target is not a regular file".to_owned(),
        ));
    }
    let mode = exec_meta.permissions().mode();
    if mode & 0o111 == 0 {
        return Err((
            Reason::BinaryUnavailable,
            "exec target is not executable".to_owned(),
        ));
    }
    if mode & 0o022 != 0 {
        return Err(invalid(
            "exec target has insecure group/world write permissions".to_owned(),
        ));
    }
    Ok((canonical_exec, exec_meta))
}

fn compute_entry_fingerprint(
    manifest_meta: &fs::Metadata,
    exec_meta: &fs::Metadata,
    raw: &str,
) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut h = DefaultHasher::new();
    raw.hash(&mut h);
    hash_meta(manifest_meta, &mut h);
    hash_meta(exec_meta, &mut h);
    h.finish()
}

fn hash_file_meta<H: std::hash::Hasher>(path: &Path, h: &mut H) {
    use std::hash::Hash;
    if let Ok(meta) = fs::metadata(path) {
        true.hash(h);
        hash_meta(&meta, h);
    } else {
        false.hash(h);
    }
}

fn hash_meta<H: std::hash::Hasher>(meta: &fs::Metadata, h: &mut H) {
    use std::hash::Hash;
    meta.len().hash(h);
    meta.ino().hash(h);
    meta.mtime().hash(h);
    meta.mtime_nsec().hash(h);
    meta.permissions().mode().hash(h);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn make_temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "open-audioctl-registry-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("chmod");
        dir
    }

    fn write_exec(path: &Path, mode: u32) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).expect("mkdir parent");
            fs::set_permissions(p, fs::Permissions::from_mode(0o755)).expect("chmod parent");
        }
        fs::write(path, "#!/bin/sh\nexit 0\n").expect("write exec");
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod exec");
    }

    fn write_manifest(path: &Path, driver_id: &str, exec: &Path, contract_version: &str) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).expect("mkdir manifest dir");
        }
        let content = format!(
            "schema_version = 1\n\
             driver_id = \"{driver_id}\"\n\
             contract_version = \"{contract_version}\"\n\
             exec = \"{}\"\n\
             [[match]]\n\
             transport = \"usb_hid\"\n\
             vid = \"0x1234\"\n\
             pids = [\"0x5678\"]\n",
            exec.display()
        );
        fs::write(path, content).expect("write manifest");
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).expect("chmod manifest");
    }

    #[test]
    fn enforces_precedence_same_dir_conflict_and_security_invariants() {
        let root = make_temp_root("sec");
        let high_share = root.join("high/share/open-audioctl/drivers");
        let high_lib = root.join("high/lib/open-audioctl/drivers");
        let low_share = root.join("low/share/open-audioctl/drivers");
        let low_lib = root.join("low/lib/open-audioctl/drivers");
        let outside_bin = root.join("outside/evil-driver");

        let ok_high = high_lib.join("open-audioctl-driver-alpha");
        let ok_low = low_lib.join("open-audioctl-driver-alpha");
        let ok_beta = low_lib.join("open-audioctl-driver-beta");
        let non_exec = low_lib.join("open-audioctl-driver-noexec");
        let writable_exec = low_lib.join("open-audioctl-driver-writable");
        let dup_exec = low_lib.join("open-audioctl-driver-dup");

        write_exec(&ok_high, 0o755);
        write_exec(&ok_low, 0o755);
        write_exec(&ok_beta, 0o755);
        write_exec(&non_exec, 0o644);
        write_exec(&writable_exec, 0o777);
        write_exec(&dup_exec, 0o755);
        write_exec(&outside_bin, 0o755);

        // Precedence: high wins over low for "alpha".
        write_manifest(&high_share.join("alpha.toml"), "alpha", &ok_high, "1.0");
        write_manifest(&low_share.join("alpha.toml"), "alpha", &ok_low, "1.0");
        // Valid driver only in low.
        write_manifest(&low_share.join("beta.toml"), "beta", &ok_beta, "1.0");
        // Rejected: outside prefix.
        write_manifest(&low_share.join("evil.toml"), "evil", &outside_bin, "1.0");
        // Rejected: not executable.
        write_manifest(&low_share.join("noexec.toml"), "noexec", &non_exec, "1.0");
        // Rejected: world-writable exec.
        write_manifest(
            &low_share.join("writable.toml"),
            "writable",
            &writable_exec,
            "1.0",
        );
        // Rejected: unsupported contract version.
        write_manifest(&low_share.join("oldver.toml"), "oldver", &ok_beta, "2.0");
        // Rejected: reserved "system" driver_id.
        write_manifest(&low_share.join("system.toml"), "system", &ok_beta, "1.0");
        // Rejected: duplicate driver_id in the SAME directory.
        write_manifest(&low_share.join("dup1.toml"), "dup", &dup_exec, "1.0");
        write_manifest(&low_share.join("dup2.toml"), "dup", &dup_exec, "1.0");

        let registry = ManifestRegistry::with_dirs(vec![
            SearchDir {
                manifest_dir: high_share,
                allowed_exec_dir: high_lib,
            },
            SearchDir {
                manifest_dir: low_share,
                allowed_exec_dir: low_lib,
            },
        ]);

        let snap = registry.scan();
        assert_eq!(snap.drivers.len(), 2);
        assert_eq!(
            snap.drivers["alpha"].canonical_exec,
            fs::canonicalize(&ok_high).expect("canon")
        );
        assert!(snap.drivers.contains_key("beta"));
        assert!(!snap.drivers.contains_key("evil"));
        assert!(!snap.drivers.contains_key("noexec"));
        assert!(!snap.drivers.contains_key("writable"));
        assert!(!snap.drivers.contains_key("oldver"));
        assert!(!snap.drivers.contains_key("system"));
        assert!(!snap.drivers.contains_key("dup"));
        assert!(snap.diagnostics.len() >= 7);
        assert_eq!(snap.rejection("noexec"), Some(Reason::BinaryUnavailable));
        assert_eq!(snap.rejection("oldver"), Some(Reason::Incompatible));
        assert_eq!(snap.rejection("dup"), Some(Reason::InvalidManifest));
        assert_eq!(snap.rejection("evil"), Some(Reason::InvalidManifest));
        assert!(snap.overrides.contains("alpha"));
        assert!(!snap.overrides.contains("beta"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn live_mode_ignores_override_envs_and_fixture_mode_honors_manifest_dirs_and_prefix_map() {
        let live = ManifestRegistry::from_env_inputs(
            Some("/tmp/custom-manifests"),
            Some(
                "/tmp/custom-manifests=/tmp/custom-bins;/usr/share/open-audioctl/drivers=/tmp/evil",
            ),
            Some("/custom/xdg"),
            Some("/home/tester"),
            RegistryMode::Live,
        );
        // Live mode ignores both OPEN_AUDIOCTL_MANIFEST_DIRS and OPEN_AUDIOCTL_PREFIX_MAP,
        // and aligns user allowed_exec_dir with $HOME/.local/lib/open-audioctl/drivers.
        assert_eq!(live.search_dirs().len(), 3);
        assert_eq!(
            live.search_dirs()[0].manifest_dir,
            PathBuf::from("/custom/xdg/open-audioctl/drivers")
        );
        assert_eq!(
            live.search_dirs()[0].allowed_exec_dir,
            PathBuf::from("/home/tester/.local/lib/open-audioctl/drivers")
        );
        assert_eq!(
            live.search_dirs()[2].allowed_exec_dir,
            PathBuf::from("/usr/lib/open-audioctl/drivers")
        );

        // When HOME is unset, fall back to XDG_DATA_HOME.parent()/lib/open-audioctl/drivers.
        let no_home = ManifestRegistry::from_env_inputs(
            None,
            None,
            Some("/custom/xdg/share"),
            None,
            RegistryMode::Live,
        );
        assert_eq!(
            no_home.search_dirs()[0].allowed_exec_dir,
            PathBuf::from("/custom/xdg/lib/open-audioctl/drivers")
        );

        // Fixture mode honors OPEN_AUDIOCTL_MANIFEST_DIRS (excluding host /usr/share) and
        // OPEN_AUDIOCTL_PREFIX_MAP.
        let fixture = ManifestRegistry::from_env_inputs(
            Some("/sandbox/manifests:/sandbox/extra"),
            Some("/sandbox/manifests=/sandbox/bins"),
            Some("/custom/xdg"),
            Some("/home/tester"),
            RegistryMode::Fixture,
        );
        assert_eq!(fixture.search_dirs().len(), 2);
        assert_eq!(
            fixture.search_dirs()[0],
            SearchDir {
                manifest_dir: PathBuf::from("/sandbox/manifests"),
                allowed_exec_dir: PathBuf::from("/sandbox/bins"),
            }
        );
        assert_eq!(
            fixture.search_dirs()[1].manifest_dir,
            PathBuf::from("/sandbox/extra")
        );
    }

    #[test]
    fn releases_symlink_rejects_group_or_world_writable_release_subdir() {
        use std::os::unix::fs::symlink;

        let root = make_temp_root("releases-perm");
        let share_dir = root.join("share/open-audioctl/drivers");
        let lib_root = root.join("lib/open-audioctl");
        let drivers_dir = lib_root.join("drivers");
        let releases_root = lib_root.join("releases");
        let good_rel = releases_root.join("v1");
        let bad_rel = releases_root.join("v2");

        fs::create_dir_all(&share_dir).expect("mkdir share");
        fs::create_dir_all(&drivers_dir).expect("mkdir drivers");
        fs::create_dir_all(&good_rel).expect("mkdir good_rel");
        fs::create_dir_all(&bad_rel).expect("mkdir bad_rel");
        fs::set_permissions(&lib_root, fs::Permissions::from_mode(0o755)).expect("chmod lib_root");
        fs::set_permissions(&drivers_dir, fs::Permissions::from_mode(0o755)).expect("chmod drv");
        fs::set_permissions(&releases_root, fs::Permissions::from_mode(0o755)).expect("chmod rel");
        fs::set_permissions(&good_rel, fs::Permissions::from_mode(0o700)).expect("chmod good_rel");
        fs::set_permissions(&bad_rel, fs::Permissions::from_mode(0o775)).expect("chmod bad_rel");

        let good_target = good_rel.join("open-audioctl-driver-good");
        let bad_target = bad_rel.join("open-audioctl-driver-bad");
        write_exec(&good_target, 0o755);
        write_exec(&bad_target, 0o755);
        // Re-apply 0o775 to bad_rel because write_exec sets parent to 0o755.
        fs::set_permissions(&bad_rel, fs::Permissions::from_mode(0o775)).expect("chmod bad_rel");

        let good_link = drivers_dir.join("open-audioctl-driver-good");
        let bad_link = drivers_dir.join("open-audioctl-driver-bad");
        symlink(&good_target, &good_link).expect("symlink good");
        symlink(&bad_target, &bad_link).expect("symlink bad");

        write_manifest(&share_dir.join("good.toml"), "good", &good_link, "1.0");
        write_manifest(&share_dir.join("bad.toml"), "bad", &bad_link, "1.0");

        let registry = ManifestRegistry::with_dirs(vec![SearchDir {
            manifest_dir: share_dir,
            allowed_exec_dir: drivers_dir,
        }]);
        let snap = registry.scan();
        assert!(snap.drivers.contains_key("good"));
        assert!(!snap.drivers.contains_key("bad"));

        let _ = fs::remove_dir_all(&root);
    }
}
