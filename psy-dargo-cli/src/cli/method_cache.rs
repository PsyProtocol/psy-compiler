//! Method fingerprints for dargo compile and genesis generation.
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{ensure, Context, Result};
use psy_common::data::qhashout::GoldilocksHashOut as Fingerprint;
use psy_config::network_constants::{CONTRACT_FUNCTION_TREE_HEIGHT, GOVERNANCE_USER_ID, UPS_SESSION_PROOF_TREE_HEIGHT};
use psy_data::{
    config::store_config::{PsyHasher, C, D, F},
    qblock::cmds::deploy_contract::{get_code_root_by_code_hashes, QBCDeployContract},
    qdata::contract::ContractCodeDefinition,
};
use psy_vm::dpn::{
    contract::{dapen_fc_to_cfc_code_definition, hash_dpn_function},
    vm::def::DPNFunctionCircuitDefinition as Method,
};
use sha2::{Digest, Sha256};

#[derive(serde::Deserialize)]
struct Artifact {
    state_tree_height: u8,
    circuit_definitions: Vec<Method>,
    #[serde(default)]
    abi: Option<serde_json::Value>,
}

struct Contract {
    name: String,
    target: PathBuf,
    artifact: Artifact,
    imt_leaf_ranges: Vec<std::ops::Range<u64>>,
}

type Key = [u8; 32];

// Bump when prover, backend or circuit configuration changes can alter
// fingerprints for the same method and tree heights. CLI-only changes are safe.
const CIRCUIT_IMPLEMENTATION_VERSION: u32 = 2;
const CIRCUIT_CACHE_VERSION: u32 = 1;

fn cache_namespace() -> Sha256 {
    Sha256::new()
        .chain_update(CIRCUIT_CACHE_VERSION.to_le_bytes())
        .chain_update(CIRCUIT_IMPLEMENTATION_VERSION.to_le_bytes())
        .chain_update(psy_config::PSY_NETWORK_MAGIC.to_le_bytes())
        .chain_update(psy_config::CURRENT_NETWORK.as_bytes())
}

fn method_key(namespace: &Sha256, height: u8, imt_leaf_ranges: &[std::ops::Range<u64>], method: &Method) -> Result<Key> {
    let mut digest = namespace.clone();
    digest.update([height, UPS_SESSION_PROOF_TREE_HEIGHT]);
    digest.update((imt_leaf_ranges.len() as u64).to_le_bytes());
    for range in imt_leaf_ranges {
        digest.update(range.start.to_le_bytes());
        digest.update(range.end.to_le_bytes());
    }
    digest.update(serde_cbor::to_vec(method)?);
    Ok(digest.finalize().into())
}

// Bind the checksum to the key so misplaced entries also become misses.
// This is a local, trusted cache, not an authentication mechanism.
fn load(path: &Path, key: Key) -> Option<Fingerprint> {
    let bytes = fs::read(path).ok()?;
    let (checksum, payload) = bytes.split_at_checked(32)?;
    if checksum != &Sha256::new().chain_update(key).chain_update(payload).finalize()[..] {
        return None;
    }
    serde_json::from_slice(payload).ok()
}

fn save(path: &Path, key: Key, fp: Fingerprint) -> Result<()> {
    let payload = serde_json::to_vec(&fp)?;
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().context("missing cache directory")?)?;
    tmp.write_all(&Sha256::new().chain_update(key).chain_update(&payload).finalize())?;
    tmp.write_all(&payload)?;
    tmp.persist(path)?;
    Ok(())
}

// Recompute everything except the expensive fingerprint, in original method
// order.
fn deployment(height: u8, methods: &[Method], fps: impl Iterator<Item = Fingerprint>) -> Result<QBCDeployContract<F>> {
    let mut leaves = Vec::with_capacity(methods.len() * 2);
    let mut hashes = Vec::with_capacity(methods.len());
    let mut functions = Vec::with_capacity(methods.len());
    for (m, fp) in methods.iter().zip(fps) {
        let counts = ((m.circuit_outputs.len() as u64) << 32) | m.circuit_inputs.len() as u64;
        // Match psy_prover::session::contract_function_metadata on cache hits and misses.
        leaves.extend([fp, Fingerprint::from_values(m.method_id as u64, counts, m.sync_entry_mode(), u64::from(m.has_sync_call()))]);
        functions.push(dapen_fc_to_cfc_code_definition(m).with_context(|| format!("failed to convert method {}", m.name))?);
        hashes.push(hash_dpn_function::<F>(m));
    }
    assert_eq!(functions.len(), methods.len());
    Ok(QBCDeployContract {
        deployer: GOVERNANCE_USER_ID,
        code_definition: ContractCodeDefinition {
            map_layout_opening: None,
            state_tree_height: height.into(),
            functions,
        },
        function_whitelist: leaves,
        code_root: get_code_root_by_code_hashes::<F, PsyHasher>(&hashes, CONTRACT_FUNCTION_TREE_HEIGHT - 1),
    })
}

