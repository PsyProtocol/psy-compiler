use std::{
    collections::HashMap,
    fs,
    path::Path,
    sync::{Mutex, OnceLock},
};

use anyhow::{Context, Result};
use dargo::{
    cli::{
        doc_cmd::extract_function_metadata_from_context,
        resolve_crate_path_graph, save_build_artifact_to_file, with_workspace, DargoConfig,
    },
    compile_cmd::CompileOptions,
};
use psy_abi::AbiExtractor;
use psy_config::{ContractConfigGoldilocks, PrecompilesBuildConfigGoldilocks};
use psy_vm::dpn::vm::def::DPNFunctionCircuitDefinition;

use crate::{
    DEPOSIT_TREE_CONTRACT_ID, FAUCET_CONTRACT_ID, PROTOCOL_CONFIG_CONTRACT_ID,
    TOKEN_CONTRACT_ID, USDT_TOKEN_CONTRACT_ID, WITHDRAWAL_TREE_CONTRACT_ID,
};

struct PrecompileEntry {
    /// `None` for ETH: its ID is assigned when it is deployed.
    id: Option<u32>,
    name: &'static str,
    cache: &'static OnceLock<Vec<DPNFunctionCircuitDefinition>>,
}

static TOKEN_FUNCTIONS_ONCE: OnceLock<Vec<DPNFunctionCircuitDefinition>> = OnceLock::new();
static PROTOCOL_CONFIG_FUNCTIONS_ONCE: OnceLock<Vec<DPNFunctionCircuitDefinition>> = OnceLock::new();
static DEPOSIT_TREE_FUNCTIONS_ONCE: OnceLock<Vec<DPNFunctionCircuitDefinition>> = OnceLock::new();
static WITHDRAWAL_TREE_FUNCTIONS_ONCE: OnceLock<Vec<DPNFunctionCircuitDefinition>> = OnceLock::new();
static USDT_TOKEN_FUNCTIONS_ONCE: OnceLock<Vec<DPNFunctionCircuitDefinition>> = OnceLock::new();
static FAUCET_FUNCTIONS_ONCE: OnceLock<Vec<DPNFunctionCircuitDefinition>> = OnceLock::new();
static ETH_TOKEN_FUNCTIONS_ONCE: OnceLock<Vec<DPNFunctionCircuitDefinition>> = OnceLock::new();

const PRECOMPILES: &[PrecompileEntry] = &[
    PrecompileEntry { id: Some(TOKEN_CONTRACT_ID), name: "token", cache: &TOKEN_FUNCTIONS_ONCE },
    PrecompileEntry { id: Some(PROTOCOL_CONFIG_CONTRACT_ID), name: "protocol_config", cache: &PROTOCOL_CONFIG_FUNCTIONS_ONCE },
    PrecompileEntry { id: Some(DEPOSIT_TREE_CONTRACT_ID), name: "deposit_tree", cache: &DEPOSIT_TREE_FUNCTIONS_ONCE },
    PrecompileEntry { id: Some(WITHDRAWAL_TREE_CONTRACT_ID), name: "withdrawal_tree", cache: &WITHDRAWAL_TREE_FUNCTIONS_ONCE },
    PrecompileEntry { id: Some(USDT_TOKEN_CONTRACT_ID), name: "usdt_token", cache: &USDT_TOKEN_FUNCTIONS_ONCE },
    PrecompileEntry { id: Some(FAUCET_CONTRACT_ID), name: "faucet", cache: &FAUCET_FUNCTIONS_ONCE },
    PrecompileEntry { id: None, name: "eth_token", cache: &ETH_TOKEN_FUNCTIONS_ONCE },
];

// `psy-package` mutates `DARGO_STD_PATH` when unset during manifest resolution.
// Serialize cold compilations so parallel test threads cannot race on env vars.
static COMPILE_LOCK: Mutex<()> = Mutex::new(());

