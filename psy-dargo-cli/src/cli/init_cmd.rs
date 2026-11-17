use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use clap::Args;
use psy_package::{CrateName, PackageType};

use super::DargoConfig;
use crate::errors::{CliError, Result};

/// Create a project in the current directory.
#[derive(Debug, Clone, Args)]
pub(crate) struct InitCommand {
    /// Name of the package [default: current directory name]
    #[clap(long)]
    name: Option<CrateName>,

    /// Use a library template
    #[arg(long, conflicts_with = "bin")]
    pub(crate) lib: bool,

    /// Use a binary template [default]
    #[arg(long, conflicts_with = "lib")]
    pub(crate) bin: bool,
}

const BIN_EXAMPLE: &str = include_str!("./template_files/binary.psy");
const LIB_EXAMPLE: &str = include_str!("./template_files/library.psy");

pub(crate) fn run(args: InitCommand, config: DargoConfig) -> Result<()> {
    let package_name = match args.name {
        Some(name) => name,
        None => {
            let name = config
                .program_dir
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| CliError::InvalidPackageName(config.program_dir.display().to_string()))?;
            name.parse().map_err(|_| CliError::InvalidPackageName(name.into()))?
        }
    };

    let package_type = if args.lib { PackageType::Library } else { PackageType::Binary };
    initialize_project(config.program_dir, package_name, package_type)?;
    Ok(())
}

