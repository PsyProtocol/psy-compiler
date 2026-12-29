pub mod errors;
pub mod files;
pub mod fm;
mod git;
pub mod package;
mod semver;
pub mod source;
pub mod workspace;

pub use errors::{ManifestError, SemverError};
pub use files::*;
pub use package::*;
// Individual re-exports for backward compatibility
pub use package::{CrateName, Dependency, Package, PackageType};
pub use source::*;
pub use workspace::Workspace;

pub const FILE_EXTENSION: &str = "psy";

// Re-exports for backward compatibility
pub mod manifest {
    pub use crate::{
        errors::{ManifestError, SemverError},
        resolve_workspace_from_toml, try_clone_std,
    };
}

// Main functionality - internal imports
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use serde::Deserialize;

use crate::{fm::NormalizePath, git::clone_git_repo};

#[derive(Debug, Deserialize, Clone)]
struct PackageConfig {
    package: PackageMetadata,
    #[serde(default)]
    dependencies: BTreeMap<String, DependencyConfig>,
}

const STD_GIT_PATH_HTTPS: &str = "https://github.com/PsyProtocol/psy-v1";
const STD_GIT_PATH_SSH: &str = "git@github.com:PsyProtocol/psy-v1.git";
const TAG_LATEST: &str = "latest";
const STD_FILE: &str = "psy_compiler/psy-std/std.psy";

impl PackageConfig {
    fn resolve_to_package(&self, root_dir: &Path, workspace_root: &Path, processed: &mut Vec<PathBuf>) -> Result<crate::package::Package, ManifestError> {
        let name: crate::package::CrateName = if let Some(name) = &self.package.name {
            name.parse().map_err(|_| ManifestError::InvalidPackageName {
                toml: root_dir.join("Dargo.toml"),
                name: name.into(),
            })?
        } else {
            return Err(ManifestError::MissingNameField {
                toml: root_dir.join("Dargo.toml"),
            });
        };

        let _ = resolve_std_path()?;

        let mut dependencies: BTreeMap<crate::package::CrateName, crate::package::Dependency> = BTreeMap::new();
        for (name, dep_config) in self.dependencies.iter() {
            let name = name.parse().map_err(|_| ManifestError::InvalidDependencyName {
                toml: root_dir.join("Dargo.toml"),
                name: name.into(),
            })?;
            let resolved_dep = dep_config.resolve_to_dependency(root_dir, workspace_root, processed)?;
            dependencies.insert(name, resolved_dep);
        }

        let package_type = match self.package.package_type.as_deref() {
            Some("lib") => crate::package::PackageType::Library,
            Some("bin") => crate::package::PackageType::Binary,
            Some(invalid) => {
                return Err(ManifestError::InvalidPackageType(root_dir.join("Dargo.toml"), invalid.to_string()));
            }
            None => {
                return Err(ManifestError::MissingPackageType(root_dir.join("Dargo.toml")));
            }
        };

        let entry_path = if let Some(entry_path) = &self.package.entry {
            resolve_contained_path(root_dir, entry_path, root_dir.join("Dargo.toml"))?
        } else {
            let default_entry_path = match package_type {
                crate::package::PackageType::Library => Path::new("src").join("lib").with_extension(FILE_EXTENSION),
                crate::package::PackageType::Binary => Path::new("src").join("main").with_extension(FILE_EXTENSION),
            };
            resolve_contained_path(root_dir, &default_entry_path, root_dir.join("Dargo.toml"))?
        };

        if let Some(version) = &self.package.version {
            semver::parse_semver_compatible_version(version).map_err(|err| {
                ManifestError::SemverError(SemverError::CouldNotParsePackageVersion {
                    package_name: name.to_string(),
                    error: err.to_string(),
                })
            })?;
        }

        Ok(crate::package::Package {
            version: self.package.version.clone(),
            root_dir: root_dir.to_path_buf(),
            entry_path,
            package_type,
            name,
            dependencies,
        })
    }
}

