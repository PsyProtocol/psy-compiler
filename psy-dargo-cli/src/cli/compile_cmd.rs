use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
};

use clap::Args;
use psy_abi::{Abi, AbiExtractor};
use psy_ast::{Identifier, Location, Program, Visibility};
use psy_parser::recursive::{parse_module_into, ParseModuleInput};
use psy_package::{ResolvedSourceWorkspace, VfsPath, Workspace};
use psy_vm::dpn::{
    ops::{exec_context::QExecContext, op_types::DPNOpType, state_cmd::data::DPNStateCmd},
    vm::def::DPNFunctionCircuitDefinition,
};
use serde::Serialize;

use crate::{
    cli::{
        doc_cmd::{extract_function_metadata_from_context, FunctionNode},
        save_build_artifact_to_file,
    },
    errors::Result,
};

/// Arguments for dargo compile
#[derive(Debug, Clone, Args)]
pub struct CompileCommand {
    #[clap(flatten)]
    pub compile_options: CompileOptions,
}

pub fn run(args: CompileCommand, workspace: Workspace) -> Result<()> {
    compile_workspace_full(&workspace, &args.compile_options)?;
    Ok(())
}

pub struct CompilationResult {
    pub state_tree_height: u16,
    pub circuit_definitions: Vec<DPNFunctionCircuitDefinition>,
    pub function_metadata: HashMap<String, FunctionNode>,
}

#[derive(Serialize)]
struct CompilationArtifact {
    state_tree_height: u16,
    circuit_definitions: Vec<DPNFunctionCircuitDefinition>,
    abi: Abi,
}

/// Compile the workspace and cache fingerprints for the emitted artifact.
pub fn compile_workspace_full(workspace: &Workspace, compile_options: &CompileOptions) -> Result<CompilationResult> {
    compile_workspace(workspace, compile_options, true)
}

// Execution and documentation build their own circuits after compilation.
pub(super) fn compile_workspace(workspace: &Workspace, compile_options: &CompileOptions, cache_fingerprints: bool) -> Result<CompilationResult> {
    let crate_path_graph = super::resolve_crate_path_graph(workspace, compile_options.entry_path.clone());
    let method_names = resolve_workspace_method_names(workspace, compile_options)?;

    let mut interpret_result = psy_interpreter::interpret(compile_options.contract_name.clone(), method_names, crate_path_graph)?;

    let function_metadata = extract_function_metadata_from_context(
        &mut interpret_result.ctx,
        &mut interpret_result.typechecker,
        &interpret_result.compile_results,
    );
    let extractor = AbiExtractor::new(compile_options.contract_name.clone().unwrap_or_else(|| "contract".to_string()));
    let (state_tree_height, abi) = if compile_options.debug {
        let state_tree_height = extractor
            .compute_state_tree_height(&mut interpret_result.ctx.program)
            .map_err(|e| crate::errors::CliError::Generic(e.to_string()))?;
        (state_tree_height, None)
    } else {
        let abi = extractor
            .extract_contract_abi(
                &mut interpret_result.ctx.program,
                interpret_result
                    .compile_results
                    .iter()
                    .map(|f| (f.name.as_str(), f.method_id, f.is_view_function())),
            )
            .map_err(|e| crate::errors::CliError::Generic(e.to_string()))?;
        (abi.contract.state_tree_height, Some(abi))
    };
    validate_static_state_accesses(state_tree_height, &interpret_result.compile_results)?;

    if compile_options.debug {
        println!("workspace: {:?}", workspace);
        println!("compile_result: {:?}", interpret_result.compile_results);
        println!("state_tree_height: {state_tree_height}");
    } else if let Some(abi) = abi {
        let name = workspace.package.name.to_string();
        let artifact = CompilationArtifact {
            state_tree_height,
            circuit_definitions: interpret_result.compile_results.clone(),
            abi,
        };
        save_build_artifact_to_file(&artifact, &name, &workspace.target_dir)?;
        if cache_fingerprints {
            super::method_cache::warm(&workspace.target_dir, &name, state_tree_height, artifact.circuit_definitions, &artifact.abi)?;
        }
    }

    Ok(CompilationResult {
        state_tree_height,
        circuit_definitions: interpret_result.compile_results,
        function_metadata,
    })
}

