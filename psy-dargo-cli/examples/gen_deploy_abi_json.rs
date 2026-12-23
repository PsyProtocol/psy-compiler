/// Tool to gather generated contract ABI JSON files into a genesis `abi/` directory
/// and update `circuits.json`.
///
/// Reads each generated `<name>.abi.json`, writes pretty-printed JSON into
/// `<output_dir>/<ContractName>.json` (preserving ABI struct field order), and
/// atomically updates `compiler_artifact` and `precompiles` inside `--circuits-path`
/// (defaulting to `<output_dir>/../circuits.json`) while preserving `signatures`,
/// `privacy`, and `networks` byte-for-byte in exact key order.
///
/// Usage:
///   cargo run --release --package dargo --example gen_deploy_abi_json -- \
///     --genesis-contracts <genesis_contracts.json> \
///     --token <token.json> \
///     [--circuits-path <circuits.json>] \
///     [--compiler-root <repo_dir>] \
///     <output_dir> \
///     <input1.abi.json>[:<name>] [<input2.abi.json>[:<name>]] ...
use std::{
    collections::BTreeSet,
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, bail};
use psy_abi::Abi;
use serde::Serialize;
use sha2::{Digest, Sha256};

// Same default genesis deployer user id as gen_deploy_json: GOVERNANCE_USER_ID
// (1_114_112) so genesis precompiles can only be upgraded by governance.
const DEFAULT_DEPLOYER: u64 = 1_114_112;

const ALLOWED_CIRCUITS_KEYS: [&str; 5] = [
    "signatures",
    "privacy",
    "compiler_artifact",
    "precompiles",
    "networks",
];

struct CliArgs {
    genesis_contracts_path: PathBuf,
    token_path: PathBuf,
    circuits_path: PathBuf,
    compiler_root: PathBuf,
    output_dir: PathBuf,
    inputs: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CompilerArtifact {
    compiler_revision: String,
    compiler_sources_hash: String,
    artifact_sha256: String,
    artifact_byte_size: u64,
    token_artifact_sha256: String,
    token_artifact_byte_size: u64,
}

#[derive(Serialize)]
struct ManifestPrecompile {
    contract_id: u32,
    name: String,
    contract_name: String,
    deployer: u64,
    abi_file: String,
    state_tree_height: u8,
}

struct PreparedAbiOutput {
    contract_name: String,
    abi_filename: String,
    pretty_abi: String,
}

fn default_compiler_root() -> anyhow::Result<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .context("CARGO_MANIFEST_DIR has no parent repository directory")
}

fn default_circuits_path(output_dir: &Path) -> PathBuf {
    if output_dir.file_name().is_some() {
        match output_dir.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join("circuits.json"),
            _ => PathBuf::from("circuits.json"),
        }
    } else {
        output_dir.join("..").join("circuits.json")
    }
}

fn print_usage() {
    eprintln!(
        "Usage: gen_deploy_abi_json --genesis-contracts <genesis_contracts.json> --token <token.json> [--circuits-path <circuits.json>] [--compiler-root <repo_dir>] <output_dir> <input1.abi.json>[:<name>] [<input2.abi.json>[:<name>]] ..."
    );
    eprintln!();
    eprintln!("Each input writes pretty-printed <ContractName>.json into <output_dir>.");
    eprintln!("Atomically updates compiler_artifact and precompiles in --circuits-path (default: <output_dir>/../circuits.json).");
    eprintln!("Default deployer: {}", DEFAULT_DEPLOYER);
}

fn parse_args<I>(iter: I) -> anyhow::Result<CliArgs>
where
    I: IntoIterator<Item = String>,
{
    let mut genesis_contracts_path: Option<PathBuf> = None;
    let mut token_path: Option<PathBuf> = None;
    let mut circuits_path: Option<PathBuf> = None;
    let mut compiler_root: Option<PathBuf> = None;
    let mut positional = Vec::new();

    let mut args = iter.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--genesis-contracts" => {
                let value = args.next().context("--genesis-contracts requires a path argument")?;
                genesis_contracts_path = Some(PathBuf::from(value));
            }
            "--token" => {
                let value = args.next().context("--token requires a path argument")?;
                token_path = Some(PathBuf::from(value));
            }
            "--circuits-path" => {
                let value = args.next().context("--circuits-path requires a path argument")?;
                circuits_path = Some(PathBuf::from(value));
            }
            "--compiler-root" => {
                let value = args.next().context("--compiler-root requires a path argument")?;
                compiler_root = Some(PathBuf::from(value));
            }
            "--help" | "-h" => {
                print_usage();
                std::process::exit(0);
            }
            flag if flag.starts_with('-') => {
                bail!("Unknown option: {flag}");
            }
            _ => positional.push(arg),
        }
    }

    if positional.len() < 2 {
        bail!("Missing <output_dir> and/or input ABI arguments");
    }

    let output_dir = PathBuf::from(positional.remove(0));
    let resolved_circuits_path = circuits_path.unwrap_or_else(|| default_circuits_path(&output_dir));
    Ok(CliArgs {
        genesis_contracts_path: genesis_contracts_path.context("--genesis-contracts is required")?,
        token_path: token_path.context("--token is required")?,
        circuits_path: resolved_circuits_path,
        compiler_root: match compiler_root {
            Some(path) => path,
            None => default_compiler_root()?,
        },
        output_dir,
        inputs: positional,
    })
}