/// Try to resolve the std library path from multiple sources:
/// 1. Check DARGO_STD_PATH environment variable
/// 2. Search relative paths from current file location (using file!() macro)
/// 3. Search relative paths from CARGO_MANIFEST_DIR
/// 4. As a last resort, try to clone from git
pub fn resolve_std_path() -> Result<PathBuf, ManifestError> {
    static RESOLVED_STD_PATH: OnceLock<PathBuf> = OnceLock::new();

    // 1. Check environment variable first
    if let Ok(std_path) = std::env::var("DARGO_STD_PATH") {
        let path = PathBuf::from(std_path);
        if path.exists() {
            return Ok(path);
        }
    }

    if let Some(cached) = RESOLVED_STD_PATH.get() {
        return Ok(cached.clone());
    }

    // 2. Try to find std.psy relative to current source file
    let current_file = std::path::Path::new(file!());
    if let Some(package_dir) = current_file.parent().and_then(|p| p.parent()) {
        // From psy-package/src/lib.rs -> psy_compiler/psy-package -> psy_compiler
        let std_path = package_dir.join("psy-std/std.psy");
        if std_path.exists() {
            if let Ok(canonical) = std_path.canonicalize() {
                let _ = RESOLVED_STD_PATH.set(canonical.clone());
                return Ok(canonical);
            }
        }
    }

    // 3. Try to find std.psy relative to CARGO_MANIFEST_DIR
    if let Ok(cargo_dir) = std::env::var("CARGO_MANIFEST_DIR") {
        let candidates = [
            "../psy-std/std.psy",                 // from psy-package -> psy_compiler/psy-std
            "../../psy-std/std.psy",              // fallback
            "../../../psy-std/std.psy",           // fallback
            "../psy_compiler/psy-std/std.psy",    // from workspace root
            "../../psy_compiler/psy-std/std.psy", // from nested dirs
        ];

        for candidate in &candidates {
            let std_path = PathBuf::from(&cargo_dir).join(candidate);
            if std_path.exists() {
                if let Ok(canonical) = std_path.canonicalize() {
                    let _ = RESOLVED_STD_PATH.set(canonical.clone());
                    return Ok(canonical);
                }
            }
        }
    }

    // 4. Last resort: try to clone from git
    eprintln!("[Psy] Could not find psy-std locally, attempting to clone from git...");
    let cloned = try_clone_std("main")?;
    let _ = RESOLVED_STD_PATH.set(cloned.clone());
    Ok(cloned)
}

pub fn try_clone_std(tag: &str) -> Result<PathBuf, ManifestError> {
    match clone_git_repo(STD_GIT_PATH_HTTPS, tag) {
        Ok(path) => return Ok(path.join(STD_FILE)),
        Err(e) => eprintln!("[Psy] HTTPS clone failed: {}", e),
    }

    match clone_git_repo(STD_GIT_PATH_SSH, tag) {
        Ok(path) => Ok(path.join(STD_FILE)),
        Err(e) => {
            eprintln!("[Psy] SSH clone failed: {}", e);
            Err(ManifestError::GitError(format!(
                "Both HTTPS and SSH clone failed for psy-std (tag = {})",
                tag
            )))
        }
    }
}

#[derive(Default, Debug, Deserialize, Clone)]
#[allow(dead_code)]
struct PackageMetadata {
    name: Option<String>,
    version: Option<String>,
    #[serde(alias = "type")]
    package_type: Option<String>,
    entry: Option<PathBuf>,
    description: Option<String>,
    authors: Option<Vec<String>>,
    license: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(untagged)]
enum DependencyConfig {
    Github { git: String, tag: String, directory: Option<String> },
    Path { path: String },
}

fn resolve_contained_path(root_dir: &Path, candidate: &Path, toml: PathBuf) -> Result<PathBuf, ManifestError> {
    if candidate.is_absolute() {
        return Err(ManifestError::InvalidDirectory {
            toml,
            directory: candidate.to_path_buf(),
        });
    }
    let canon_root = root_dir.canonicalize().unwrap_or_else(|_| root_dir.normalize());
    let lexical = canon_root.join(candidate).normalize();
    if !lexical.starts_with(&canon_root) {
        return Err(ManifestError::InvalidDirectory {
            toml,
            directory: candidate.to_path_buf(),
        });
    }
    let mut existing = lexical.as_path();
    while existing.symlink_metadata().is_err() {
        let Some(parent) = existing.parent() else {
            return Err(ManifestError::InvalidDirectory {
                toml,
                directory: candidate.to_path_buf(),
            });
        };
        existing = parent;
    }
    let canon_existing = existing.canonicalize().map_err(|_| ManifestError::InvalidDirectory {
        toml: toml.clone(),
        directory: candidate.to_path_buf(),
    })?;
    if !canon_existing.starts_with(&canon_root) {
        return Err(ManifestError::InvalidDirectory {
            toml,
            directory: candidate.to_path_buf(),
        });
    }
    Ok(lexical)
}