/// Compile a resolver-based workspace assembled from in-memory sources.
pub fn compile_source_workspace_full(workspace: &ResolvedSourceWorkspace, compile_options: &CompileOptions) -> Result<CompilationResult> {
    let mut crate_path_graph = psy_common::Graph::new();
    let method_names = resolve_source_workspace_method_names(workspace, compile_options)?;

    let package_entry_path = workspace
        .packages
        .iter()
        .map(|(id, pkg)| {
            (
                id.clone(),
                source_vfs_to_pathbuf(workspace.source_map.path(pkg.entry_file_id).expect("entry file id exists")),
            )
        })
        .collect::<HashMap<_, _>>();

    for package in workspace.packages.values() {
        let package_entry = package_entry_path.get(&package.package_id).expect("entry path exists").clone();
        if !crate_path_graph.contains_node(&package_entry) {
            crate_path_graph.add_node(package_entry.clone());
        }
        for dep_pkg_id in package.dependency_packages.values() {
            if let Some(dep_entry) = package_entry_path.get(dep_pkg_id) {
                crate_path_graph.add_edge(package_entry.clone(), dep_entry.clone());
            }
        }
    }

    let virtual_files = workspace
        .source_map
        .snapshot()
        .into_iter()
        .map(|(_, path, text)| (source_vfs_to_pathbuf(&path), text))
        .collect::<Vec<_>>();

    let mut interpret_result =
        psy_interpreter::interpret_virtual_files(compile_options.contract_name.clone(), method_names, crate_path_graph, virtual_files)?;

    let function_metadata = extract_function_metadata_from_context(
        &mut interpret_result.ctx,
        &mut interpret_result.typechecker,
        &interpret_result.compile_results,
    );
    let state_tree_height = AbiExtractor::new(compile_options.contract_name.clone().unwrap_or_else(|| "contract".to_string()))
        .compute_state_tree_height(&mut interpret_result.ctx.program)
        .map_err(|e| crate::errors::CliError::Generic(e.to_string()))?;
    validate_static_state_accesses(state_tree_height, &interpret_result.compile_results)?;

    Ok(CompilationResult {
        state_tree_height,
        circuit_definitions: interpret_result.compile_results,
        function_metadata,
    })
}

fn validate_static_state_accesses(state_tree_height: u16, circuits: &[DPNFunctionCircuitDefinition]) -> Result<()> {
    let leaf_capacity = if state_tree_height >= u64::BITS as u16 {
        None
    } else {
        Some(1u64 << state_tree_height)
    };

    for circuit in circuits {
        let constants = circuit
            .definitions
            .iter()
            .filter_map(|definition| {
                let value = match definition.op_type {
                    DPNOpType::Constant | DPNOpType::ConstantU32 => definition.inputs.first().copied(),
                    DPNOpType::ConstantTrue => Some(1),
                    DPNOpType::ConstantFalse => Some(0),
                    _ => None,
                }?;
                Some((definition.get_combined_data_type_index(), value))
            })
            .collect::<HashMap<_, _>>();

        for (command_index, command) in circuit.state_commands.iter().enumerate() {
            let constant = |wire: &u64| constants.get(wire).copied();
            let access = match command {
                DPNStateCmd::SetContractStateSlotHash(command) => constant(&command.slot_index).map(|leaf| ("SetContractStateSlotHash", leaf)),
                DPNStateCmd::SetContractStateSlotSingle(command) => {
                    constant(&command.sub_slot_index).map(|felt| ("SetContractStateSlotSingle", felt / 4))
                }
                DPNStateCmd::SetContractStateSlotRange(command) => constant(&command.sub_slot_index).and_then(|start| {
                    let end = start.checked_add(command.value.len().saturating_sub(1) as u64)?;
                    Some(("SetContractStateSlotRange", end / 4))
                }),
                DPNStateCmd::GetSelfUserCurrentContractStateSlotHash(command) => {
                    constant(&command.slot_index).map(|leaf| ("GetSelfUserCurrentContractStateSlotHash", leaf))
                }
                DPNStateCmd::GetSelfUserCurrentContractStateSlotSingle(command) => {
                    constant(&command.sub_slot_index).map(|felt| ("GetSelfUserCurrentContractStateSlotSingle", felt / 4))
                }
                DPNStateCmd::GetSelfUserCurrentContractStateSlotRange(command) => constant(&command.sub_slot_index).and_then(|start| {
                    let end = start.checked_add(u64::from(command.length).saturating_sub(1))?;
                    Some(("GetSelfUserCurrentContractStateSlotRange", end / 4))
                }),
                DPNStateCmd::SetIMTContractStateValue(command) => {
                    static_imt_last_leaf(&constant, &command.base_offset, &command.capacity).map(|leaf| ("SetIMTContractStateValue", leaf))
                }
                DPNStateCmd::GetSelfUserCurrentIMTContractStateValue(command) => {
                    static_imt_last_leaf(&constant, &command.base_offset, &command.capacity)
                        .map(|leaf| ("GetSelfUserCurrentIMTContractStateValue", leaf))
                }
                DPNStateCmd::ContainsSelfUserCurrentIMTContractStateValue(command) => {
                    static_imt_last_leaf(&constant, &command.base_offset, &command.capacity)
                        .map(|leaf| ("ContainsSelfUserCurrentIMTContractStateValue", leaf))
                }
                _ => None,
            };

            if let (Some(capacity), Some((command_name, last_leaf))) = (leaf_capacity, access) {
                if last_leaf >= capacity {
                    return Err(crate::errors::CliError::Generic(format!(
                        "state-tree sanity check failed: method '{}' command #{} ({}) statically accesses leaf {}, \
                         but state_tree_height {} only provides leaves 0..{}",
                        circuit.name,
                        command_index,
                        command_name,
                        last_leaf,
                        state_tree_height,
                        capacity - 1,
                    )));
                }
            }
        }
    }

    Ok(())
}

