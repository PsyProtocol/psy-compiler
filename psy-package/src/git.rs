use std::path::{Component, Path, PathBuf};

use crate::TAG_LATEST;

pub(crate) fn clone_git_repo(url: &str, tag: &str) -> Result<PathBuf, String> {
    use std::process::Command;

    let loc = git_dep_location_from_url(url, tag)?;
    if loc.exists() {
        return Ok(loc);
    }

    let mut cmd = Command::new("git");
    cmd.arg("-c")
        .arg("advice.detachedHead=false")
        .arg("-c")
        .arg("protocol.ext.allow=never")
        .arg("clone")
        .arg("--depth")
        .arg("1");

    if tag != TAG_LATEST {
        cmd.arg("--branch").arg(tag);
    }

    let status = cmd
        .arg("--")
        .arg(url)
        .arg(&loc)
        .status()
        .map_err(|e| format!("Failed to run git: {}", e))?;

    if !status.success() {
        return Err(format!("Git clone failed with status: {:?}", status));
    }

    Ok(loc)
}

fn validate_git_tag(tag: &str) -> Result<(), String> {
    if tag.is_empty()
        || tag.starts_with('-')
        || tag.contains('\\')
        || tag.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(format!("Invalid git tag: {tag:?}"));
    }
    Ok(())
}

fn parse_safe_git_url(url: &str) -> Result<url::Url, String> {
    if url.is_empty()
        || url.starts_with('-')
        || url.contains('\\')
        || url.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(format!("Invalid git URL: {url:?}"));
    }
    if let Ok(parsed) = url::Url::parse(url) {
        if !matches!(parsed.scheme(), "https" | "http" | "ssh" | "git") {
            return Err(format!("Unsupported git URL scheme: {}", parsed.scheme()));
        }
        if parsed.host_str().is_none_or(|h| h.is_empty() || h.starts_with('-')) {
            return Err(format!("Git URL missing valid host: {url:?}"));
        }
        return Ok(parsed);
    }
    if url.contains("://") {
        return Err(format!("Invalid git URL: {url:?}"));
    }
    let Some((authority, repo_path)) = url.split_once(':') else {
        return Err(format!("Invalid git URL: {url:?}"));
    };
    if authority.is_empty()
        || repo_path.is_empty()
        || repo_path.contains(':')
        || repo_path.starts_with('/')
        || repo_path.starts_with('-')
    {
        return Err(format!("Invalid git SSH URL: {url:?}"));
    }
    let parsed = url::Url::parse(&format!("ssh://{authority}/{repo_path}"))
        .map_err(|err| format!("Invalid git SSH URL {url:?}: {err}"))?;
    if parsed.host_str().is_none_or(|h| h.is_empty() || h.starts_with('-')) {
        return Err(format!("Git URL missing valid host: {url:?}"));
    }
    Ok(parsed)
}

fn git_dep_location_from_url(url: &str, tag: &str) -> Result<PathBuf, String> {
    let base_url = parse_safe_git_url(url)?;
    Ok(dargo_crates()?.join(resolve_folder_name(&base_url, tag)?))
}

fn push_safe_segment(folder: &mut PathBuf, segment: &str, label: &str) -> Result<(), String> {
    if segment.is_empty()
        || segment == "."
        || segment == ".."
        || segment.contains('/')
        || segment.contains('\\')
        || segment.chars().any(char::is_control)
    {
        return Err(format!("Invalid {label} segment: {segment:?}"));
    }
    let mut components = Path::new(segment).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(part)), None) => {
            folder.push(part);
            Ok(())
        }
        _ => Err(format!("Invalid {label} segment: {segment:?}")),
    }
}

fn resolve_folder_name(base: &url::Url, tag: &str) -> Result<String, String> {
    validate_git_tag(tag)?;
    let host = base
        .host_str()
        .ok_or_else(|| format!("Git URL missing host: {base}"))?;
    let mut folder = PathBuf::new();
    push_safe_segment(&mut folder, host, "host")?;
    for segment in base.path().split('/').filter(|s| !s.is_empty()) {
        push_safe_segment(&mut folder, segment, "path")?;
    }
    for segment in tag.split('/') {
        push_safe_segment(&mut folder, segment, "tag")?;
    }
    Ok(folder.to_string_lossy().into_owned())
}