impl DependencyConfig {
    fn resolve_to_dependency(&self, pkg_root: &Path, workspace_root: &Path, processed: &mut Vec<PathBuf>) -> Result<crate::package::Dependency, ManifestError> {
        let dep = match self {
            Self::Github { git, tag, directory } => {
                let dir_path = clone_git_repo(git, tag).map_err(ManifestError::GitError)?;
                let dir_path = dir_path.canonicalize().map_err(|_| ManifestError::ReadFailed(dir_path))?;
                let project_path = if let Some(directory) = directory {
                    resolve_contained_path(&dir_path, Path::new(directory), pkg_root.join("Dargo.toml"))?
                } else {
                    dir_path.clone()
                };
                let toml_path = project_path.join("Dargo.toml");
                let package = resolve_package_from_toml(&toml_path, &dir_path, processed)?;
                crate::package::Dependency::Remote { package }
            }
            Self::Path { path } => {
                // Keep one boundary across the whole local dependency graph.
                let relative = pkg_root.strip_prefix(workspace_root).map_err(|_| ManifestError::InvalidDirectory {
                    toml: pkg_root.join("Dargo.toml"),
                    directory: pkg_root.to_owned(),
                })?;
                let dir_path = resolve_contained_path(workspace_root, &relative.join(path), pkg_root.join("Dargo.toml"))?;
                let toml_path = dir_path.join("Dargo.toml");
                let package = resolve_package_from_toml(&toml_path, workspace_root, processed)?;
                crate::package::Dependency::Local { package }
            }
        };
        Ok(dep)
    }
}

fn resolve_manifest_path(toml_path: &Path) -> Result<PathBuf, ManifestError> {
    let parent = toml_path.parent().ok_or(ManifestError::MissingParent)?;
    let root = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    if !root.is_dir() {
        return Err(ManifestError::ReadFailed(toml_path.normalize()));
    }
    let name = toml_path.file_name().ok_or(ManifestError::MissingParent)?;
    let path = resolve_contained_path(root, Path::new(name), toml_path.to_owned())?;
    path.canonicalize().map_err(|_| ManifestError::ReadFailed(toml_path.normalize()))
}

/// Resolves a Dargo.toml file into a `Workspace` struct.
pub fn resolve_workspace_from_toml(toml_path: &Path) -> Result<crate::workspace::Workspace, ManifestError> {
    let canonical_toml = resolve_manifest_path(toml_path)?;
    let dargo_toml = read_toml(&canonical_toml)?;
    let mut resolved = vec![canonical_toml];
    let workspace = match dargo_toml.config {
        Config::Package { package_config } => {
            // Sibling packages in a local checkout share its worktree boundary.
            // Standalone projects are confined to the manifest directory.
            let root = &dargo_toml.root_dir;
            let workspace_root = root.ancestors().find(|dir| dir.join(".git").exists()).unwrap_or(root);
            let member = package_config.resolve_to_package(root, workspace_root, &mut resolved)?;
            let target_dir = dargo_toml.root_dir.join("target").normalize();
            crate::workspace::Workspace {
                root_dir: dargo_toml.root_dir,
                target_dir,
                package: member,
            }
        }
    };
    Ok(workspace)
}

fn resolve_package_from_toml(toml_path: &Path, workspace_root: &Path, processed: &mut Vec<PathBuf>) -> Result<crate::package::Package, ManifestError> {
    let canonical_toml = resolve_manifest_path(toml_path)?;
    if processed.contains(&canonical_toml) {
        let mut cycle = false;
        let mut message = String::new();
        for toml in processed {
            cycle = cycle || toml == &canonical_toml;
            if cycle {
                message += &format!("{} referencing ", toml.display());
            }
        }
        message += &canonical_toml.display().to_string();
        return Err(ManifestError::CyclicDependency { cycle: message });
    }

    processed.push(canonical_toml.clone());

    let dargo_toml = read_toml(&canonical_toml)?;
    let result = match dargo_toml.config {
        Config::Package { package_config } => package_config.resolve_to_package(&dargo_toml.root_dir, workspace_root, processed),
    };
    let pos = processed.iter().position(|toml| toml == &canonical_toml).expect("added package must be here");
    processed.remove(pos);
    result
}