fn load_config() -> &'static PrecompilesBuildConfigGoldilocks {
    static CONFIG: OnceLock<PrecompilesBuildConfigGoldilocks> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let config_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("precompiles.json");
        let config_content = fs::read_to_string(&config_path)
            .unwrap_or_else(|e| panic!("Failed to read {}: {e}", config_path.display()));
        let config: PrecompilesBuildConfigGoldilocks = serde_json::from_str(&config_content)
            .unwrap_or_else(|e| panic!("Failed to parse {}: {e}", config_path.display()));
        assert_eq!(
            config.contracts.len(),
            PRECOMPILES.len(),
            "precompiles.json contract count drifted from lib.rs constants"
        );
        for (index, (contract, expected)) in config.contracts.iter().zip(PRECOMPILES.iter()).enumerate() {
            assert_eq!(
                contract.name, expected.name,
                "precompiles.json index {index} contract name drifted from lib.rs constants"
            );
            assert!(expected.id.is_none_or(|id| id == index as u32));
        }
        config
    })
}

fn compile_contract_to_temp_dir(contract: &ContractConfigGoldilocks) -> Result<(serde_json::Value, serde_json::Value)> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let contract_dir = manifest_dir.join(&contract.path);
    anyhow::ensure!(contract_dir.exists(), "Contract directory {} does not exist", contract_dir.display());

    let dargo_toml = contract_dir.join("Dargo.toml");
    anyhow::ensure!(dargo_toml.exists(), "Dargo.toml not found at {}", dargo_toml.display());

    let main_psy = contract_dir.join("src/main.psy");
    anyhow::ensure!(main_psy.exists(), "src/main.psy not found at {}", main_psy.display());

    let temp_target = tempfile::tempdir().context("create temporary target directory")?;
    let dargo_config = DargoConfig {
        program_dir: contract_dir,
        target_dir: Some(temp_target.path().to_path_buf()),
    };
    let compile_options = CompileOptions {
        contract_name: Some(contract.contract_name.clone()),
        method_names: Some(contract.method_names.clone()),
        entry_path: Some(main_psy),
        debug: false,
    };

    let _guard = COMPILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut compiled_paths = None;

    with_workspace(compile_options, dargo_config, |opts, workspace| {
        let crate_path_graph = resolve_crate_path_graph(&workspace, opts.entry_path.clone());
        let mut interpret_result = psy_interpreter::interpret(
            opts.contract_name.clone(),
            opts.method_names.clone().unwrap_or_default(),
            crate_path_graph,
        )?;
        let _function_metadata = extract_function_metadata_from_context(
            &mut interpret_result.ctx,
            &mut interpret_result.typechecker,
            &interpret_result.compile_results,
        );

        let extractor = AbiExtractor::new(contract.contract_name.clone());
        let inferred_height = extractor.compute_state_tree_height(&mut interpret_result.ctx.program);
        let state_tree_height = match contract.declared_state_tree_height {
            Some(declared) => {
                if inferred_height > u16::from(declared) || declared > 32 {
                    return Err(anyhow::anyhow!(
                        "Invalid declared state tree height {} for {} (inferred {})",
                        declared,
                        contract.name,
                        inferred_height
                    )
                    .into());
                }
                u16::from(declared)
            }
            None => inferred_height,
        };
        if state_tree_height > 32 {
            return Err(anyhow::anyhow!("Invalid state tree height for {}", contract.name).into());
        }
        if interpret_result.compile_results.len() != contract.method_names.len()
            || contract.method_names.iter().any(|name| {
                interpret_result
                    .compile_results
                    .iter()
                    .filter(|function| &function.name == name)
                    .count()
                    != 1
            })
        {
            return Err(anyhow::anyhow!(
                "Required precompile methods missing or duplicated for {}",
                contract.name
            )
            .into());
        }

        let method_metadata: HashMap<String, (u32, bool)> = interpret_result
            .compile_results
            .iter()
            .map(|function| (function.name.clone(), (function.method_id, function.is_view_function())))
            .collect();
        let abi = extractor
            .extract_abi(&mut interpret_result.ctx.program, state_tree_height, &method_metadata)
            .map_err(|error| anyhow::anyhow!("Failed to extract ABI for {}: {}", contract.name, error))?;
        if abi.contract.state_tree_height != state_tree_height {
            return Err(anyhow::anyhow!("ABI/artifact state tree height mismatch for {}", contract.name).into());
        }

        let artifact = serde_json::json!({
            "state_tree_height": state_tree_height,
            "circuit_definitions": &interpret_result.compile_results,
            "abi": &abi,
        });
        let abi_path = save_build_artifact_to_file(&abi, &format!("{}.abi", contract.name), &workspace.target_dir)?;
        let artifact_path = save_build_artifact_to_file(&artifact, &contract.name, &workspace.target_dir)?;
        compiled_paths = Some((artifact_path, abi_path));
        Ok(())
    })?;

    let (artifact_path, abi_path) = compiled_paths.context("compilation did not produce artifact paths")?;
    let artifact_json: serde_json::Value = serde_json::from_str(&fs::read_to_string(&artifact_path)?)
        .context("Invalid required precompile artifact")?;
    let abi_json: serde_json::Value = serde_json::from_str(&fs::read_to_string(&abi_path)?)
        .context("Invalid required precompile ABI")?;

    anyhow::ensure!(
        artifact_json["state_tree_height"] == artifact_json["abi"]["contract"]["state_tree_height"],
        "state_tree_height mismatch between artifact and embedded ABI for {}",
        contract.name
    );
    if let Some(declared) = contract.declared_state_tree_height {
        anyhow::ensure!(
            artifact_json["state_tree_height"] == u64::from(declared),
            "declared state_tree_height mismatch for {}",
            contract.name
        );
    }

    Ok((artifact_json, abi_json))
}