fn static_imt_last_leaf(constant: &impl Fn(&u64) -> Option<u64>, base_offset_wire: &u64, capacity_wire: &u64) -> Option<u64> {
    let base_offset = constant(base_offset_wire)?;
    let capacity = constant(capacity_wire)?;
    if capacity == 0 {
        return None;
    }
    // Sentinel sits at `base_leaf = ceil(base_offset / 4)` and `capacity` data leaves
    // occupy `base_leaf + 1 ..= base_leaf + capacity` (region `[base_leaf, base_leaf + capacity + 1)`).
    let sentinel_leaf = base_offset.div_ceil(4);
    Some(sentinel_leaf.checked_add(capacity).unwrap_or(u64::MAX))
}

/// Options for the compile command
#[derive(Args, Clone, Debug, Default)]
pub struct CompileOptions {
    #[clap(short, long, default_value = None)]
    pub contract_name: Option<String>,
    #[clap(short, long, num_args = 1..)]
    pub method_names: Option<Vec<String>>,
    #[clap(long, hide = true, default_value = None)]
    pub entry_path: Option<PathBuf>,
    #[clap(long, hide = true, default_value = "false")]
    pub debug: bool,
}

fn source_vfs_to_pathbuf(path: &VfsPath) -> PathBuf {
    match path {
        VfsPath::Real(path) => path.clone(),
        VfsPath::Virtual(path) => PathBuf::from(path),
    }
}

pub(crate) fn resolve_workspace_method_names(workspace: &Workspace, compile_options: &CompileOptions) -> Result<Vec<String>> {
    if let Some(method_names) = &compile_options.method_names {
        if method_names.is_empty() {
            return Err(crate::errors::CliError::Generic(
                "method_names must not be empty when provided".to_string(),
            ));
        }
        return Ok(method_names.clone());
    }

    let mut root_package = workspace.package.clone();
    if let Some(entry_path) = &compile_options.entry_path {
        root_package.entry_path = entry_path.clone();
    }
    let root_path = root_package.entry_canonical_path();
    let root_source = std::fs::read_to_string(&root_path)?;
    let mut method_names = Vec::new();
    if collect_contract_method_names(root_path.clone(), &root_source, &mut method_names)? {
        return Ok(vec!["main".to_string()]);
    }

    let mut queue = VecDeque::from([&root_package]);
    let mut visited = HashSet::new();
    while let Some(package) = queue.pop_front() {
        let path = package.entry_canonical_path();
        if !visited.insert(path.clone()) {
            continue;
        }
        if path != root_path {
            let source = std::fs::read_to_string(&path)?;
            collect_contract_method_names(path, &source, &mut method_names)?;
        }
        for dep in package.dependencies.values() {
            match dep {
                psy_package::Dependency::Remote { package } | psy_package::Dependency::Local { package } => {
                    queue.push_back(package);
                }
            }
        }
    }

    method_names.sort();
    method_names.dedup();
    if method_names.is_empty() {
        return Err(crate::errors::CliError::Generic(
            "Unable to discover contract methods: add #[contract_method], #[contract::write_method], or #[contract::view_method] to at least one function or provide --method-names explicitly"
                .to_string(),
        ));
    }
    Ok(method_names)
}

pub(crate) fn resolve_source_workspace_method_names(workspace: &ResolvedSourceWorkspace, compile_options: &CompileOptions) -> Result<Vec<String>> {
    if let Some(method_names) = &compile_options.method_names {
        if method_names.is_empty() {
            return Err(crate::errors::CliError::Generic(
                "method_names must not be empty when provided".to_string(),
            ));
        }
        return Ok(method_names.clone());
    }

    let entry_files: HashSet<_> = workspace.packages.values().map(|package| package.entry_file_id).collect();
    let mut method_names = Vec::new();
    for (file_id, path, text) in workspace.source_map.snapshot() {
        let path = source_vfs_to_pathbuf(&path);
        if entry_files.contains(&file_id) || path.extension().is_some_and(|extension| extension == "psy") {
            collect_contract_method_names(path, &text, &mut method_names)?;
        }
    }
    method_names.sort();
    method_names.dedup();
    if method_names.is_empty() {
        return Err(crate::errors::CliError::Generic(
            "Unable to discover contract methods: add #[contract_method], #[contract::write_method], or #[contract::view_method] to at least one function or provide --method-names explicitly"
                .to_string(),
        ));
    }
    Ok(method_names)
}