struct DargoToml {
    root_dir: PathBuf,
    config: Config,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(untagged)]
enum Config {
    Package {
        #[serde(flatten)]
        package_config: PackageConfig,
    },
}

impl TryFrom<String> for Config {
    type Error = toml::de::Error;

    fn try_from(toml: String) -> Result<Self, Self::Error> {
        toml::from_str(&toml)
    }
}

impl TryFrom<&str> for Config {
    type Error = toml::de::Error;

    fn try_from(toml: &str) -> Result<Self, Self::Error> {
        toml::from_str(toml)
    }
}

fn read_toml(toml_path: &Path) -> Result<DargoToml, ManifestError> {
    let toml_path = toml_path.normalize();
    let toml_as_string = std::fs::read_to_string(&toml_path).map_err(|_| ManifestError::ReadFailed(toml_path.to_path_buf()))?;
    let root_dir = toml_path.parent().ok_or(ManifestError::MissingParent)?;
    let dargo_toml = DargoToml {
        root_dir: root_dir.to_path_buf(),
        config: toml_as_string.try_into()?,
    };
    Ok(dargo_toml)
}

#[cfg(test)]
mod dependency_cycle_tests {
    use super::*;

    fn write_plain_manifest(path: &Path, contents: &str) -> PathBuf {
        std::fs::create_dir_all(path).unwrap();
        let manifest = path.join("Dargo.toml");
        std::fs::write(&manifest, contents).unwrap();
        manifest
    }

    fn write_manifest(path: &Path, name: &str, dependency: &str) {
        let contents = format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\ntype = \"lib\"\n\n[dependencies]\ndep = {{ path = \"{dependency}\" }}\n"
        );
        std::fs::write(path.join("Dargo.toml"), contents).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn detects_symlink_self_dependency() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        write_manifest(temp.path(), "self_cycle", "self");
        symlink(temp.path(), temp.path().join("self")).unwrap();

        let error = resolve_workspace_from_toml(&temp.path().join("Dargo.toml")).unwrap_err();
        assert!(matches!(error, ManifestError::CyclicDependency { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn detects_two_package_cycle_through_symlink_alias() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join(".git")).unwrap();
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        write_manifest(&a, "a", "../b");
        write_manifest(&b, "b", "../alias-a");
        symlink(&a, temp.path().join("alias-a")).unwrap();

        let error = resolve_workspace_from_toml(&a.join("Dargo.toml")).unwrap_err();
        assert!(matches!(error, ManifestError::CyclicDependency { .. }));
    }

    #[test]
    fn detects_cycle_through_parent_directory_alias() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join(".git")).unwrap();
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        write_manifest(&a, "a", "../b");
        write_manifest(&b, "b", "../a/../a");

        let error = resolve_workspace_from_toml(&a.join("Dargo.toml")).unwrap_err();
        assert!(matches!(error, ManifestError::CyclicDependency { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn accepts_non_cyclic_dependency_reached_through_symlink() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join(".git")).unwrap();
        let root = temp.path().join("root");
        let dependency = temp.path().join("dependency");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&dependency).unwrap();
        write_manifest(&root, "root", "../dependency-link");
        std::fs::write(
            dependency.join("Dargo.toml"),
            "[package]\nname = \"dependency\"\nversion = \"0.1.0\"\ntype = \"lib\"\n",
        )
        .unwrap();
        symlink(&dependency, temp.path().join("dependency-link")).unwrap();

        resolve_workspace_from_toml(&root.join("Dargo.toml")).unwrap();
    }

    #[test]
    fn config_parses_owned_and_borrowed_toml() {
        let text = "[package]\nname = \"demo\"\ntype = \"bin\"";
        assert!(Config::try_from(text).is_ok());
        assert!(Config::try_from(text.to_string()).is_ok());
        assert!(Config::try_from("not = [valid").is_err());
    }