pub(crate) fn compile_contract_artifact_and_abi(contract_name: &str) -> (serde_json::Value, serde_json::Value) {
    let config = load_config();
    let contract = config
        .contracts
        .iter()
        .find(|c| c.name == contract_name)
        .unwrap_or_else(|| panic!("Unknown precompile contract: {contract_name}"));
    compile_contract_to_temp_dir(contract)
        .unwrap_or_else(|e| panic!("Failed to compile precompile {contract_name}: {e:#}"))
}

fn load_contract_functions(contract_name: &str) -> Vec<DPNFunctionCircuitDefinition> {
    let (artifact, _) = compile_contract_artifact_and_abi(contract_name);
    serde_json::from_value(artifact["circuit_definitions"].clone())
        .expect("Invalid required precompile functions")
}

/// Get precompiled contract functions by contract ID.
pub(crate) fn get_precompiled_contract_functions(contract_id: u32) -> Option<&'static Vec<DPNFunctionCircuitDefinition>> {
    let entry = PRECOMPILES.iter().find(|entry| entry.id == Some(contract_id))?;
    Some(contract_functions(entry))
}

fn contract_functions(entry: &'static PrecompileEntry) -> &'static Vec<DPNFunctionCircuitDefinition> {
    entry.cache.get_or_init(|| load_contract_functions(entry.name))
}

/// Get contract ID by name.
pub(crate) fn get_contract_id_by_name(contract_name: &str) -> Option<u32> {
    PRECOMPILES
        .iter()
        .find(|entry| entry.name == contract_name)
        .and_then(|entry| entry.id)
}

/// Get a specific function from a contract by name.
pub(crate) fn get_precompiled_contract_function_by_name(
    contract_name: &str,
    method_name: &str,
) -> Option<&'static DPNFunctionCircuitDefinition> {
    let entry = PRECOMPILES.iter().find(|entry| entry.name == contract_name)?;
    contract_functions(entry).iter().find(|f| f.name == method_name)
}

/// List all available contract names.
pub(crate) fn list_available_contracts() -> Vec<String> {
    PRECOMPILES.iter().map(|entry| entry.name.to_string()).collect()
}

/// List all methods for a specific contract.
pub(crate) fn list_contract_methods(contract_name: &str) -> Vec<String> {
    if let Some(contract_id) = get_contract_id_by_name(contract_name) {
        if let Some(functions) = get_precompiled_contract_functions(contract_id) {
            return functions.iter().map(|f| f.name.clone()).collect();
        }
    }
    Vec::new()
}