fn get_file_stem(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("contract")
        .to_string()
}

fn state_tree_height_from_abi(abi: &Abi, input_path: &str) -> anyhow::Result<u8> {
    u8::try_from(abi.contract.state_tree_height).map_err(|_| {
        anyhow::anyhow!(
            "contract.state_tree_height {} in {} exceeds u8",
            abi.contract.state_tree_height,
            input_path
        )
    })
}

fn is_compiler_source(relative_path: &str) -> bool {
    let normalized = relative_path.replace('\\', "/");
    if normalized == ".compiler-artifact.json" {
        return false;
    }
    if matches!(
        normalized.as_str(),
        "Cargo.toml" | "Cargo.lock" | "rust-toolchain.toml" | "Makefile"
    ) {
        return true;
    }
    let basename = normalized.rsplit('/').next().unwrap_or(normalized.as_str());
    if matches!(basename, "build.rs" | "precompiles.json" | "package.json") {
        return true;
    }
    let lower = normalized.to_ascii_lowercase();
    [".rs", ".psy", ".toml", ".lock"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn git_output(repo_root: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .output()
        .with_context(|| format!("failed to run git {:?} in {}", args, repo_root.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git {:?} failed ({}): {}", args, output.status, stderr.trim());
    }
    Ok(output.stdout)
}

fn compute_compiler_provenance(repo_root: &Path) -> anyhow::Result<(String, String)> {
    let revision_bytes = git_output(repo_root, &["rev-parse", "HEAD"])?;
    let compiler_revision = String::from_utf8(revision_bytes)
        .context("git rev-parse HEAD output is not valid UTF-8")?
        .trim()
        .to_string();

    let tree_bytes = git_output(repo_root, &["ls-tree", "-r", "-z", "--full-tree", &compiler_revision])?;
    let mut entries: Vec<(String, String)> = Vec::new();
    for record in tree_bytes.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let tab = record
            .iter()
            .position(|&b| b == b'\t')
            .context("invalid git ls-tree record (missing tab)")?;
        let meta = std::str::from_utf8(&record[..tab]).context("non-UTF-8 git ls-tree metadata")?;
        let path = std::str::from_utf8(&record[tab + 1..]).context("non-UTF-8 git ls-tree path")?;
        let mut parts = meta.split_whitespace();
        let _mode = parts.next().context("missing mode in git ls-tree")?;
        let obj_type = parts.next().context("missing object type in git ls-tree")?;
        let blob_sha = parts.next().context("missing blob sha in git ls-tree")?;
        if obj_type != "blob" {
            bail!("unexpected non-blob git ls-tree entry `{meta}` for {path}");
        }
        if parts.next().is_some() {
            bail!("unexpected extra fields in git ls-tree entry `{meta}`");
        }
        if is_compiler_source(path) {
            entries.push((path.to_string(), blob_sha.to_string()));
        }
    }

    entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to spawn git cat-file --batch in {}", repo_root.display()))?;

    let mut stdin = child.stdin.take().context("missing stdin for git cat-file")?;
    let stdout = child.stdout.take().context("missing stdout for git cat-file")?;
    let mut reader = BufReader::new(stdout);
    let mut hasher = Sha256::new();
    let mut header = String::new();
    let mut blob = Vec::new();

    // Stream one object request/response at a time so neither pipe can fill and deadlock.
    let stream_res = (|| -> anyhow::Result<()> {
        for (path, expected_sha) in &entries {
            writeln!(stdin, "{expected_sha}")?;
            stdin.flush()?;

            header.clear();
            let n = reader.read_line(&mut header)?;
            if n == 0 {
                bail!("unexpected EOF from git cat-file --batch at {path}");
            }
            let mut parts = header.trim_end_matches(['\r', '\n']).split_whitespace();
            let sha = parts.next().context("missing sha in git cat-file header")?;
            let kind = parts.next().context("missing kind in git cat-file header")?;
            let size_str = parts.next().context("missing size in git cat-file header")?;
            if sha != expected_sha || kind != "blob" || parts.next().is_some() {
                bail!("unexpected git cat-file header `{}` for {path}", header.trim());
            }
            let size: usize = size_str
                .parse()
                .with_context(|| format!("invalid blob size `{size_str}` for {path}"))?;
            blob.resize(size, 0);
            reader.read_exact(&mut blob)?;
            let mut newline = [0u8; 1];
            reader.read_exact(&mut newline)?;
            if newline[0] != b'\n' {
                bail!("missing trailing newline after git cat-file blob for {path}");
            }

            hasher.update(path.as_bytes());
            hasher.update(b"\0");
            hasher.update(&blob);
            hasher.update(b"\0");
        }
        Ok(())
    })();

    drop(stdin);
    drop(reader);
    if let Err(err) = stream_res {
        let _ = child.kill();
        let _ = child.wait();
        return Err(err);
    }

    let status = child.wait()?;
    if !status.success() {
        bail!("git cat-file --batch exited with status {status}");
    }

    Ok((compiler_revision, hex::encode(hasher.finalize())))
}

fn digest_file(path: &Path) -> anyhow::Result<(String, u64)> {
    let bytes = fs::read(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let sha256 = hex::encode(Sha256::digest(&bytes));
    let byte_size = u64::try_from(bytes.len()).context("file size exceeds u64")?;
    Ok((sha256, byte_size))
}

fn skip_json_ws(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t' | b'\r' | b'\n') {
        pos += 1;
    }
    pos
}

fn scan_json_string(bytes: &[u8], start: usize) -> anyhow::Result<usize> {
    if bytes.get(start) != Some(&b'"') {
        bail!("expected JSON string at byte offset {start}");
    }
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Ok(i + 1),
            _ => i += 1,
        }
    }
    bail!("unterminated JSON string starting at byte offset {start}")
}