    #[test]
    #[serial_test::serial]
    fn std_path_falls_back_to_workspace_checkout_when_env_missing_or_stale() {
        let saved = std::env::var("DARGO_STD_PATH").ok();

        // A stale env value must not shadow the workspace checkout.
        unsafe { std::env::set_var("DARGO_STD_PATH", "/definitely/not/a/real/std/path") };
        let stale = resolve_std_path().expect("fallback lookup must succeed past a stale env value");
        assert!(stale.is_file());

        // Without the env var, the CARGO_MANIFEST_DIR candidates resolve.
        unsafe { std::env::remove_var("DARGO_STD_PATH") };
        let resolved = resolve_std_path().expect("workspace checkout contains psy-std");
        assert!(resolved.is_file());

        // Manifest resolution uses the cached fallback without mutating process env.
        let temp = tempfile::tempdir().unwrap();
        let manifest = write_plain_manifest(temp.path(), "[package]\nname = \"root\"\ntype = \"lib\"\n");
        resolve_workspace_from_toml(&manifest).expect("manifest resolves without the env var");
        assert!(std::env::var_os("DARGO_STD_PATH").is_none());

        match saved {
            Some(value) => unsafe { std::env::set_var("DARGO_STD_PATH", value) },
            None => unsafe { std::env::remove_var("DARGO_STD_PATH") },
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_external_manifests_default_entries_and_path_dependencies() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let outside = temp.path().join("outside");
        let other = write_plain_manifest(&outside, "[package]\nname = \"outside\"\ntype = \"lib\"\n");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let manifest = root.join("Dargo.toml");
        symlink(&other, &manifest).unwrap();
        assert!(matches!(resolve_workspace_from_toml(&manifest), Err(ManifestError::InvalidDirectory { .. })));
        std::fs::remove_file(&manifest).unwrap();
        write_manifest(&root, "root", "../outside");
        assert!(matches!(resolve_workspace_from_toml(&manifest), Err(ManifestError::InvalidDirectory { .. })));
        symlink(&outside, root.join("alias")).unwrap();
        write_manifest(&root, "root", "alias");
        assert!(matches!(resolve_workspace_from_toml(&manifest), Err(ManifestError::InvalidDirectory { .. })));
        for (kind, name) in [("lib", "lib.psy"), ("bin", "main.psy")] {
            write_plain_manifest(&root, &format!("[package]\nname = \"root\"\ntype = \"{kind}\"\n"));
            symlink(&other, root.join("src").join(name)).unwrap();
            assert!(matches!(resolve_workspace_from_toml(&manifest), Err(ManifestError::InvalidDirectory { .. })));
        }
    }

    #[test]
    fn standard_library_path_resolves_to_an_existing_file() {
        let path = resolve_std_path().expect("workspace checkout contains psy-std");
        assert!(path.is_file());
        assert_eq!(path.file_name().and_then(|name| name.to_str()), Some("std.psy"));
    }

    #[test]
    fn workspace_resolves_defaults_custom_entries_and_local_dependencies() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join(".git")).unwrap();
        let dependency = temp.path().join("dependency");
        let dependency_manifest = write_plain_manifest(
            &dependency,
            "[package]\nname = \"dependency\"\nversion = \"1.2.3-beta+build\"\ntype = \"lib\"\nentry = \"custom.psy\"",
        );
        let root = temp.path().join("root");
        let root_manifest = write_plain_manifest(
            &root,
            "[package]\nname = \"root\"\ntype = \"bin\"\n[dependencies]\ndependency = { path = \"../dependency\" }",
        );