/// Initializes a new project in `package_dir`.
pub(crate) fn initialize_project(package_dir: PathBuf, package_name: CrateName, package_type: PackageType) -> Result<()> {
    let src_dir = package_dir.join("src");

    let toml_contents = format!(
        r#"[package]
name = "{package_name}"
type = "{package_type}"
authors = [""]

[dependencies]"#
    );

    // A non-directory src, including a symlink, is the user's path. Reject it before any create.
    match fs::symlink_metadata(&src_dir) {
        Ok(metadata) if !metadata.file_type().is_dir() => return Err(CliError::DestinationAlreadyExists(src_dir)),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let manifest_path = package_dir.join("Dargo.toml");
    // Check both entry kinds and dangling links before creating any files.
    for path in [manifest_path.clone(), src_dir.join("main.psy"), src_dir.join("lib.psy")] {
        match fs::symlink_metadata(&path) {
            Ok(_) => return Err(CliError::DestinationAlreadyExists(path)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
            Err(error) => return Err(error.into()),
        }
    }
    let src_existed = fs::symlink_metadata(&src_dir).is_ok();
    fs::create_dir_all(&src_dir)?;
    let created_src = !src_existed;
    let (entry, source) = match package_type {
        PackageType::Binary => ("main.psy", BIN_EXAMPLE),
        PackageType::Library => ("lib.psy", LIB_EXAMPLE),
    };
    let source_path = src_dir.join(entry);
    // Exclusive opens refuse existing files and file symlinks without truncation.
    let mut manifest = match OpenOptions::new().write(true).create_new(true).open(&manifest_path) {
        Ok(file) => file,
        Err(error) => {
            remove_src_if_created_empty(created_src, &src_dir);
            return Err(error.into());
        }
    };
    let mut source_file = match OpenOptions::new().write(true).create_new(true).open(&source_path) {
        Ok(file) => file,
        Err(error) => {
            remove_created(&manifest, &manifest_path);
            drop(manifest);
            remove_src_if_created_empty(created_src, &src_dir);
            return Err(error.into());
        }
    };
    if let Err(error) = write_created(&mut source_file, source.as_bytes()).and_then(|_| write_created(&mut manifest, toml_contents.as_bytes())) {
        remove_created(&source_file, &source_path);
        remove_created(&manifest, &manifest_path);
        drop(source_file);
        drop(manifest);
        remove_src_if_created_empty(created_src, &src_dir);
        return Err(error);
    }
    println!("Project successfully created! It is located at {}", package_dir.display());
    Ok(())
}

fn write_created(file: &mut File, bytes: &[u8]) -> Result<()> {
    file.write_all(bytes)?;
    Ok(())
}

/// Unlink `path` only when it still names the inode opened by this call.
fn remove_created(file: &File, path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(opened) = file.metadata() else { return };
        let Ok(current) = fs::symlink_metadata(path) else { return };
        if !current.file_type().is_file() || opened.dev() != current.dev() || opened.ino() != current.ino() {
            return;
        }
        let _ = fs::remove_file(path);
    }
    #[cfg(not(unix))]
    {
        let _ = (file, path);
    }
}

/// Remove only an empty directory this call created. `remove_dir` is not recursive.
fn remove_src_if_created_empty(created_src: bool, src_dir: &Path) {
    if created_src {
        let _ = fs::remove_dir(src_dir);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn temporary_project_dir(suffix: &str) -> PathBuf {
        std::env::temp_dir().join(format!("psy-dargo-init-test-{}-{suffix}", std::process::id()))
    }

    #[test]
    fn initialize_project_writes_binary_and_library_templates() {
        for (suffix, package_type, entry) in [("bin", PackageType::Binary, "main.psy"), ("lib", PackageType::Library, "lib.psy")] {
            let directory = temporary_project_dir(suffix);
            let _ = fs::remove_dir_all(&directory);
            initialize_project(directory.clone(), "demo".parse().unwrap(), package_type).unwrap();

            let manifest = fs::read_to_string(directory.join("Dargo.toml")).unwrap();
            assert!(manifest.contains("name = \"demo\""));
            assert!(manifest.contains(&format!("type = \"{package_type}\"")));
            assert!(directory.join("src").join(entry).is_file());
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn initialize_project_rejects_existing_manifest_or_either_entry_without_changes() {
        for existing in ["Dargo.toml", "src/main.psy", "src/lib.psy"] {
            for package_type in [PackageType::Binary, PackageType::Library] {
                let directory = temporary_project_dir(&format!("preserve-{}-{package_type}", existing.replace('/', "_")));
                let _ = fs::remove_dir_all(&directory);
                fs::create_dir_all(directory.join("src")).unwrap();
                let canary = directory.join(existing);
                fs::write(&canary, "existing developer source").unwrap();
                assert!(initialize_project(directory.clone(), "demo".parse().unwrap(), package_type).is_err());
                assert_eq!(fs::read_to_string(canary).unwrap(), "existing developer source");
                for absent in ["Dargo.toml", "src/main.psy", "src/lib.psy"] {
                    if absent != existing { assert!(!directory.join(absent).exists()); }
                }
                fs::remove_dir_all(directory).unwrap();
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn initialize_project_refuses_a_symlinked_source_directory() {
        let directory = temporary_project_dir("symlink");
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(directory.join("outside")).unwrap();
        std::os::unix::fs::symlink(directory.join("outside"), directory.join("src")).unwrap();
        assert!(initialize_project(directory.clone(), "demo".parse().unwrap(), PackageType::Binary).is_err());
        assert!(!directory.join("outside/main.psy").exists());
        assert!(!directory.join("Dargo.toml").exists());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn run_uses_the_explicit_name_and_the_requested_template() {
        let directory = temporary_project_dir("run-explicit");
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();

        run(
            InitCommand { name: Some("demo".parse().unwrap()), lib: true, bin: false },
            DargoConfig { program_dir: directory.clone(), target_dir: None },
        )
        .expect("explicit name with the lib flag must initialize a library project");

        let manifest = fs::read_to_string(directory.join("Dargo.toml")).unwrap();
        assert!(manifest.contains("name = \"demo\""));
        assert!(manifest.contains("type = \"lib\""));
        assert!(directory.join("src").join("lib.psy").is_file());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn run_derives_the_package_name_from_a_valid_directory_name() {
        let root = std::env::temp_dir().join(format!("psy-dargo-init-test-{}-run-default", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let directory = root.join("derived_name");
        fs::create_dir_all(&directory).unwrap();

        run(
            InitCommand { name: None, lib: false, bin: true },
            DargoConfig { program_dir: directory.clone(), target_dir: None },
        )
        .expect("a valid directory name must initialize a binary project");

        let manifest = fs::read_to_string(directory.join("Dargo.toml")).unwrap();
        assert!(manifest.contains("name = \"derived_name\""));
        assert!(manifest.contains("type = \"bin\""));
        assert!(directory.join("src").join("main.psy").is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn run_rejects_a_directory_name_that_is_not_a_valid_package_name() {
        // The temporary directory stem contains '-', which CrateName rejects.
        let directory = temporary_project_dir("run-invalid");
        fs::create_dir_all(&directory).unwrap();

        let error = run(
            InitCommand { name: None, lib: false, bin: false },
            DargoConfig { program_dir: directory.clone(), target_dir: None },
        )
        .expect_err("an unparseable directory name must be rejected");
        assert!(matches!(error, CliError::InvalidPackageName(name) if name.contains("run-invalid")));
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn initialize_project_removes_only_its_manifest_when_the_source_directory_is_not_writable() {
        use std::os::unix::fs::PermissionsExt;
        for (package_type, entry) in [(PackageType::Binary, "main.psy"), (PackageType::Library, "lib.psy")] {
            let directory = temporary_project_dir(&format!("rollback-{package_type}"));
            let _ = fs::remove_dir_all(&directory);
            let src = directory.join("src");
            fs::create_dir_all(&src).unwrap();
            fs::write(src.join("keep.txt"), "KEEP-EXISTING\n").unwrap();
            let mut permissions = fs::metadata(&src).unwrap().permissions();
            permissions.set_mode(0o555);
            fs::set_permissions(&src, permissions.clone()).unwrap();

            let error = initialize_project(directory.clone(), "demo".parse().unwrap(), package_type).unwrap_err();
            assert!(matches!(error, CliError::IoError(_)));
            assert!(!directory.join("Dargo.toml").exists());
            assert!(!src.join(entry).exists());
            assert_eq!(fs::read(src.join("keep.txt")).unwrap(), b"KEEP-EXISTING\n");

            permissions.set_mode(0o755);
            fs::set_permissions(&src, permissions).unwrap();
            initialize_project(directory.clone(), "demo".parse().unwrap(), package_type).unwrap();
            assert!(fs::metadata(directory.join("Dargo.toml")).unwrap().len() > 0);
            assert!(src.join(entry).is_file());
            assert_eq!(fs::read(src.join("keep.txt")).unwrap(), b"KEEP-EXISTING\n");
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn remove_created_does_not_unlink_a_replacement_inode() {
        let directory = temporary_project_dir("inode");
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("Dargo.toml");
        let created = OpenOptions::new().write(true).create_new(true).open(&path).unwrap();
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"USER-OWNED").unwrap();
        remove_created(&created, &path);
        assert_eq!(fs::read(&path).unwrap(), b"USER-OWNED");
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn remove_created_unlinks_the_inode_this_call_opened() {
        let directory = temporary_project_dir("owned");
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("Dargo.toml");
        let created = OpenOptions::new().write(true).create_new(true).open(&path).unwrap();
        remove_created(&created, &path);
        assert!(!path.exists());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn remove_src_if_created_empty_keeps_foreign_entries_and_preexisting_directories() {
        let directory = temporary_project_dir("src-clean");
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        let occupied = directory.join("occupied");
        fs::create_dir(&occupied).unwrap();
        fs::write(occupied.join("user.txt"), b"keep").unwrap();
        remove_src_if_created_empty(true, &occupied);
        assert_eq!(fs::read(occupied.join("user.txt")).unwrap(), b"keep");
        let empty = directory.join("empty");
        fs::create_dir(&empty).unwrap();
        remove_src_if_created_empty(true, &empty);
        assert!(!empty.exists());
        let prior = directory.join("prior");
        fs::create_dir(&prior).unwrap();
        remove_src_if_created_empty(false, &prior);
        assert!(prior.is_dir());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn initialize_project_rejects_a_non_directory_src_without_creating_a_manifest() {
        let directory = temporary_project_dir("src-file");
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("src"), b"SRC-IS-FILE\n").unwrap();
        let error = initialize_project(directory.clone(), "demo".parse().unwrap(), PackageType::Binary).unwrap_err();
        assert!(matches!(error, CliError::DestinationAlreadyExists(path) if path.ends_with("src")));
        assert!(!directory.join("Dargo.toml").exists());
        assert_eq!(fs::read(directory.join("src")).unwrap(), b"SRC-IS-FILE\n");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn run_rejects_a_path_without_a_name_component_before_writing() {
        let directory = temporary_project_dir("dotdot");
        fs::create_dir_all(&directory).unwrap();
        let error = run(
            InitCommand { name: None, lib: false, bin: true },
            DargoConfig { program_dir: directory.join(".."), target_dir: None },
        )
        .expect_err("a path ending in .. has no package name");
        assert!(matches!(error, CliError::InvalidPackageName(_)));
        assert!(!directory.join("Dargo.toml").exists());
        fs::remove_dir_all(directory).unwrap();
    }
}