fn scan_json_value(bytes: &[u8], start: usize) -> anyhow::Result<usize> {
    let first = *bytes
        .get(start)
        .with_context(|| format!("unexpected EOF reading JSON value at byte offset {start}"))?;
    match first {
        b'"' => scan_json_string(bytes, start),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut i = start;
            while i < bytes.len() {
                match bytes[i] {
                    b'"' => i = scan_json_string(bytes, i)?,
                    b'{' | b'[' => {
                        depth += 1;
                        i += 1;
                    }
                    b'}' | b']' => {
                        depth -= 1;
                        i += 1;
                        if depth == 0 {
                            return Ok(i);
                        }
                    }
                    _ => i += 1,
                }
            }
            bail!("unterminated JSON container starting at byte offset {start}")
        }
        _ => {
            let mut i = start;
            while i < bytes.len()
                && !matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n' | b',' | b'}' | b']')
            {
                i += 1;
            }
            if i == start {
                bail!("unexpected token at byte offset {start}");
            }
            Ok(i)
        }
    }
}

fn extract_top_level_raw_entries(raw: &str) -> anyhow::Result<Vec<(String, &str)>> {
    let bytes = raw.as_bytes();
    let mut pos = skip_json_ws(bytes, 0);
    if bytes.get(pos) != Some(&b'{') {
        bail!("circuits.json root must be a JSON object");
    }
    pos = skip_json_ws(bytes, pos + 1);

    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();

    if bytes.get(pos) == Some(&b'}') {
        pos = skip_json_ws(bytes, pos + 1);
        if pos != bytes.len() {
            bail!("unexpected trailing data after circuits.json root object");
        }
        return Ok(entries);
    }

    loop {
        if bytes.get(pos) != Some(&b'"') {
            bail!("expected top-level string key at byte offset {pos}");
        }
        let key_end = scan_json_string(bytes, pos)?;
        let key: String = serde_json::from_str(&raw[pos..key_end])
            .context("invalid top-level key in circuits.json")?;
        if !seen.insert(key.clone()) {
            bail!("duplicate top-level key `{key}` in circuits.json");
        }

        pos = skip_json_ws(bytes, key_end);
        if bytes.get(pos) != Some(&b':') {
            bail!("expected `:` after key `{key}` in circuits.json");
        }
        let val_start = skip_json_ws(bytes, pos + 1);
        let val_end = scan_json_value(bytes, val_start)?;
        entries.push((key, &raw[val_start..val_end]));

        pos = skip_json_ws(bytes, val_end);
        match bytes.get(pos) {
            Some(&b',') => pos = skip_json_ws(bytes, pos + 1),
            Some(&b'}') => {
                pos = skip_json_ws(bytes, pos + 1);
                break;
            }
            _ => bail!("expected `,` or `}}` after top-level value in circuits.json"),
        }
    }

    if pos != bytes.len() {
        bail!("unexpected trailing data after circuits.json root object");
    }
    Ok(entries)
}

fn indent_pretty_value<T: Serialize + ?Sized>(value: &T) -> anyhow::Result<String> {
    let pretty = serde_json::to_string_pretty(value)?;
    Ok(pretty.replace('\n', "\n  "))
}

fn require_object_slice<'a>(
    root_obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    slice: Option<&'a str>,
) -> anyhow::Result<&'a str> {
    let value = root_obj
        .get(key)
        .with_context(|| format!("circuits.json is missing required key `{key}`"))?;
    if !value.is_object() {
        bail!("circuits.json key `{key}` must be a JSON object");
    }
    slice.with_context(|| format!("circuits.json is missing raw slice for `{key}`"))
}