        let workspace = resolve_workspace_from_toml(&root_manifest).unwrap();
        assert_eq!(workspace.root_dir, root.canonicalize().unwrap());
        assert_eq!(workspace.target_dir, workspace.root_dir.join("target"));
        assert_eq!(workspace.package.entry_path, workspace.root_dir.join("src/main.psy"));
        let dependency = workspace
            .package
            .dependencies
            .get(&"dependency".parse().unwrap())
            .unwrap()
            .package();
        assert_eq!(
            dependency.entry_path,
            dependency_manifest.parent().unwrap().canonicalize().unwrap().join("custom.psy")
        );
        assert_eq!(dependency.version.as_deref(), Some("1.2.3-beta+build"));
    }

    #[test]
    fn workspace_reports_missing_and_invalid_package_fields() {
        let cases = [
            (
                "[package]\ntype = \"lib\"",
                "missing-name",
            ),
            (
                "[package]\nname = \"bad-name\"\ntype = \"lib\"",
                "invalid-name",
            ),
            (
                "[package]\nname = \"valid\"",
                "missing-type",
            ),
            (
                "[package]\nname = \"valid\"\ntype = \"plugin\"",
                "invalid-type",
            ),
            (
                "[package]\nname = \"valid\"\ntype = \"lib\"\nversion = \"broken\"",
                "invalid-version",
            ),
        ];

        for (contents, expected) in cases {
            let temp = tempfile::tempdir().unwrap();
            let manifest = write_plain_manifest(temp.path(), contents);
            let error = resolve_workspace_from_toml(&manifest).unwrap_err();
            match expected {
                "missing-name" => assert!(matches!(error, ManifestError::MissingNameField { .. })),
                "invalid-name" => assert!(matches!(error, ManifestError::InvalidPackageName { .. })),
                "missing-type" => assert!(matches!(error, ManifestError::MissingPackageType(_))),
                "invalid-type" => assert!(matches!(error, ManifestError::InvalidPackageType(_, ref ty) if ty == "plugin")),
                "invalid-version" => assert!(matches!(error, ManifestError::SemverError(_))),
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn workspace_reports_manifest_io_parse_and_dependency_name_errors() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing.toml");
        assert!(matches!(
            resolve_workspace_from_toml(&missing).unwrap_err(),
            ManifestError::ReadFailed(path) if path == missing
        ));

        let malformed = write_plain_manifest(temp.path(), "[package_invalid_marker");
        let error = resolve_workspace_from_toml(&malformed).unwrap_err();
        assert!(matches!(error, ManifestError::MalformedFile(_)));
        assert!(!format!("{error} {error:?}").contains("package_invalid_marker"));

        let invalid_dependency = write_plain_manifest(
            temp.path(),
            "[package]\nname = \"root\"\ntype = \"lib\"\n[dependencies]\n\"bad-name\" = { path = \"dep\" }",
        );
        assert!(matches!(
            resolve_workspace_from_toml(&invalid_dependency).unwrap_err(),
            ManifestError::InvalidDependencyName { .. }
        ));

        let missing_dependency = write_plain_manifest(
            temp.path(),
            "[package]\nname = \"root\"\ntype = \"lib\"\n[dependencies]\ndep = { path = \"missing\" }",
        );
        assert!(matches!(
            resolve_workspace_from_toml(&missing_dependency).unwrap_err(),
            ManifestError::ReadFailed(path) if path.ends_with("missing/Dargo.toml")
        ));
    }

    #[test]
    fn rejects_entry_escaping_package_root() {
        let temp = tempfile::tempdir().unwrap();
        let pkg = temp.path().join("pkg");
        for bad_entry in ["../outside.psy", "/etc/passwd"] {
            let manifest = write_plain_manifest(
                &pkg,
                &format!("[package]\nname = \"pkg\"\ntype = \"lib\"\nentry = \"{bad_entry}\"\n"),
            );
            assert!(
                matches!(resolve_workspace_from_toml(&manifest), Err(ManifestError::InvalidDirectory { .. })),
                "entry {bad_entry} must be rejected"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape_for_entry_and_remote_directory() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let outside = temp.path().join("outside");
        let pkg = temp.path().join("pkg");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(outside.join("secret.psy"), "").unwrap();
        symlink(&outside, pkg.join("escape_link")).unwrap();

        let manifest = write_plain_manifest(
            &pkg,
            "[package]\nname = \"pkg\"\ntype = \"lib\"\nentry = \"escape_link/secret.psy\"\n",
        );
        assert!(matches!(
            resolve_workspace_from_toml(&manifest),
            Err(ManifestError::InvalidDirectory { .. })
        ));

        let escaped = resolve_contained_path(&pkg, Path::new("escape_link"), pkg.join("Dargo.toml"));
        assert!(matches!(escaped, Err(ManifestError::InvalidDirectory { .. })));

        symlink(temp.path().join("dangling_target"), pkg.join("dangling_link")).unwrap();
        let dangling = resolve_contained_path(&pkg, Path::new("dangling_link/main.psy"), pkg.join("Dargo.toml"));
        assert!(matches!(dangling, Err(ManifestError::InvalidDirectory { .. })));
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn rejects_symlink_escape_through_remote_dependency_directory() {
        use std::os::unix::fs::symlink;

        let saved_home = std::env::var("HOME").ok();
        let temp = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("HOME", temp.path()) };

        let outside = temp.path().join("outside_dep");
        let _ = write_plain_manifest(&outside, "[package]\nname = \"outside_dep\"\ntype = \"lib\"\n");

        let cached_repo = temp.path().join("dargo/github.com/PsyProtocol/demo-repo.git/v1");
        std::fs::create_dir_all(&cached_repo).unwrap();
        symlink(&outside, cached_repo.join("escape_dir")).unwrap();

        let root = temp.path().join("root");
        let manifest = write_plain_manifest(
            &root,
            "[package]\nname = \"root\"\ntype = \"lib\"\n[dependencies]\ndep = { git = \"https://github.com/PsyProtocol/demo-repo.git\", tag = \"v1\", directory = \"escape_dir\" }\n",
        );
        let result = resolve_workspace_from_toml(&manifest);

        match saved_home {
            Some(home) => unsafe { std::env::set_var("HOME", home) },
            None => unsafe { std::env::remove_var("HOME") },
        }

        assert!(
            matches!(result, Err(ManifestError::InvalidDirectory { .. })),
            "symlinked remote dependency directory must be rejected: {result:?}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn resolves_contained_cached_remote_dependency_and_rejects_escape() {
        let saved_home = std::env::var("HOME").ok();
        let temp = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("HOME", temp.path()) };

        let cached_repo = temp.path().join("dargo/github.com/PsyProtocol/cached-repo.git/v1");
        let sub_dir = cached_repo.join("crates/sub");
        let _ = write_plain_manifest(&cached_repo, "[package]\nname = \"root_dep\"\ntype = \"lib\"\n");
        let _ = write_plain_manifest(&sub_dir, "[package]\nname = \"sub_dep\"\ntype = \"lib\"\n");

        let root_with_sub = temp.path().join("root_sub");
        let sub_toml = write_plain_manifest(
            &root_with_sub,
            "[package]\nname = \"root_sub\"\ntype = \"lib\"\n[dependencies]\nsub = { git = \"https://github.com/PsyProtocol/cached-repo.git\", tag = \"v1\", directory = \"crates/sub\" }\nfull = { git = \"https://github.com/PsyProtocol/cached-repo.git\", tag = \"v1\" }\n",
        );
        let ws = resolve_workspace_from_toml(&sub_toml).unwrap();
        assert_eq!(ws.package.dependencies.len(), 2);
        let sub_pkg = ws.package.dependencies.get(&"sub".parse().unwrap()).unwrap().package();
        assert_eq!(sub_pkg.root_dir, sub_dir.canonicalize().unwrap());
        let full_pkg = ws.package.dependencies.get(&"full".parse().unwrap()).unwrap().package();
        assert_eq!(full_pkg.root_dir, cached_repo.canonicalize().unwrap());

        let root_escape = temp.path().join("root_escape");
        let esc_toml = write_plain_manifest(
            &root_escape,
            "[package]\nname = \"root_escape\"\ntype = \"lib\"\n[dependencies]\nesc = { git = \"https://github.com/PsyProtocol/cached-repo.git\", tag = \"v1\", directory = \"../outside\" }\n",
        );
        let esc_err = resolve_workspace_from_toml(&esc_toml);
        assert!(matches!(esc_err, Err(ManifestError::InvalidDirectory { .. })));

        let saved_path = std::env::var("PATH").ok();
        unsafe { std::env::set_var("PATH", "") };
        let clone_err = try_clone_std("v0.0.0-missing");
        assert!(matches!(clone_err, Err(ManifestError::GitError(ref msg)) if msg.contains("HTTPS") && msg.contains("SSH")));
        unsafe { std::env::set_var("PATH", saved_path.unwrap_or_default()) };

        match saved_home {
            Some(home) => unsafe { std::env::set_var("HOME", home) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }
}

#[cfg(test)]
mod read_toml_tests {
    use std::path::Path;

    use super::{read_toml, ManifestError};

    #[test]
    fn read_toml_reports_missing_files() {
        let missing = Path::new("/nonexistent-psy-package-probe/Dargo.toml");
        let err = match read_toml(missing) {
            Ok(_) => panic!("a missing manifest must fail to load"),
            Err(err) => err,
        };
        assert!(matches!(err, ManifestError::ReadFailed(_)), "unexpected error: {err:?}");
    }
}