fn imt_leaf_ranges_for_abi(abi: Option<&serde_json::Value>, state_tree_height: u8) -> Result<Vec<std::ops::Range<u64>>> {
    let Some(abi) = abi else {
        return Ok(Vec::new());
    };
    let abi_json = serde_json::to_string(abi)?;
    psy_prover::session::compile_bridge::imt_leaf_ranges_from_abi_json(&abi_json, u16::from(state_tree_height))
}

fn fingerprint(height: u8, imt_leaf_ranges: &[std::ops::Range<u64>], method: &Method) -> Result<Fingerprint> {
    let (_, deploy) = psy_prover::session::gen_contract_deploy_and_circuits_with_imt_ranges::<C, D>(
        GOVERNANCE_USER_ID,
        height,
        std::slice::from_ref(method),
        imt_leaf_ranges,
    )?;
    deploy.function_whitelist.first().copied().context("empty method whitelist")
}

pub(super) fn warm(target: &Path, name: &str, height: u16, circuit_definitions: Vec<Method>, abi: &psy_abi::Abi) -> Result<()> {
    let state_tree_height: u8 = height.try_into()?;
    let abi_value = serde_json::to_value(abi)?;
    let imt_leaf_ranges = imt_leaf_ranges_for_abi(Some(&abi_value), state_tree_height)?;
    let artifact = Artifact {
        state_tree_height,
        circuit_definitions,
        abi: Some(abi_value),
    };
    resolve(&[Contract {
        name: name.to_owned(),
        target: target.to_owned(),
        artifact,
        imt_leaf_ranges,
    }])?;
    Ok(())
}

pub(super) fn write_genesis(output: &Path, args: impl Iterator<Item = PathBuf>) -> Result<()> {
    let mut contracts = Vec::new();
    for path in args {
        let name = path.file_stem().and_then(|s| s.to_str()).context("invalid contract name")?.to_owned();
        let artifact: Artifact = serde_json::from_slice(&fs::read(&path)?).with_context(|| path.display().to_string())?;
        let imt_leaf_ranges = imt_leaf_ranges_for_abi(artifact.abi.as_ref(), artifact.state_tree_height)
            .with_context(|| path.display().to_string())?;
        let target = path.parent().context("missing artifact directory")?.to_owned();
        contracts.push(Contract { name, target, artifact, imt_leaf_ranges });
    }
    ensure!(!contracts.is_empty(), "no contracts");
    let (order, fingerprints) = resolve(&contracts)?;
    let mut deployments = Vec::new();
    for (contract, keys) in contracts.into_iter().zip(order) {
        let a = contract.artifact;
        let deploy = deployment(a.state_tree_height, &a.circuit_definitions, keys.iter().map(|k| fingerprints[k]))?;
        let mut value = serde_json::to_value(deploy)?;
        value["name"] = contract.name.into();
        deployments.push(value);
    }
    let json = serde_json::to_vec_pretty(&deployments)?;
    fs::write(output, zstd::encode_all(json.as_slice(), 3)?)?;
    Ok(())
}

fn resolve(contracts: &[Contract]) -> Result<(Vec<Vec<Key>>, BTreeMap<Key, Fingerprint>)> {
    let jobs = env::var("PSY_GENESIS_JOBS").unwrap_or_else(|_| "1".into()).parse::<usize>()?;
    ensure!(jobs > 0, "PSY_GENESIS_JOBS must be positive");

    let namespace = cache_namespace();
    let mut missing = BTreeSet::new();
    let mut pending = BTreeMap::new();
    let mut order = Vec::new();
    let mut fingerprints = BTreeMap::new();
    for contract in contracts {
        let a = &contract.artifact;
        let cache = contract.target.join("cache");
        fs::create_dir_all(&cache)?;
        let mut keys = Vec::new();
        for m in &a.circuit_definitions {
            let key = method_key(&namespace, a.state_tree_height, &contract.imt_leaf_ranges, m)?;
            keys.push(key);
            let path = cache.join(hex::encode(key));
            if let Some(fp) = load(&path, key) {
                fingerprints.insert(key, fp);
            } else {
                missing.insert((key, path));
                pending.entry(key).or_insert((
                    a.state_tree_height,
                    contract.imt_leaf_ranges.as_slice(),
                    m,
                    contract.name.as_str(),
                ));
            }
        }
        order.push(keys);
    }
    // A hit in any contract can fill the other contracts' missing copies.
    pending.retain(|key, _| !fingerprints.contains_key(key));
    eprintln!("genesis cache: {} unique hits, {} unique misses", fingerprints.len(), pending.len());
    if !pending.is_empty() {
        fingerprints.extend(generate(pending.into_iter().collect(), jobs)?);
    }
    for (key, path) in missing {
        save(&path, key, fingerprints[&key])?;
    }
    Ok((order, fingerprints))
}