fn update_circuits_manifest_str(
    existing_raw: &str,
    compiler_artifact: &CompilerArtifact,
    precompiles: &[ManifestPrecompile],
) -> anyhow::Result<String> {
    let parsed: serde_json::Value = serde_json::from_str(existing_raw)
        .context("Failed to parse existing circuits.json")?;
    let root_obj = parsed
        .as_object()
        .context("circuits.json root must be a JSON object")?;

    let entries = extract_top_level_raw_entries(existing_raw)?;
    let mut signatures_raw: Option<&str> = None;
    let mut privacy_raw: Option<&str> = None;
    let mut networks_raw: Option<&str> = None;

    for (key, raw_value) in entries {
        if !ALLOWED_CIRCUITS_KEYS.contains(&key.as_str()) {
            bail!("Unexpected top-level key `{key}` in circuits.json");
        }
        match key.as_str() {
            "signatures" => signatures_raw = Some(raw_value),
            "privacy" => privacy_raw = Some(raw_value),
            "networks" => networks_raw = Some(raw_value),
            "compiler_artifact" | "precompiles" => {}
            _ => unreachable!(),
        }
    }

    let signatures_raw = require_object_slice(root_obj, "signatures", signatures_raw)?;
    let privacy_raw = require_object_slice(root_obj, "privacy", privacy_raw)?;
    let networks_raw = require_object_slice(root_obj, "networks", networks_raw)?;

    let compiler_artifact_json = indent_pretty_value(compiler_artifact)?;
    let precompiles_json = indent_pretty_value(precompiles)?;

    Ok(format!(
        "{{\n  \"signatures\": {signatures_raw},\n  \"privacy\": {privacy_raw},\n  \"compiler_artifact\": {compiler_artifact_json},\n  \"precompiles\": {precompiles_json},\n  \"networks\": {networks_raw}\n}}\n"
    ))
}