fn collect_contract_method_names(path: PathBuf, source: &str, method_names: &mut Vec<String>) -> Result<bool> {
    let mut program = Program::new();
    let mut context = QExecContext::new();
    let file_id = program.file_resolver.add_file(path.clone(), source);
    let module_name = Identifier::new(program.interner.intern_ident("entry"), Location::new(file_id, 0, 0));
    let module = parse_module_into(
        ParseModuleInput {
            source,
            file_id,
            module_name,
            visibility: Visibility::Public,
        },
        &mut program,
        &mut context,
    )
    .map_err(|error| anyhow::Error::new(error).context(format!("Failed to parse {}", path.display())))?;

    method_names.extend(
        program.defs.iter()
            .filter_map(|definition| definition.as_function())
            .filter(|function| function.attrs.iter().any(|attr| attr.is_contract_api_method()))
            .map(|function| program.interner[function.name.id].to_string()),
    );
    Ok(module.definitions.iter().any(|&definition| {
        program.defs[definition]
            .as_function()
            .is_some_and(|function| program.interner[function.name.id].0 == "main")
    }))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use psy_package::{Package, ResolvedSourceWorkspace, SourceMap, VfsPath, Workspace};
    use psy_vm::dpn::{
        ops::{
            op_types::{DPNBuiltInDataType, DPNIndexedVarDef, DPNOpType},
            state_cmd::data::{
                DPNStateCmd, DPNStateCmdClearEntireTree, DPNStateCmdContainsSelfUserCurrentIMTContractStateValue,
                DPNStateCmdGetSelfUserCurrentContractStateSlotRange, DPNStateCmdGetSelfUserCurrentContractStateSlotSingle,
                DPNStateCmdGetSelfUserCurrentIMTContractStateValue, DPNStateCmdSetContractStateSlotHash,
                DPNStateCmdGetSelfUserCurrentContractStateSlotHash,
                DPNStateCmdSetContractStateSlotRange, DPNStateCmdSetContractStateSlotSingle, DPNStateCmdSetIMTContractStateValue,
            },
        },
        vm::def::DPNFunctionCircuitDefinition,
    };

    use super::{
        resolve_source_workspace_method_names, resolve_workspace_method_names, source_vfs_to_pathbuf, validate_static_state_accesses, CompileCommand, CompileOptions,
    };

    fn constant_def(index: usize, op_type: DPNOpType, value: u64) -> DPNIndexedVarDef {
        DPNIndexedVarDef {
            data_type: DPNBuiltInDataType::Target,
            index,
            op_type,
            inputs: vec![value],
        }
    }

    fn circuit_with(name: &str, defs: Vec<DPNIndexedVarDef>, state_commands: Vec<DPNStateCmd<u64>>) -> DPNFunctionCircuitDefinition {
        DPNFunctionCircuitDefinition {
            name: name.to_string(),
            method_id: 0,
            circuit_inputs: vec![],
            circuit_outputs: vec![],
            state_commands,
            state_command_resolution_indices: vec![],
            assertions: vec![],
            definitions: defs,
            events: vec![],
        }
    }

    #[test]
    fn static_state_validation_accepts_leaves_inside_the_configured_height() {
        // Height 4 gives a capacity of 16 leaves; both commands below stay
        // within it, and the ConstantTrue/ConstantFalse/ConstantU32 arms all
        // feed constant resolution.
        let defs = vec![
            constant_def(0, DPNOpType::Constant, 15),
            constant_def(1, DPNOpType::ConstantTrue, 1),
            constant_def(2, DPNOpType::ConstantFalse, 0),
            constant_def(3, DPNOpType::ConstantU32, 63),
        ];
        let hash_wire = defs[0].get_combined_data_type_index();
        let true_wire = defs[1].get_combined_data_type_index();
        let false_wire = defs[2].get_combined_data_type_index();
        let single_wire = defs[3].get_combined_data_type_index();
        let commands = vec![
            DPNStateCmd::SetContractStateSlotHash(DPNStateCmdSetContractStateSlotHash {
                condition: 0,
                slot_index: hash_wire,
                value: [0, 0, 0, 0],
            }),
            DPNStateCmd::SetContractStateSlotSingle(DPNStateCmdSetContractStateSlotSingle {
                condition: 0,
                sub_slot_index: single_wire,
                value: 0,
            }),
            // Non-state command kinds are ignored entirely.
            DPNStateCmd::ClearEntireTree(DPNStateCmdClearEntireTree { condition: true_wire }),
            DPNStateCmd::ClearEntireTree(DPNStateCmdClearEntireTree { condition: false_wire }),
        ];
        assert!(validate_static_state_accesses(4, &[circuit_with("in_range", defs, commands)]).is_ok());
        assert!(validate_static_state_accesses(4, &[]).is_ok());
    }

    #[test]
    fn static_state_validation_rejects_each_command_kind_accessing_past_the_last_leaf() {
        for (name, defs, command) in [
            ("SetContractStateSlotHash", vec![constant_def(0, DPNOpType::Constant, 16)], {
                let wire = constant_def(0, DPNOpType::Constant, 16).get_combined_data_type_index();
                DPNStateCmd::SetContractStateSlotHash(DPNStateCmdSetContractStateSlotHash {
                    condition: 0,
                    slot_index: wire,
                    value: [0, 0, 0, 0],
                })
            }),
            ("SetContractStateSlotSingle", vec![constant_def(0, DPNOpType::Constant, 64)], {
                let wire = constant_def(0, DPNOpType::Constant, 64).get_combined_data_type_index();
                DPNStateCmd::SetContractStateSlotSingle(DPNStateCmdSetContractStateSlotSingle {
                    condition: 0,
                    sub_slot_index: wire,
                    value: 0,
                })
            }),
            ("SetContractStateSlotRange", vec![constant_def(0, DPNOpType::Constant, 60)], {
                let wire = constant_def(0, DPNOpType::Constant, 60).get_combined_data_type_index();
                DPNStateCmd::SetContractStateSlotRange(DPNStateCmdSetContractStateSlotRange {
                    condition: 0,
                    sub_slot_index: wire,
                    value: vec![0; 5],
                })
            }),
            (
                "GetSelfUserCurrentContractStateSlotHash",
                vec![constant_def(0, DPNOpType::Constant, 16)],
                {
                    let wire = constant_def(0, DPNOpType::Constant, 16).get_combined_data_type_index();
                    DPNStateCmd::GetSelfUserCurrentContractStateSlotHash(DPNStateCmdGetSelfUserCurrentContractStateSlotHash { slot_index: wire })
                },
            ),
            (
                "GetSelfUserCurrentContractStateSlotSingle",
                vec![constant_def(0, DPNOpType::Constant, 64)],
                {
                    let wire = constant_def(0, DPNOpType::Constant, 64).get_combined_data_type_index();
                    DPNStateCmd::GetSelfUserCurrentContractStateSlotSingle(DPNStateCmdGetSelfUserCurrentContractStateSlotSingle {
                        sub_slot_index: wire,
                    })
                },
            ),
            ("GetSelfUserCurrentContractStateSlotRange", vec![constant_def(0, DPNOpType::Constant, 60)], {
                let wire = constant_def(0, DPNOpType::Constant, 60).get_combined_data_type_index();
                DPNStateCmd::GetSelfUserCurrentContractStateSlotRange(DPNStateCmdGetSelfUserCurrentContractStateSlotRange {
                    sub_slot_index: wire,
                    length: 5,
                })
            }),
            ("SetIMTContractStateValue", vec![constant_def(0, DPNOpType::Constant, 60), constant_def(1, DPNOpType::Constant, 1)], {
                let base = constant_def(0, DPNOpType::Constant, 60).get_combined_data_type_index();
                let capacity = constant_def(1, DPNOpType::Constant, 1).get_combined_data_type_index();
                DPNStateCmd::SetIMTContractStateValue(DPNStateCmdSetIMTContractStateValue {
                    condition: 0,
                    base_offset: base,
                    capacity,
                    key: [0, 0, 0, 0],
                    value: [0, 0, 0, 0],
                })
            }),
            (
                "GetSelfUserCurrentIMTContractStateValue",
                vec![constant_def(0, DPNOpType::Constant, 60), constant_def(1, DPNOpType::Constant, 1)],
                {
                    let base = constant_def(0, DPNOpType::Constant, 60).get_combined_data_type_index();
                    let capacity = constant_def(1, DPNOpType::Constant, 1).get_combined_data_type_index();
                    DPNStateCmd::GetSelfUserCurrentIMTContractStateValue(DPNStateCmdGetSelfUserCurrentIMTContractStateValue {
                        base_offset: base,
                        capacity,
                        key: [0, 0, 0, 0],
                    })
                },
            ),
            (
                "ContainsSelfUserCurrentIMTContractStateValue",
                vec![constant_def(0, DPNOpType::Constant, 60), constant_def(1, DPNOpType::Constant, 1)],
                {
                    let base = constant_def(0, DPNOpType::Constant, 60).get_combined_data_type_index();
                    let capacity = constant_def(1, DPNOpType::Constant, 1).get_combined_data_type_index();
                    DPNStateCmd::ContainsSelfUserCurrentIMTContractStateValue(DPNStateCmdContainsSelfUserCurrentIMTContractStateValue {
                        base_offset: base,
                        capacity,
                        key: [0, 0, 0, 0],
                    })
                },
            ),
        ] {
            let circuit = circuit_with(name, defs, vec![command]);
            let error = validate_static_state_accesses(4, &[circuit])
                .expect_err("an access past the last leaf must be rejected");
            let message = error.to_string();
            assert!(message.contains("state-tree sanity check failed"), "{name}: {message}");
            assert!(message.contains(name), "{name}: {message}");
            assert!(message.contains("leaf 16"), "{name}: {message}");
        }
    }

    #[test]
    fn static_state_validation_skips_dynamic_overflowing_and_unbounded_cases() {
        // An IMT command with zero capacity covers no leaf.
        let zero_capacity_defs = vec![constant_def(0, DPNOpType::Constant, 60), constant_def(1, DPNOpType::Constant, 0)];
        let base = zero_capacity_defs[0].get_combined_data_type_index();
        let capacity = zero_capacity_defs[1].get_combined_data_type_index();
        let zero_capacity = circuit_with(
            "zero_capacity",
            zero_capacity_defs,
            vec![DPNStateCmd::SetIMTContractStateValue(DPNStateCmdSetIMTContractStateValue {
                condition: 0,
                base_offset: base,
                capacity,
                key: [0, 0, 0, 0],
                value: [0, 0, 0, 0],
            })],
        );

        // capacity * 4 overflows u64, so the last leaf cannot be computed.
        let huge = u64::MAX / 4 + 1;
        let overflow_defs = vec![constant_def(0, DPNOpType::Constant, huge), constant_def(1, DPNOpType::Constant, huge)];
        let base = overflow_defs[0].get_combined_data_type_index();
        let capacity = overflow_defs[1].get_combined_data_type_index();
        let overflowing = circuit_with(
            "overflowing",
            overflow_defs,
            vec![DPNStateCmd::GetSelfUserCurrentIMTContractStateValue(DPNStateCmdGetSelfUserCurrentIMTContractStateValue {
                base_offset: base,
                capacity,
                key: [0, 0, 0, 0],
            })],
        );

        // A range whose end overflows cannot be checked either.
        let range_overflow_defs = vec![constant_def(0, DPNOpType::Constant, u64::MAX)];
        let start = range_overflow_defs[0].get_combined_data_type_index();
        let range_overflow = circuit_with(
            "range_overflow",
            range_overflow_defs,
            vec![DPNStateCmd::SetContractStateSlotRange(DPNStateCmdSetContractStateSlotRange {
                condition: 0,
                sub_slot_index: start,
                value: vec![0; 2],
            })],
        );

        // Indices computed at runtime (no constant definition) are dynamic.
        let dynamic = circuit_with(
            "dynamic",
            vec![],
            vec![DPNStateCmd::SetContractStateSlotHash(DPNStateCmdSetContractStateSlotHash {
                condition: 0,
                slot_index: 123_456,
                value: [0, 0, 0, 0],
            })],
        );

        assert!(validate_static_state_accesses(4, &[overflowing]).is_err());
        assert!(validate_static_state_accesses(4, &[zero_capacity, range_overflow, dynamic]).is_ok());

        // A height of 64 (or more) leaves has no representable capacity bound,
        // so even a slot constant of u64::MAX is accepted.
        let unbounded_defs = vec![constant_def(0, DPNOpType::Constant, u64::MAX)];
        let slot = unbounded_defs[0].get_combined_data_type_index();
        let unbounded = circuit_with(
            "unbounded",
            unbounded_defs,
            vec![DPNStateCmd::SetContractStateSlotHash(DPNStateCmdSetContractStateSlotHash {
                condition: 0,
                slot_index: slot,
                value: [0, 0, 0, 0],
            })],
        );
        assert!(validate_static_state_accesses(64, &[unbounded]).is_ok());
    }

    #[test]
    fn vfs_paths_map_to_their_pathbuf_forms() {
        let real = std::path::PathBuf::from("/tmp/pkg/src/main.psy");
        assert_eq!(source_vfs_to_pathbuf(&VfsPath::Real(real.clone())), real);
        assert_eq!(
            source_vfs_to_pathbuf(&VfsPath::Virtual("/virtual/src/main.psy".to_string())),
            std::path::PathBuf::from("/virtual/src/main.psy")
        );
    }

    #[test]
    fn explicit_method_names_are_required_to_be_non_empty() {
        let workspace = Workspace {
            package: Package::default(),
            ..Workspace::default()
        };
        let error = resolve_workspace_method_names(
            &workspace,
            &CompileOptions {
                method_names: Some(Vec::new()),
                ..CompileOptions::default()
            },
        )
        .expect_err("an explicitly empty method list must be rejected");
        assert!(error.to_string().contains("must not be empty"));
    }

    #[test]
    fn source_workspace_rejects_an_explicitly_empty_method_list() {
        let workspace = ResolvedSourceWorkspace {
            root_package: psy_package::PackageId::Virtual("root".to_string()),
            packages: Default::default(),
            source_map: SourceMap::new(),
        };
        let error = resolve_source_workspace_method_names(
            &workspace,
            &CompileOptions {
                method_names: Some(Vec::new()),
                ..CompileOptions::default()
            },
        )
        .expect_err("an explicitly empty source-workspace method list must be rejected");
        assert!(error.to_string().contains("must not be empty"));
    }

    fn workspace_with_source(source: &str) -> (Workspace, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("psy-dargo-methods-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let entry = root.join("src/main.psy");
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        fs::write(&entry, source).unwrap();
        let workspace = Workspace {
            root_dir: root.clone(),
            package: Package {
                root_dir: root.clone(),
                entry_path: std::path::PathBuf::from("src/main.psy"),
                ..Package::default()
            },
            ..Workspace::default()
        };
        (workspace, root)
    }

    #[test]
    fn workspace_method_discovery_handles_main_attributes_and_missing_methods() {
        let (workspace, root) = workspace_with_source("fn main() {}\n#[contract_method] fn ignored() {}");
        assert_eq!(resolve_workspace_method_names(&workspace, &CompileOptions::default()).unwrap(), vec!["main"]);
        fs::remove_dir_all(root).unwrap();

        let (workspace, root) = workspace_with_source(
            "// fn main() {}\n// #[contract_method]\nfn helper() {}\n#[contract::view_method] fn zeta() {}\n#[contract::write_method] fn alpha() {}\n#[contract_method] fn zeta() {}",
        );
        assert_eq!(
            resolve_workspace_method_names(&workspace, &CompileOptions::default()).unwrap(),
            vec!["alpha", "zeta"]
        );
        fs::remove_dir_all(root).unwrap();

        let (workspace, root) = workspace_with_source("fn helper() {}");
        let error = resolve_workspace_method_names(&workspace, &CompileOptions::default()).expect_err("missing methods must fail");
        assert!(error.to_string().contains("Unable to discover contract methods"));
        fs::remove_dir_all(root).unwrap();
    }

    /// Materializes `source` as a throwaway binary workspace via a manifest,
    /// mirroring how the CLI resolves a real project directory.
    fn manifest_workspace(source: &str, label: &str) -> (Workspace, std::path::PathBuf) {
        use std::time::{SystemTime, UNIX_EPOCH};

        use psy_package::resolve_workspace_from_toml;

        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_nanos();
        let dir = std::env::temp_dir().join(format!("psy_dargo_compile_{label}_{nanos}"));
        fs::create_dir_all(dir.join("src")).expect("create src");
        fs::write(dir.join("src").join("app.psy"), source).expect("write app.psy");
        fs::write(
            dir.join("Dargo.toml"),
            "[package]\nname = \"compiledemo\"\ntype = \"bin\"\nentry = \"src/app.psy\"\nauthors = [\"\"]\n\n[dependencies]\n",
        )
        .expect("write Dargo.toml");
        let workspace = resolve_workspace_from_toml(&dir.join("Dargo.toml")).expect("resolve workspace");
        (workspace, dir)
    }

    fn reset_std_scope() {
    }

    #[test]
    #[serial_test::serial]
    fn compile_workspace_full_runs_debug_mode_with_explicit_methods() {
        let (workspace, dir) = manifest_workspace("fn main(a: Felt) -> Felt { return a + 1; }", "debug_opts");
        let result = super::compile_workspace_full(
            &workspace,
            &CompileOptions {
                contract_name: None,
                method_names: Some(vec!["main".to_string()]),
                entry_path: None,
                debug: true,
            },
        )
        .expect("compile with debug options must succeed");
        assert_eq!(result.circuit_definitions.len(), 1);
        reset_std_scope();
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    #[serial_test::serial]
    fn compile_command_writes_artifact_and_caches_fingerprints() {
        let (workspace, dir) = manifest_workspace("fn main(a: Felt) -> Felt { return a + 1; }", "run_cmd");
        let artifact_path = workspace.target_dir.join(format!("{}.json", workspace.package.name));

        let cache = workspace.target_dir.join("cache");
        super::run(CompileCommand { compile_options: CompileOptions::default() }, workspace)
            .expect("the compile command must compile the workspace and write the artifact");

        assert_eq!(fs::read_dir(cache).unwrap().count(), 1);
        assert!(artifact_path.is_file(), "non-debug compiles must write the workspace artifact");
        let artifact = fs::read_to_string(&artifact_path).expect("artifact must be readable");
        assert!(artifact.contains("\"main\""), "artifact must embed the compiled method: {artifact}");

        reset_std_scope();
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    #[serial_test::serial]
    fn compile_source_workspace_full_compiles_resolver_packages_with_dependencies() {
        use std::sync::Arc;

        use psy_package::{resolve_source_workspace, MemoryResolver, PackageId, PackageSources, RelativeFilePath};

        let mut resolver = MemoryResolver::default();
        let files = |source: &'static str| {
            let mut map = std::collections::BTreeMap::new();
            map.insert(RelativeFilePath::new("src/main.psy".to_string()), Arc::<str>::from(source));
            map.insert(RelativeFilePath::new("README.md".to_string()), Arc::<str>::from("# Package documentation"));
            map
        };
        resolver.insert_package(
            PackageId::Virtual("root".to_string()),
            PackageSources {
                manifest: Arc::<str>::from("[package]\nname = \"root\"\ntype = \"bin\"\nentry = \"src/main.psy\"\nauthors = [\"\"]\n\n[dependencies]\nutil = \"util\"\n"),
                files: files("// #[contract_method]\nfn helper() {}\n#[contract_method] pub fn selected() -> Felt { return 1; }"),
            },
        );
        resolver.insert_package(
            PackageId::Virtual("util".to_string()),
            PackageSources {
                manifest: Arc::<str>::from("[package]\nname = \"util\"\ntype = \"lib\"\nentry = \"src/main.psy\"\nauthors = [\"\"]\n\n[dependencies]\n"),
                files: files("pub fn helper() -> Felt { return 41; }"),
            },
        );
        resolver.insert_dependency(PackageId::Virtual("root".to_string()), "util", PackageId::Virtual("util".to_string()));
        let source_workspace = resolve_source_workspace(PackageId::Virtual("root".to_string()), &resolver)
            .expect("source workspace must resolve");

        let result = super::compile_source_workspace_full(
            &source_workspace,
            &CompileOptions::default(),
        )
        .expect("in-memory workspace must compile");
        assert_eq!(result.circuit_definitions.len(), 1);
        assert_eq!(result.circuit_definitions[0].name, "selected");
        reset_std_scope();
    }

    #[test]
    fn static_imt_last_leaf_and_height_bounds_match_sentinel_plus_capacity() {
        use psy_vm::dpn::ops::op_types::{encode_indexed_op_id, DPNBuiltInDataType, DPNIndexedVarDef, DPNOpType};
        use psy_vm::dpn::ops::state_cmd::data::DPNStateCmd;

        let make_circuit = |base_offset: u64, capacity: u64| {
            let base_id = encode_indexed_op_id(DPNBuiltInDataType::Target, 0);
            let cap_id = encode_indexed_op_id(DPNBuiltInDataType::Target, 1);
            DPNFunctionCircuitDefinition {
                name: "map_op".to_string(),
                method_id: 1,
                circuit_inputs: Vec::new(),
                circuit_outputs: Vec::new(),
                state_commands: vec![DPNStateCmd::set_imt_contract_state_value(1, base_id, cap_id, [0; 4], [1; 4])],
                state_command_resolution_indices: vec![2],
                assertions: Vec::new(),
                definitions: vec![
                    DPNIndexedVarDef {
                        data_type: DPNBuiltInDataType::Target,
                        index: 0,
                        op_type: DPNOpType::Constant,
                        inputs: vec![base_offset],
                    },
                    DPNIndexedVarDef {
                        data_type: DPNBuiltInDataType::Target,
                        index: 1,
                        op_type: DPNOpType::Constant,
                        inputs: vec![capacity],
                    },
                ],
                events: Vec::new(),
            }
        };

        // C=1, B=0 -> sentinel=0, data=1, needs height >= 1 (2 leaves).
        assert!(super::validate_static_state_accesses(1, &[make_circuit(0, 1)]).is_ok());
        // C=2, B=0 -> sentinel=0, data=1..=2, fails height 1 (2 leaves), passes height 2 (4 leaves).
        assert!(super::validate_static_state_accesses(1, &[make_circuit(0, 2)]).is_err());
        assert!(super::validate_static_state_accesses(2, &[make_circuit(0, 2)]).is_ok());
        // C=4, B=0 -> sentinel=0, data=1..=4, fails height 2 (4 leaves), passes height 3 (8 leaves).
        assert!(super::validate_static_state_accesses(2, &[make_circuit(0, 4)]).is_err());
        assert!(super::validate_static_state_accesses(3, &[make_circuit(0, 4)]).is_ok());
        // C=1024, B=0 -> sentinel=0, data=1..=1024, fails height 10 (1024 leaves), passes height 11 (2048 leaves).
        assert!(super::validate_static_state_accesses(10, &[make_circuit(0, 1024)]).is_err());
        assert!(super::validate_static_state_accesses(11, &[make_circuit(0, 1024)]).is_ok());
        // Non-zero base: base_offset=12 (B=3), C=4 -> last leaf 7, passes height 3 (8 leaves); C=5 -> leaf 8, fails height 3.
        assert!(super::validate_static_state_accesses(3, &[make_circuit(12, 4)]).is_ok());
        assert!(super::validate_static_state_accesses(3, &[make_circuit(12, 5)]).is_err());
        assert!(super::validate_static_state_accesses(4, &[make_circuit(12, 5)]).is_ok());
        // Overflow must be rejected rather than silently skipped.
        assert!(super::validate_static_state_accesses(32, &[make_circuit(u64::MAX, 4)]).is_err());
    }
}