fn dargo_crates() -> Result<PathBuf, String> {
    dirs::home_dir()
        .map(|home| home.join("dargo"))
        .ok_or_else(|| "HOME directory is not set".to_string())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use url::Url;

    use super::{clone_git_repo, dargo_crates, git_dep_location_from_url, resolve_folder_name};

    #[test]
    #[serial_test::serial]
    fn clone_git_repo_reuses_existing_checkouts_and_reports_spawn_failures() {
        let saved_home = std::env::var("HOME").ok();
        let saved_path = std::env::var("PATH").ok();
        let temp = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("HOME", temp.path()) };
        // With an empty PATH git cannot even spawn, so any Ok below proves the
        // pre-existing directory short-circuits the clone.
        unsafe { std::env::set_var("PATH", "") };

        let url = "https://github.com/PsyProtocol/psy-bigint.git";
        let loc = git_dep_location_from_url(url, "v0.1.17").unwrap();
        std::fs::create_dir_all(&loc).unwrap();
        assert_eq!(clone_git_repo(url, "v0.1.17"), Ok(loc));

        let result = clone_git_repo("https://github.com/PsyProtocol/definitely-missing.git", "v9.9.9");
        assert!(
            result.as_deref().err().is_some_and(|msg| msg.contains("Failed to run git")),
            "missing checkout with empty PATH must report the spawn failure: {result:?}"
        );

        unsafe { std::env::set_var("PATH", saved_path.unwrap_or_default()) };
        match saved_home {
            Some(home) => unsafe { std::env::set_var("HOME", home) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    #[test]
    fn test_resolve_folder_name() {
        let test_fixture = |url: &str| {
            let tag = "v0.1.17";
            let dir = resolve_folder_name(&Url::parse(url).unwrap(), tag).unwrap();
            assert_eq!(dir, "github.com/PsyProtocol/psy-bigint/v0.1.17");
        };
        test_fixture("https://github.com/PsyProtocol/psy-bigint/");
        test_fixture("https://github.com/PsyProtocol/psy-bigint");
        let ip_dir = resolve_folder_name(&Url::parse("http://127.0.0.1/org/repo.git").unwrap(), "main").unwrap();
        assert_eq!(ip_dir, "127.0.0.1/org/repo.git/main");
    }

    #[test]
    fn dependency_locations_support_https_ssh_and_malformed_urls() {
        let https = git_dep_location_from_url("https://github.com/PsyProtocol/psy-bigint.git", "main").unwrap();
        assert_eq!(
            https,
            dargo_crates().unwrap().join("github.com/PsyProtocol/psy-bigint.git/main")
        );

        let ssh = git_dep_location_from_url("git@github.com:PsyProtocol/psy-bigint.git", "v1").unwrap();
        assert_eq!(
            ssh,
            dargo_crates().unwrap().join("github.com/PsyProtocol/psy-bigint.git/v1")
        );

        let malformed = git_dep_location_from_url("not a valid url %", "tag");
        assert!(malformed.is_err(), "malformed git URL must be rejected: {malformed:?}");
    }

    #[test]
    fn rejects_flag_injection_unsafe_schemes_and_path_traversal() {
        for bad_url in [
            "--upload-pack=touch /tmp/pwned",
            "-c core.sshCommand=id",
            "file:///etc/passwd",
            "ext::sh -c id",
            "https://-evil.example/org/repo.git",
            "git@github.com:-org/repo.git",
        ] {
            assert!(
                git_dep_location_from_url(bad_url, "main").is_err(),
                "unsafe git URL must be rejected by URL validation before spawn: {bad_url}"
            );
            assert!(
                clone_git_repo(bad_url, "main").is_err(),
                "unsafe git URL must be rejected before spawn: {bad_url}"
            );
        }

        for bad_tag in ["", "-main", "--upload-pack=id", "../escape", "v1/../../escape", "a\\b", "v1 bad"] {
            assert!(
                git_dep_location_from_url("https://github.com/PsyProtocol/psy-bigint.git", bad_tag).is_err(),
                "unsafe git tag must be rejected: {bad_tag:?}"
            );
        }

        let nested_tag = git_dep_location_from_url("https://github.com/PsyProtocol/psy-bigint.git", "release/v1").unwrap();
        assert_eq!(
            nested_tag,
            dargo_crates().unwrap().join("github.com/PsyProtocol/psy-bigint.git/release/v1")
        );
    }

    #[test]
    fn dependency_location_uses_domain_path_and_tag() {
        assert_eq!(
            git_dep_location_from_url("https://example.test/org/repository", "release").unwrap(),
            dargo_crates().unwrap().join(PathBuf::from("example.test/org/repository/release"))
        );
    }

    #[test]
    fn rejects_empty_control_whitespace_and_malformed_ssh_urls() {
        for bad in [
            "",
            "https://example.com/a\\b",
            "https://example.com/a b",
            "https://example.com/a\nb",
            "https://:bad/org/repo",
            "unknown://broken",
            ":org/repo.git",
            "git@github.com:",
            "git@github.com:a:b.git",
            "git@github.com:/abs.git",
            "git@github.com:-flag.git",
            "git@:org/repo.git",
        ] {
            assert!(git_dep_location_from_url(bad, "main").is_err(), "expected error for {bad:?}");
        }
        assert!(git_dep_location_from_url("https://example.com/org/repo.git", "v1\n").is_err());
        assert!(git_dep_location_from_url("https://example.com/org/repo.git", ".").is_err());
        assert!(git_dep_location_from_url("https://example.com/org/repo.git", "a//b").is_err());
        assert!(resolve_folder_name(&Url::parse("http://example.com/a/../b").unwrap(), "main").is_ok());
        assert!(super::push_safe_segment(&mut PathBuf::new(), "..", "path").is_err());
        assert!(super::push_safe_segment(&mut PathBuf::new(), "a/b", "path").is_err());
        assert!(super::push_safe_segment(&mut PathBuf::new(), "a\0b", "path").is_err());
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn clone_git_repo_reports_nonzero_status_and_handles_latest_tag() {
        use std::os::unix::fs::PermissionsExt;

        let saved_home = std::env::var("HOME").ok();
        let saved_path = std::env::var("PATH").ok();
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_git = bin.join("git");
        std::fs::write(&fake_git, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o755)).unwrap();

        unsafe { std::env::set_var("HOME", temp.path()) };
        unsafe { std::env::set_var("PATH", &bin) };
        let fail = clone_git_repo("https://github.com/PsyProtocol/demo.git", crate::TAG_LATEST);
        assert!(fail.as_deref().err().is_some_and(|m| m.contains("Git clone failed with status")));

        std::fs::write(&fake_git, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ok = clone_git_repo("https://github.com/PsyProtocol/demo.git", crate::TAG_LATEST).unwrap();
        assert!(ok.ends_with("github.com/PsyProtocol/demo.git/latest"));

        unsafe { std::env::set_var("PATH", saved_path.unwrap_or_default()) };
        match saved_home {
            Some(home) => unsafe { std::env::set_var("HOME", home) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }
}