fn write_bytes_atomically(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("Failed to create parent directory {}", parent.display()))?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output.json");
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let result = (|| -> anyhow::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .with_context(|| format!("Failed to create temp file {}", temp_path.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("Failed to write temp file {}", temp_path.display()))?;
        file.flush()
            .with_context(|| format!("Failed to flush temp file {}", temp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("Failed to sync temp file {}", temp_path.display()))?;
        drop(file);
        fs::rename(&temp_path, path).with_context(|| {
            format!(
                "Failed to atomically replace {} with {}",
                path.display(),
                temp_path.display()
            )
        })?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

fn run(args: &CliArgs) -> anyhow::Result<()> {
    let existing_circuits_raw = fs::read_to_string(&args.circuits_path)
        .with_context(|| format!("Failed to read {}", args.circuits_path.display()))?;

    let mut prepared_abis = Vec::with_capacity(args.inputs.len());
    let mut precompiles = Vec::with_capacity(args.inputs.len());
    let mut seen_names = BTreeSet::new();
    let mut seen_filenames = BTreeSet::new();

    for (i, input_arg) in args.inputs.iter().enumerate() {
        let (input_path, name) = match input_arg.split_once(':') {
            Some((path, n)) => (path, n.to_string()),
            None => (input_arg.as_str(), get_file_stem(input_arg)),
        };

        let raw = fs::read_to_string(input_path)
            .map_err(|e| anyhow::anyhow!("Failed to read {}: {}", input_path, e))?;
        let abi: Abi = serde_json::from_str(&raw)
            .map_err(|e| anyhow::anyhow!("Failed to parse {}: {}", input_path, e))?;

        let contract_name = abi.contract.name.clone();
        let state_tree_height = state_tree_height_from_abi(&abi, input_path)?;
        let abi_filename = format!("{contract_name}.json");

        if !seen_names.insert(name.clone()) {
            bail!("Duplicate precompile name `{name}`");
        }
        if !seen_filenames.insert(abi_filename.clone()) {
            bail!("Duplicate output ABI filename `{abi_filename}`");
        }

        let mut pretty_abi = abi
            .to_json()
            .map_err(|e| anyhow::anyhow!("Failed to format ABI {}: {}", input_path, e))?;
        pretty_abi.push('\n');

        prepared_abis.push(PreparedAbiOutput {
            contract_name: contract_name.clone(),
            abi_filename: abi_filename.clone(),
            pretty_abi,
        });
        precompiles.push(ManifestPrecompile {
            contract_id: u32::try_from(i).context("precompile count exceeds u32")?,
            name,
            contract_name,
            deployer: DEFAULT_DEPLOYER,
            abi_file: abi_filename,
            state_tree_height,
        });
    }

    let (compiler_revision, compiler_sources_hash) = compute_compiler_provenance(&args.compiler_root)?;
    let (artifact_sha256, artifact_byte_size) = digest_file(&args.genesis_contracts_path)?;
    let (token_artifact_sha256, token_artifact_byte_size) = digest_file(&args.token_path)?;

    let compiler_artifact = CompilerArtifact {
        compiler_revision,
        compiler_sources_hash,
        artifact_sha256,
        artifact_byte_size,
        token_artifact_sha256,
        token_artifact_byte_size,
    };

    let updated_circuits = update_circuits_manifest_str(
        &existing_circuits_raw,
        &compiler_artifact,
        &precompiles,
    )?;

    fs::create_dir_all(&args.output_dir)
        .map_err(|e| anyhow::anyhow!("Failed to create {}: {}", args.output_dir.display(), e))?;

    for (i, (output, entry)) in prepared_abis.iter().zip(precompiles.iter()).enumerate() {
        let abi_path = args.output_dir.join(&output.abi_filename);
        write_bytes_atomically(&abi_path, output.pretty_abi.as_bytes())
            .with_context(|| format!("Failed to write {}", abi_path.display()))?;
        println!(
            "[{}] contract={} name={} abi_file={}",
            i, output.contract_name, entry.name, output.abi_filename
        );
    }

    write_bytes_atomically(&args.circuits_path, updated_circuits.as_bytes())
        .with_context(|| format!("Failed to update {}", args.circuits_path.display()))?;

    println!();
    println!(
        "Written {} ABI file(s) to {} and updated {}",
        args.inputs.len(),
        args.output_dir.display(),
        args.circuits_path.display()
    );

    Ok(())
}

fn main() -> anyhow::Result<()> {
    let args = match parse_args(env::args().skip(1)) {
        Ok(args) => args,
        Err(err) => {
            eprintln!("Error: {err}");
            eprintln!();
            print_usage();
            std::process::exit(1);
        }
    };

    run(&args)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);
            let seq = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!(
                "psy-gen-deploy-abi-json-test-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn sample_abi(name: &str, state_tree_height: u16) -> Abi {
        serde_json::from_value(serde_json::json!({
            "schema_version": "2.0.0",
            "contract": {
                "name": name,
                "state_tree_height": state_tree_height,
                "state": [],
                "state_layout": {
                    "layout_version": 1,
                    "encoding_version": 1,
                    "field_count": 0,
                    "slot_count": 0,
                    "fields": [],
                    "type_proof_plan": {
                        "protocol_version": 1,
                        "nodes": [],
                        "field_nodes": []
                    }
                },
                "methods": []
            },
            "types": []
        }))
        .unwrap()
    }

    fn git_cmd(repo_root: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn reads_state_tree_height_from_contract_abi() {
        let abi = sample_abi("ProtocolConfig", 11);
        assert_eq!(state_tree_height_from_abi(&abi, "contract.abi.json").unwrap(), 11);
    }

    #[test]
    fn rejects_out_of_range_state_tree_height() {
        let too_large = sample_abi("Large", 256);
        assert!(state_tree_height_from_abi(&too_large, "large.abi.json").is_err());
    }

    #[test]
    fn parse_args_defaults_and_overrides_circuits_path() {
        let default_args = parse_args([
            "--genesis-contracts".to_string(),
            "/tmp/g/genesis_contracts.json".to_string(),
            "--token".to_string(),
            "/tmp/g/token.json".to_string(),
            "/tmp/g/abi".to_string(),
            "token.abi.json:token".to_string(),
        ])
        .unwrap();
        assert_eq!(default_args.circuits_path, PathBuf::from("/tmp/g/circuits.json"));

        let rel_args = parse_args([
            "--genesis-contracts".to_string(),
            "genesis_contracts.json".to_string(),
            "--token".to_string(),
            "token.json".to_string(),
            "abi".to_string(),
            "token.abi.json:token".to_string(),
        ])
        .unwrap();
        assert_eq!(rel_args.circuits_path, PathBuf::from("circuits.json"));

        let override_args = parse_args([
            "--genesis-contracts".to_string(),
            "/tmp/g/genesis_contracts.json".to_string(),
            "--token".to_string(),
            "/tmp/g/token.json".to_string(),
            "--circuits-path".to_string(),
            "/custom/circuits.json".to_string(),
            "/tmp/g/abi".to_string(),
            "token.abi.json:token".to_string(),
        ])
        .unwrap();
        assert_eq!(override_args.circuits_path, PathBuf::from("/custom/circuits.json"));
    }

    #[test]
    fn update_circuits_manifest_preserves_sections_byte_for_byte_in_exact_order() {
        let signatures_raw = concat!(
            "{\n",
            "    \"ZKSign\": {\n",
            "      \"defaultVersion\": 1,\n",
            "      \"versions\": [\n",
            "        {\n",
            "          \"version\": 1,\n",
            "          \"fingerprint\": \"aaa\"\n",
            "        }\n",
            "      ]\n",
            "    },\n",
            "    \"SECP256K1Sign\": {\n",
            "      \"defaultVersion\": 1\n",
            "    },\n",
            "    \"EthPersonalSECP256K1Sign\": {\n",
            "      \"defaultVersion\": 1\n",
            "    }\n",
            "  }"
        );
        let privacy_raw = concat!(
            "{\n",
            "    \"private_note_inclusion\": [\n",
            "      \"1\",\n",
            "      \"2\",\n",
            "      \"3\",\n",
            "      \"4\"\n",
            "    ],\n",
            "    \"shield_deposit_claim\": [\n",
            "      \"5\",\n",
            "      \"6\",\n",
            "      \"7\",\n",
            "      \"8\"\n",
            "    ]\n",
            "  }"
        );
        let networks_raw = concat!(
            "{\n",
            "    \"localhost\": {\n",
            "      \"magic\": \"0x1337CF514544CF69\",\n",
            "      \"note\": \"keep {braces} and \\\"quotes\\\" intact\"\n",
            "    },\n",
            "    \"testnet\": {\n",
            "      \"magic\": \"0x1337CF514544CF69\"\n",
            "    },\n",
            "    \"mainnet\": {\n",
            "      \"magic\": \"0x1337CF514544C069\",\n",
            "      \"multisig\": null\n",
            "    }\n",
            "  }"
        );

        let existing = format!(
            "{{\n  \"signatures\": {signatures_raw},\n  \"privacy\": {privacy_raw},\n  \"compiler_artifact\": {{ \"compilerRevision\": \"stale\" }},\n  \"precompiles\": [],\n  \"networks\": {networks_raw}\n}}\n"
        );

        let artifact = CompilerArtifact {
            compiler_revision: "rev123".to_string(),
            compiler_sources_hash: "hash456".to_string(),
            artifact_sha256: "artsha".to_string(),
            artifact_byte_size: 100,
            token_artifact_sha256: "toksha".to_string(),
            token_artifact_byte_size: 50,
        };
        let precompiles = vec![ManifestPrecompile {
            contract_id: 0,
            name: "token".to_string(),
            contract_name: "PsyTokenContract".to_string(),
            deployer: 0,
            abi_file: "PsyTokenContract.json".to_string(),
            state_tree_height: 32,
        }];

        let updated = update_circuits_manifest_str(&existing, &artifact, &precompiles).unwrap();
        let expected = format!(
            concat!(
                "{{\n",
                "  \"signatures\": {},\n",
                "  \"privacy\": {},\n",
                "  \"compiler_artifact\": {{\n",
                "    \"compilerRevision\": \"rev123\",\n",
                "    \"compilerSourcesHash\": \"hash456\",\n",
                "    \"artifactSha256\": \"artsha\",\n",
                "    \"artifactByteSize\": 100,\n",
                "    \"tokenArtifactSha256\": \"toksha\",\n",
                "    \"tokenArtifactByteSize\": 50\n",
                "  }},\n",
                "  \"precompiles\": [\n",
                "    {{\n",
                "      \"contract_id\": 0,\n",
                "      \"name\": \"token\",\n",
                "      \"contract_name\": \"PsyTokenContract\",\n",
                "      \"deployer\": 0,\n",
                "      \"abi_file\": \"PsyTokenContract.json\",\n",
                "      \"state_tree_height\": 32\n",
                "    }}\n",
                "  ],\n",
                "  \"networks\": {}\n",
                "}}\n"
            ),
            signatures_raw, privacy_raw, networks_raw
        );
        assert_eq!(updated, expected);

        let entries = extract_top_level_raw_entries(&updated).unwrap();
        let keys: Vec<&str> = entries.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            vec!["signatures", "privacy", "compiler_artifact", "precompiles", "networks"]
        );
        assert_eq!(entries[0].1, signatures_raw);
        assert_eq!(entries[1].1, privacy_raw);
        assert_eq!(entries[4].1, networks_raw);
    }

    #[test]
    fn update_circuits_manifest_rejects_missing_unknown_or_duplicate_keys() {
        let artifact = CompilerArtifact {
            compiler_revision: "rev".to_string(),
            compiler_sources_hash: "src".to_string(),
            artifact_sha256: "art".to_string(),
            artifact_byte_size: 1,
            token_artifact_sha256: "tok".to_string(),
            token_artifact_byte_size: 1,
        };

        let missing_networks = r#"{"signatures":{},"privacy":{}}"#;
        assert!(update_circuits_manifest_str(missing_networks, &artifact, &[]).is_err());

        let non_object_privacy = r#"{"signatures":{},"privacy":null,"networks":{}}"#;
        assert!(update_circuits_manifest_str(non_object_privacy, &artifact, &[]).is_err());

        let unknown_key = r#"{"signatures":{},"privacy":{},"extra":1,"networks":{}}"#;
        assert!(update_circuits_manifest_str(unknown_key, &artifact, &[]).is_err());

        let duplicate_key = r#"{"signatures":{},"signatures":{"x":1},"privacy":{},"networks":{}}"#;
        assert!(update_circuits_manifest_str(duplicate_key, &artifact, &[]).is_err());
    }

    #[test]
    fn is_compiler_source_filters_expected_paths() {
        assert!(is_compiler_source("Cargo.toml"));
        assert!(is_compiler_source("psy-precompiles/privacy_fingerprints/src/lib.psy"));
        assert!(is_compiler_source("psy-precompiles/src/test_precompile_loader.rs"));
        assert!(is_compiler_source("psy-precompiles/token/Dargo.toml"));
        assert!(is_compiler_source("psy-dargo-cli/examples/gen_deploy_abi_json.rs"));
        assert!(is_compiler_source("psy-precompiles/precompiles.json"));
        assert!(!is_compiler_source(".compiler-artifact.json"));
        assert!(!is_compiler_source("README.md"));
    }

    #[test]
    fn run_writes_seven_abis_without_abi_list_and_updates_circuits_atomically() {
        let temp = TempDirGuard::new("end-to-end");
        let repo_dir = temp.path.join("compiler-repo");
        let genesis_dir = temp.path.join("psy-genesis");
        let abi_inputs_dir = temp.path.join("abi-inputs");
        let output_dir = genesis_dir.join("abi");
        fs::create_dir_all(repo_dir.join("psy-precompiles/privacy_fingerprints/src")).unwrap();
        fs::create_dir_all(&genesis_dir).unwrap();
        fs::create_dir_all(&abi_inputs_dir).unwrap();

        // Populate a compiler repository without psy-precompiles/build.rs.
        fs::write(repo_dir.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
        fs::write(
            repo_dir.join("psy-precompiles/privacy_fingerprints/src/lib.psy"),
            "pub fn fp() -> u64 { 1 }\n",
        )
        .unwrap();
        fs::write(repo_dir.join("psy-precompiles/precompiles.json"), "{}\n").unwrap();
        fs::write(repo_dir.join("README.md"), "ignored\n").unwrap();

        git_cmd(&repo_dir, &["init"]);
        git_cmd(&repo_dir, &["add", "."]);
        git_cmd(
            &repo_dir,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "init",
            ],
        );

        let genesis_contracts_path = genesis_dir.join("genesis_contracts.json");
        let token_path = genesis_dir.join("token.json");
        fs::write(&genesis_contracts_path, b"dummy-genesis-contracts-payload").unwrap();
        fs::write(&token_path, b"dummy-token-payload").unwrap();

        let signatures_raw = "{\n    \"ZKSign\": { \"defaultVersion\": 1 },\n    \"SECP256K1Sign\": { \"defaultVersion\": 1 },\n    \"EthPersonalSECP256K1Sign\": { \"defaultVersion\": 1 }\n  }";
        let privacy_raw = "{\n    \"private_note_inclusion\": [\"1\", \"2\", \"3\", \"4\"],\n    \"shield_deposit_claim\": [\"5\", \"6\", \"7\", \"8\"]\n  }";
        let networks_raw = "{\n    \"localhost\": { \"magic\": \"0x1337CF514544CF69\" },\n    \"testnet\": { \"magic\": \"0x1337CF514544CF69\" },\n    \"mainnet\": { \"magic\": \"0x1337CF514544C069\" }\n  }";

        let circuits_path = genesis_dir.join("circuits.json");
        let initial_circuits = format!(
            "{{\n  \"signatures\": {signatures_raw},\n  \"privacy\": {privacy_raw},\n  \"compiler_artifact\": {{ \"compilerRevision\": \"old\" }},\n  \"precompiles\": [],\n  \"networks\": {networks_raw}\n}}\n"
        );
        fs::write(&circuits_path, &initial_circuits).unwrap();

        let specs = [
            ("token", "PsyTokenContract", 32u16),
            ("protocol_config", "ProtocolConfig", 11u16),
            ("deposit_tree", "PsyDepositTreeContract", 15u16),
            ("withdrawal_tree", "PsyWithdrawalTreeContract", 15u16),
            ("usdt", "USDTTokenContract", 32u16),
            ("faucet", "PsyFaucetContract", 31u16),
            ("eth", "ETHTokenContract", 32u16),
        ];

        let mut raw_args = vec![
            "--genesis-contracts".to_string(),
            genesis_contracts_path.display().to_string(),
            "--token".to_string(),
            token_path.display().to_string(),
            "--compiler-root".to_string(),
            repo_dir.display().to_string(),
            output_dir.display().to_string(),
        ];

        for (name, contract_name, height) in &specs {
            let input_file = abi_inputs_dir.join(format!("{name}.abi.json"));
            let abi = sample_abi(contract_name, *height);
            fs::write(&input_file, abi.to_json().unwrap()).unwrap();
            raw_args.push(format!("{}:{name}", input_file.display()));
        }

        let cli_args = parse_args(raw_args).unwrap();
        assert_eq!(cli_args.circuits_path, circuits_path);
        run(&cli_args).unwrap();

        let written_files: BTreeSet<String> = fs::read_dir(&output_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        let expected_files: BTreeSet<String> = specs
            .iter()
            .map(|(_, contract_name, _)| format!("{contract_name}.json"))
            .collect();
        assert_eq!(written_files, expected_files);
        assert!(!output_dir.join(["abi_list", "json"].join(".")).exists());

        let genesis_entries: BTreeSet<String> = fs::read_dir(&genesis_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(genesis_entries.iter().all(|name| !name.contains(".tmp.")));

        let updated_raw = fs::read_to_string(&circuits_path).unwrap();
        let top_entries = extract_top_level_raw_entries(&updated_raw).unwrap();
        let top_keys: Vec<&str> = top_entries.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            top_keys,
            vec!["signatures", "privacy", "compiler_artifact", "precompiles", "networks"]
        );
        assert_eq!(top_entries[0].1, signatures_raw);
        assert_eq!(top_entries[1].1, privacy_raw);
        assert_eq!(top_entries[4].1, networks_raw);

        let parsed: serde_json::Value = serde_json::from_str(&updated_raw).unwrap();
        let (expected_rev, expected_src_hash) = compute_compiler_provenance(&repo_dir).unwrap();
        let (expected_art_sha, expected_art_size) = digest_file(&genesis_contracts_path).unwrap();
        let (expected_tok_sha, expected_tok_size) = digest_file(&token_path).unwrap();

        assert_eq!(
            parsed["compiler_artifact"],
            serde_json::json!({
                "compilerRevision": expected_rev,
                "compilerSourcesHash": expected_src_hash,
                "artifactSha256": expected_art_sha,
                "artifactByteSize": expected_art_size,
                "tokenArtifactSha256": expected_tok_sha,
                "tokenArtifactByteSize": expected_tok_size,
            })
        );

        let precompiles = parsed["precompiles"].as_array().unwrap();
        assert_eq!(precompiles.len(), 7);
        for (idx, (name, contract_name, height)) in specs.iter().enumerate() {
            assert_eq!(
                precompiles[idx],
                serde_json::json!({
                    "contract_id": idx,
                    "name": name,
                    "contract_name": contract_name,
                    "deployer": DEFAULT_DEPLOYER,
                    "abi_file": format!("{contract_name}.json"),
                    "state_tree_height": height,
                })
            );
            assert!(precompiles[idx].get("abi_path").is_none());
        }

        // Fail-closed check: invalid circuits.json aborts before creating output_dir or writing ABIs.
        let bad_dir = temp.path.join("bad-genesis");
        let bad_abi_dir = bad_dir.join("abi");
        let bad_circuits = bad_dir.join("circuits.json");
        fs::create_dir_all(&bad_dir).unwrap();
        fs::write(&bad_circuits, "{\"signatures\":{}}").unwrap();
        let bad_args = CliArgs {
            genesis_contracts_path,
            token_path,
            circuits_path: bad_circuits.clone(),
            compiler_root: repo_dir,
            output_dir: bad_abi_dir.clone(),
            inputs: vec![format!(
                "{}:token",
                abi_inputs_dir.join("token.abi.json").display()
            )],
        };
        assert!(run(&bad_args).is_err());
        assert!(!bad_abi_dir.exists());
        assert_eq!(fs::read_to_string(&bad_circuits).unwrap(), "{\"signatures\":{}}");
    }

    #[test]
    fn compute_compiler_provenance_streams_past_pipe_buffer_without_deadlock() {
        let temp = TempDirGuard::new("large-batch");
        let repo_dir = temp.path.join("repo");
        let src_dir = repo_dir.join("src");
        fs::create_dir_all(&src_dir).unwrap();

        // 2,000 tracked files produce >80 KiB of cat-file stdin requests and >256 KiB of stdout,
        // exceeding typical 64 KiB OS pipe buffers on both sides.
        let mut files: Vec<(String, Vec<u8>)> = (0..2_000)
            .map(|i| {
                let rel = format!("src/file_{i:04}.rs");
                let payload = format!("pub fn f_{i:04}() -> u64 {{ {} }}\n", "x".repeat(96)).into_bytes();
                fs::write(repo_dir.join(&rel), &payload).unwrap();
                (rel, payload)
            })
            .collect();
        files.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

        git_cmd(&repo_dir, &["init"]);
        git_cmd(&repo_dir, &["add", "."]);
        git_cmd(
            &repo_dir,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "large tree",
            ],
        );

        let mut expected_hasher = Sha256::new();
        for (rel, payload) in &files {
            expected_hasher.update(rel.as_bytes());
            expected_hasher.update(b"\0");
            expected_hasher.update(payload);
            expected_hasher.update(b"\0");
        }
        let expected_hash = hex::encode(expected_hasher.finalize());

        let (rev, actual_hash) = compute_compiler_provenance(&repo_dir).unwrap();
        assert_eq!(rev.len(), 40);
        assert_eq!(actual_hash, expected_hash);
    }
}