fn generate(mut work: Vec<(Key, (u8, &[std::ops::Range<u64>], &Method, &str))>, jobs: usize) -> Result<Vec<(Key, Fingerprint)>> {
    // Start large trees first. Each worker drops its circuit before taking another method.
    work.sort_by_key(|(_, (_, _, m, _))| std::cmp::Reverse(m.definitions.len()));
    // Use separate workers for method scheduling. Installing the prover in
    // a one-thread Rayon pool would serialize its internal parallel work.
    let workers = jobs.min(work.len());
    let queue = std::sync::Mutex::new(work.into_iter());
    std::thread::scope(|scope| -> Result<Vec<_>> {
        let mut handles = Vec::new();
        for _ in 0..workers {
            handles.push(scope.spawn(|| -> Result<Vec<_>> {
                let mut results = Vec::new();
                loop {
                    let next = queue.lock().expect("method queue poisoned").next();
                    let Some((key, (height, imt_leaf_ranges, method, name))) = next else { break };
                    eprintln!("generating {name}.{}", method.name);
                    results.push((key, fingerprint(height, imt_leaf_ranges, method)?));
                }
                Ok(results)
            }));
        }
        let mut results = Vec::new();
        for handle in handles {
            results.extend(handle.join().map_err(|_| anyhow::anyhow!("method worker panicked"))??);
        }
        Ok(results)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_method(slot: u64) -> Method {
        serde_json::from_value(serde_json::json!({
            "name":"read", "method_id":1, "circuit_inputs":[], "circuit_outputs":[],
            "state_commands":[{"type":"GetSelfUserCurrentContractStateSlotSingle","sub_slot_index":slot}],
            "state_command_resolution_indices":[0], "assertions":[], "definitions":[]
        }))
        .unwrap()
    }

    #[test]
    fn cached_deployment_matches_prover_function_whitelist() -> Result<()> {
        let mut method = read_method(0);
        method.state_commands.clear();
        method.state_command_resolution_indices.clear();
        let methods = [method];
        let (_, expected) = psy_prover::session::gen_contract_deploy_and_circuits_for_functions::<C, D>(
            GOVERNANCE_USER_ID, 4, &methods,
        )?;
        let dir = tempfile::tempdir()?;
        let key = method_key(&cache_namespace(), 4, &[], &methods[0])?;
        let path = dir.path().join(hex::encode(key));
        save(&path, key, expected.function_whitelist[0])?;
        let cached = deployment(4, &methods, load(&path, key).into_iter())?;
        assert_eq!(methods[0].sync_entry_mode(), 1);
        assert_eq!(cached.function_whitelist, expected.function_whitelist);
        assert_eq!(cached.code_root, expected.code_root);
        Ok(())
    }

    #[test]
    fn storage_slot_and_tree_height_change_the_key() {
        let key = |slot, height, ranges: &[std::ops::Range<u64>]| {
            method_key(&Sha256::new(), height, ranges, &read_method(slot)).unwrap()
        };
        assert_ne!(key(1, 4, &[]), key(2, 4, &[]));
        assert_ne!(key(1, 4, &[]), key(1, 5, &[]));
        assert_ne!(key(1, 4, &[]), key(1, 4, &[4..8]));
    }

    #[test]
    fn cache_namespace_encodes_versions_and_network() {
        let mut bytes = Vec::new();
        bytes.extend(CIRCUIT_CACHE_VERSION.to_le_bytes());
        bytes.extend(CIRCUIT_IMPLEMENTATION_VERSION.to_le_bytes());
        bytes.extend(psy_config::PSY_NETWORK_MAGIC.to_le_bytes());
        bytes.extend(psy_config::CURRENT_NETWORK.as_bytes());
        assert_eq!(cache_namespace().finalize(), Sha256::digest(bytes));
    }

    #[test]
    fn shared_method_hit_populates_each_contract_cache() {
        let dir = tempfile::tempdir().unwrap();
        let contracts = ["first", "second"].map(|name| Contract {
            name: name.into(),
            target: dir.path().join(name).join("target"),
            artifact: Artifact { state_tree_height: 4, circuit_definitions: vec![read_method(1)], abi: None },
            imt_leaf_ranges: Vec::new(),
        });
        let key = method_key(&cache_namespace(), 4, &[], &read_method(1)).unwrap();
        let paths = contracts.each_ref().map(|contract| contract.target.join("cache").join(hex::encode(key)));
        let fp = Fingerprint::from_values(1, 2, 3, 4);
        fs::create_dir_all(paths[1].parent().unwrap()).unwrap();
        save(&paths[1], key, fp).unwrap();

        resolve(&contracts).unwrap();
        for path in paths {
            assert_eq!(load(&path, key), Some(fp));
        }
    }

    #[test]
    fn damaged_and_misplaced_entries_miss() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("entry");
        let fp = Fingerprint::from_values(1, 2, 3, 4);
        save(&path, [1; 32], fp).unwrap();
        assert_eq!(load(&path, [1; 32]), Some(fp));
        assert_eq!(load(&path, [2; 32]), None);
        let mut bytes = fs::read(&path).unwrap();
        bytes[33] ^= 1;
        fs::write(&path, bytes).unwrap();
        assert_eq!(load(&path, [1; 32]), None);
        fs::write(&path, b"truncated").unwrap();
        assert_eq!(load(&path, [1; 32]), None);
        save(&path, [1; 32], fp).unwrap();
        assert_eq!(load(&path, [1; 32]), Some(fp));
    }
}
