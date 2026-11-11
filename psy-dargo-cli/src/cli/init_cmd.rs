use std::path::PathBuf;

use clap::Args;
use psy_package::{CrateName, PackageType};

use super::DargoConfig;
use std::fs::{self, OpenOptions};
use std::io::Write;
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
            let name = config.program_dir.file_name().unwrap().to_str().unwrap();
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

    // Check both entry kinds and dangling links before creating any files.
    for path in [package_dir.join("Dargo.toml"), src_dir.join("main.psy"), src_dir.join("lib.psy")] {
        match fs::symlink_metadata(&path) {
            Ok(_) => return Err(CliError::DestinationAlreadyExists(path)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
            Err(error) => return Err(error.into()),
        }
    }
    if let Ok(metadata) = fs::symlink_metadata(&src_dir) {
        if metadata.file_type().is_symlink() {
            return Err(CliError::DestinationAlreadyExists(src_dir));
        }
    }
    fs::create_dir_all(&src_dir)?;
    let (entry, source) = match package_type {
        PackageType::Binary => ("main.psy", BIN_EXAMPLE),
        PackageType::Library => ("lib.psy", LIB_EXAMPLE),
    };
    // Exclusive opens refuse existing files and file symlinks without truncation.
    let mut manifest = OpenOptions::new().write(true).create_new(true).open(package_dir.join("Dargo.toml"))?;
    let mut source_file = OpenOptions::new().write(true).create_new(true).open(src_dir.join(entry))?;
    source_file.write_all(source.as_bytes())?;
    manifest.write_all(toml_contents.as_bytes())?;
    println!("Project successfully created! It is located at {}", package_dir.display());
    Ok(())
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
}
