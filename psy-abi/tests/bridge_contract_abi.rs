use std::{collections::HashMap, path::PathBuf};

use psy_abi::{Abi, AbiExtractor, AbiMethod, AbiParam, PrimitiveTypeName, StateMutability, TypeRef};
use psy_common::Graph;
use psy_interpreter::interpret;
use psy_package::{resolve_workspace_from_toml, Dependency, Package};
use serial_test::serial;

fn compiler_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("psy-abi is inside compiler workspace")
        .to_path_buf()
}

fn add_package(graph: &mut Graph<PathBuf>, package: &Package) {
    let entry = package.entry_canonical_path();
    if graph.contains_node(&entry) {
        return;
    }
    graph.add_node(entry.clone());
    for dependency in package.dependencies.values() {
        let dependency = match dependency {
            Dependency::Local { package } | Dependency::Remote { package } => package,
        };
        let dependency_entry = dependency.entry_canonical_path();
        graph.add_edge(entry.clone(), dependency_entry);
        add_package(graph, dependency);
    }
}

fn compile_abi(package: &str, contract_name: &str, methods: &[&str]) -> (Abi, HashMap<String, (u32, bool)>) {
    let manifest = compiler_root()
        .join("psy-precompiles")
        .join(package)
        .join("Dargo.toml");
    let workspace = resolve_workspace_from_toml(&manifest).expect("resolve Dargo workspace");
    let mut graph = Graph::new();
    add_package(&mut graph, &workspace.package);

    let mut result = interpret(
        Some(contract_name.to_string()),
        methods.iter().map(|name| (*name).to_string()).collect(),
        graph,
    )
    .expect("compile bridge-critical methods");
    let metadata = result
        .compile_results
        .iter()
        .map(|function| {
            (
                function.name.clone(),
                (function.method_id, function.is_view_function()),
            )
        })
        .collect::<HashMap<_, _>>();
    let extractor = AbiExtractor::new(contract_name.to_string());
    let state_tree_height = extractor
        .compute_state_tree_height(&mut result.ctx.program)
        .expect("compute state tree height");
    let abi = extractor
        .extract_abi(&mut result.ctx.program, state_tree_height, &metadata)
        .expect("extract canonical ABI");
    (abi, metadata)
}

fn method<'a>(abi: &'a Abi, name: &str) -> &'a AbiMethod {
    abi.contract
        .methods
        .iter()
        .find(|method| method.name == name)
        .unwrap_or_else(|| panic!("missing ABI method {name}"))
}

fn primitive(name: PrimitiveTypeName) -> TypeRef {
    TypeRef::Primitive { name }
}

fn array(item: TypeRef, length: u64, item_felt_size: usize) -> TypeRef {
    TypeRef::Array {
        item: Box::new(item),
        length,
        item_felt_size,
    }
}

fn param(name: &str, ty: TypeRef, felt_size: usize) -> AbiParam {
    AbiParam {
        name: name.to_string(),
        ty,
        felt_size,
    }
}

fn assert_method_contract(
    abi: &Abi,
    metadata: &HashMap<String, (u32, bool)>,
    name: &str,
    mutability: StateMutability,
    inputs: Vec<AbiParam>,
    outputs: Vec<AbiParam>,
) {
    let actual = method(abi, name);
    assert_eq!(actual.state_mutability, mutability, "{name} mutability");
    assert_eq!(actual.inputs, inputs, "{name} input ABI");
    assert_eq!(actual.outputs, outputs, "{name} output ABI");
    assert_eq!(
        actual.input_felt_count,
        actual.inputs.iter().map(|input| input.felt_size).sum::<usize>(),
        "{name} input felt count",
    );
    assert_eq!(
        actual.output_felt_count,
        actual.outputs.iter().map(|output| output.felt_size).sum::<usize>(),
        "{name} output felt count",
    );

    let &(compiled_id, compiled_is_view) = metadata
        .get(name)
        .unwrap_or_else(|| panic!("missing compiled method {name}"));
    assert_eq!(actual.method_id, compiled_id, "{name} method ID drifted between compile result and ABI");
    assert_eq!(
        actual.state_mutability.is_view(),
        compiled_is_view,
        "{name} mutability drifted between compile result and ABI",
    );
}

#[test]
#[serial]
fn claim_deposit_canonical_abi_preserves_bridge_identity_and_proof_shape() {
    let (abi, metadata) = compile_abi("token", "PsyTokenContract", &["claim_deposit"]);
    assert_eq!(abi.schema_version, "2.0.0");
    assert_eq!(abi.contract.name, "PsyTokenContract");

    assert_method_contract(
        &abi,
        &metadata,
        "claim_deposit",
        StateMutability::External,
        vec![
            param("nullifier_hash", primitive(PrimitiveTypeName::Hash), 4),
            param("shield_address", primitive(PrimitiveTypeName::Hash), 4),
            param("token_address", primitive(PrimitiveTypeName::U256), 8),
            param("amount", primitive(PrimitiveTypeName::U256), 8),
            param("source_chain_index", primitive(PrimitiveTypeName::Felt), 1),
            param("deposit_root", primitive(PrimitiveTypeName::U256), 8),
            param("note_commitment", primitive(PrimitiveTypeName::Hash), 4),
            param("deposit_index", primitive(PrimitiveTypeName::Felt), 1),
            param("deposit_checkpoint_id", primitive(PrimitiveTypeName::Felt), 1),
            param("r0", primitive(PrimitiveTypeName::Felt), 1),
            param("r1", primitive(PrimitiveTypeName::Felt), 1),
            param("proof", TypeRef::Struct { name: "ShieldClaimProof".to_string() }, 65),
        ],
        vec![],
    );

    let proof = abi
        .types
        .iter()
        .find(|ty| ty.name == "ShieldClaimProof")
        .expect("ShieldClaimProof type entry");
    assert_eq!(proof.felt_size, 65);
    assert_eq!(proof.fields.len(), 2);
    assert_eq!(proof.fields[0].name, "siblings");
    assert_eq!(
        proof.fields[0].ty,
        array(primitive(PrimitiveTypeName::Hash), 16, 4),
    );
    assert_eq!(proof.fields[0].offset_within_parent, 0);
    assert_eq!(proof.fields[0].felt_size, 64);
    assert_eq!(proof.fields[1].name, "index");
    assert_eq!(proof.fields[1].ty, primitive(PrimitiveTypeName::Felt));
    assert_eq!(proof.fields[1].offset_within_parent, 64);
    assert_eq!(proof.fields[1].felt_size, 1);
}

#[test]
#[serial]
fn append_withdrawal_canonical_abi_preserves_live_slot_field_order() {
    let (abi, metadata) = compile_abi(
        "withdrawal_tree",
        "PsyWithdrawalTreeContract",
        &["append_withdrawal", "get_root", "get_chain_root"],
    );

    assert_method_contract(
        &abi,
        &metadata,
        "append_withdrawal",
        StateMutability::External,
        vec![
            param("sender_user_id", primitive(PrimitiveTypeName::Felt), 1),
            param("token_contract_id", primitive(PrimitiveTypeName::Felt), 1),
            param("destination_chain_index", primitive(PrimitiveTypeName::Felt), 1),
            param("token_address", primitive(PrimitiveTypeName::U256), 8),
            param("amount", primitive(PrimitiveTypeName::U256), 8),
            param("recipient", primitive(PrimitiveTypeName::U256), 8),
            param("nonce", primitive(PrimitiveTypeName::U256), 8),
        ],
        vec![],
    );
    assert_method_contract(
        &abi,
        &metadata,
        "get_root",
        StateMutability::View,
        vec![],
        vec![param("return", primitive(PrimitiveTypeName::U256), 8)],
    );
    assert_method_contract(
        &abi,
        &metadata,
        "get_chain_root",
        StateMutability::View,
        vec![param(
            "destination_chain_index",
            primitive(PrimitiveTypeName::Felt),
            1,
        )],
        vec![param("return", primitive(PrimitiveTypeName::U256), 8)],
    );
}

#[test]
#[serial]
fn deposit_tree_canonical_abi_classifies_reads_and_mutations_without_name_heuristics() {
    let methods = [
        "set_chain_root",
        "get_root",
        "get_chain_root",
        "append_leaf",
        "batch_append_deposits_2",
        "batch_append_deposits_5",
        "append_deposit",
        "is_known_root",
    ];
    let (abi, metadata) = compile_abi("deposit_tree", "PsyDepositTreeContract", &methods);

    let wire_u256 = || primitive(PrimitiveTypeName::U256);
    assert_method_contract(
        &abi,
        &metadata,
        "set_chain_root",
        StateMutability::External,
        vec![
            param("chain_index", primitive(PrimitiveTypeName::Felt), 1),
            param("total_count", primitive(PrimitiveTypeName::Felt), 1),
            param("new_chain_root", wire_u256(), 8),
        ],
        vec![],
    );
    assert_method_contract(
        &abi,
        &metadata,
        "get_root",
        StateMutability::View,
        vec![],
        vec![param("return", wire_u256(), 8)],
    );
    assert_method_contract(
        &abi,
        &metadata,
        "get_chain_root",
        StateMutability::View,
        vec![param("chain_index", primitive(PrimitiveTypeName::Felt), 1)],
        vec![param("return", wire_u256(), 8)],
    );
    assert_method_contract(
        &abi,
        &metadata,
        "append_leaf",
        StateMutability::External,
        vec![param("leaf", wire_u256(), 8)],
        vec![],
    );
    assert_method_contract(
        &abi,
        &metadata,
        "batch_append_deposits_2",
        StateMutability::External,
        vec![
            param("chain_index", primitive(PrimitiveTypeName::Felt), 1),
            param("count", primitive(PrimitiveTypeName::Felt), 1),
            param("leaf_data", array(wire_u256(), 2, 8), 16),
        ],
        vec![],
    );
    assert_method_contract(
        &abi,
        &metadata,
        "batch_append_deposits_5",
        StateMutability::External,
        vec![
            param("chain_index", primitive(PrimitiveTypeName::Felt), 1),
            param("count", primitive(PrimitiveTypeName::Felt), 1),
            param("leaf_data", array(wire_u256(), 5, 8), 40),
        ],
        vec![],
    );
    assert_method_contract(
        &abi,
        &metadata,
        "append_deposit",
        StateMutability::External,
        vec![
            param("chain_index", primitive(PrimitiveTypeName::Felt), 1),
            param("leaf", wire_u256(), 8),
        ],
        vec![],
    );
    assert_method_contract(
        &abi,
        &metadata,
        "is_known_root",
        StateMutability::View,
        vec![
            param("chain_index", primitive(PrimitiveTypeName::Felt), 1),
            param("root", wire_u256(), 8),
        ],
        vec![param("return", primitive(PrimitiveTypeName::Felt), 1)],
    );
}

/// A named literal capacity must survive into the compiler artifact. Sema
/// does not rewrite the source AST the extractor reads, so the name has to
/// resolve here. Capacity 4 occupies the sentinel plus four leaves: 20 felts.
#[test]
#[serial]
fn named_literal_map_capacity_is_emitted_in_the_compiler_artifact() {
    let output = psy_interpreter::compile(
        r#"
        const CAPACITY: u32 = 4u32;

        #[contract]
        #[derive(Storage)]
        pub struct Named {
            pub cells: Map<Felt, Felt, CAPACITY>,
        }

        #[contract::view_method]
        pub fn peek() -> Felt {
            let c = NamedRef::new(ContractMetadata::current());
            return c.cells.offset;
        }
        "#,
    )
    .expect("compile named capacity");

    let artifact = output.to_compilation_artifact();
    let cells = artifact
        .abi
        .contract
        .state
        .iter()
        .find(|field| field.name == "cells")
        .expect("cells state field");
    match &cells.ty {
        TypeRef::Map { capacity, .. } => assert_eq!(*capacity, 4),
        other => panic!("cells is not a map: {other:?}"),
    }
    assert_eq!(cells.felt_size, 20);
}

#[test]
#[serial]
fn abi_offsets_match_compiled_circuit_slots_for_primitives_composites_and_maps() {
    use psy_vm::dpn::eval::executor::{ExecutionContext, InMemoryStateBackend, StateBackend, VmExecutor};

    let output = psy_interpreter::compile(
        r#"
        mod caps {
            pub const CAP: u32 = 8u32;
        }

        use caps::CAP;

        #[derive(Storage)]
        pub struct Inner {
            pub small: u64,
            pub wide: u128,
        }

        #[derive(Storage)]
        pub struct Outer {
            pub flag: Felt,
            pub inner: Inner,
        }

        #[contract]
        #[derive(Storage)]
        pub struct ParityContract {
            pub prefix: Felt,
            pub amount64: u64,
            pub amount128: u128,
            pub amount256: u256,
            pub nested: Outer,
            pub arr: [u64; 3],
            pub balances: Map<Felt, Felt, CAP>,
            pub tail: Felt,
        }

        #[contract::view_method]
        pub fn field_offsets() -> [Felt; 8] {
            let c = ParityContractRef::new(ContractMetadata::current());
            return [
                c.prefix.offset,
                c.amount64.offset,
                c.amount128.offset,
                c.amount256.offset,
                c.nested.offset,
                c.arr.offset,
                c.balances.offset,
                c.tail.offset,
            ];
        }

        #[contract::view_method]
        pub fn pair_echo(pair: (Felt, u64)) -> (Felt, u64) {
            return pair;
        }

        #[contract::write_method]
        pub fn write_sentinels() {
            let c = ParityContractRef::new(ContractMetadata::current());
            c.prefix = 11;
            c.amount64 = 22u64;
            c.tail = 99;
        }
        "#,
    )
    .expect("compile parity contract");

    let artifact = output.to_compilation_artifact();
    let state = &artifact.abi.contract.state;
    let layout = &artifact.abi.contract.state_layout;
    assert_eq!(state.len(), 8);
    assert_eq!(layout.field_count, 8);

    let offsets_circuit = output
        .circuit_definitions
        .iter()
        .find(|def| def.name == "field_offsets")
        .expect("field_offsets circuit");
    let pair_circuit = output
        .circuit_definitions
        .iter()
        .find(|def| def.name == "pair_echo")
        .expect("pair_echo circuit");
    let pair_abi = method(&artifact.abi, "pair_echo");
    assert_eq!(pair_abi.input_felt_count, 3);
    assert_eq!(pair_abi.output_felt_count, 3);
    assert_eq!(pair_abi.input_felt_count, pair_circuit.circuit_inputs.len());
    assert_eq!(pair_abi.output_felt_count, pair_circuit.circuit_outputs.len());
    assert!(matches!(
        &pair_abi.inputs[0].ty,
        TypeRef::Tuple { elements } if elements.len() == 2
    ));
    let write_circuit = output
        .circuit_definitions
        .iter()
        .find(|def| def.name == "write_sentinels")
        .expect("write_sentinels circuit");
    let ctx = ExecutionContext {
        user_id: 1,
        contract_id: 7,
        caller_contract_id: 0,
        checkpoint_id: 1,
        nonce: 0,
        start_session_user_balance: 0,
        user_public_key_hash: [0; 4],
        session_proof_tree_root: [0; 4],
        transaction_log: vec![],
        transaction_stack_hash: [0; 4],
    };

    let mut reader = VmExecutor::new(InMemoryStateBackend::new());
    let offset_res = reader.execute(offsets_circuit, &ctx, &[]).expect("execute field_offsets");
    assert!(offset_res.success, "field_offsets failed: {:?}", offset_res.failure);
    let abi_offsets: Vec<u64> = state.iter().map(|field| field.offset as u64).collect();
    assert_eq!(offset_res.outputs, abi_offsets);
    for (abi_field, layout_field) in state.iter().zip(&layout.fields) {
        assert_eq!(
            abi_field.offset as u64,
            layout_field.start_slot + layout_field.payload_offset,
            "layout drift on {}",
            abi_field.name
        );
    }

    assert_eq!(state[1].felt_size, 2);
    assert_eq!(state[2].felt_size, 4);
    assert_eq!(state[3].felt_size, 8);
    assert_eq!(state[4].felt_size, 7);
    assert_eq!(state[5].felt_size, 6);
    assert!(matches!(state[6].ty, TypeRef::Map { capacity: 8, .. }));
    assert_eq!(state[6].felt_size, 36);
    assert_eq!(state[6].offset % 4, 0);
    assert_eq!(state[7].offset, state[6].offset + 36);

    let outer = artifact.abi.types.iter().find(|ty| ty.name == "Outer").expect("Outer type");
    assert_eq!(outer.fields[0].offset_within_parent, 0);
    assert_eq!(outer.fields[1].offset_within_parent, 1);
    assert_eq!(outer.fields[1].felt_size, 6);

    let mut backend = InMemoryStateBackend::new();
    let mut writer = VmExecutor::new(backend.clone());
    let write_res = writer.execute(write_circuit, &ctx, &[]).expect("execute write_sentinels");
    assert!(write_res.success, "write_sentinels failed: {:?}", write_res.failure);
    backend.apply_overlay(writer.write_overlay());
    assert_eq!(backend.get_contract_slot(1, 7, state[0].offset as u64).unwrap(), 11);
    assert_eq!(backend.get_contract_slot(1, 7, state[1].offset as u64).unwrap(), 22);
    assert_eq!(backend.get_contract_slot(1, 7, state[1].offset as u64 + 1).unwrap(), 0);
    assert_eq!(backend.get_contract_slot(1, 7, state[7].offset as u64).unwrap(), 99);
}

#[test]
#[serial]
fn cross_module_structs_with_same_name_stay_distinct_in_abi() {
    let output = psy_interpreter::compile(
        r#"
        mod left {
            #[derive(Storage)]
            pub struct Entry {
                pub x: Felt,
            }
        }

        mod right {
            #[derive(Storage)]
            pub struct Entry {
                pub a: u64,
                pub b: u64,
            }
        }

        #[contract]
        #[derive(Storage)]
        pub struct PairContract {
            pub l: left::Entry,
            pub r: right::Entry,
        }

        #[contract::view_method]
        pub fn right_offset() -> Felt {
            let c = PairContractRef::new(ContractMetadata::current());
            return c.r.offset;
        }
        "#,
    )
    .expect("compile colliding structs");

    let artifact = output.to_compilation_artifact();
    let state = &artifact.abi.contract.state;
    assert_eq!(state.len(), 2);
    assert_eq!(state[0].felt_size, 1);
    assert_eq!(state[1].offset, 1);
    assert_eq!(state[1].felt_size, 4);
    let left_name = match &state[0].ty {
        TypeRef::Struct { name } => name.clone(),
        other => panic!("expected struct for l, got {other:?}"),
    };
    let right_name = match &state[1].ty {
        TypeRef::Struct { name } => name.clone(),
        other => panic!("expected struct for r, got {other:?}"),
    };
    assert_ne!(left_name, right_name);
    let left_ty = artifact.abi.types.iter().find(|ty| ty.name == left_name).expect("left type");
    let right_ty = artifact.abi.types.iter().find(|ty| ty.name == right_name).expect("right type");
    assert_eq!(left_ty.felt_size, 1);
    assert_eq!(right_ty.felt_size, 4);
}

#[test]
#[serial]
fn top_level_map_and_map_bearing_struct_align_consistently_across_abi_and_vm() {
    use psy_ast::{AttrNode, ConstValue, DefinitionNode, Identifier, Location, StructField, StructNode, UncheckedType, Visibility};
    use psy_vm::dpn::eval::executor::{ExecutionContext, InMemoryStateBackend, VmExecutor};

    let output = psy_interpreter::compile(
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct TopLevelMapContract {
            pub prefix: Felt,
            pub balances: Map<Felt, Felt, 4u32>,
            pub tail: Felt,
        }

        #[contract::view_method]
        pub fn field_offsets() -> [Felt; 3] {
            let c = TopLevelMapContractRef::new(ContractMetadata::current());
            return [c.prefix.offset, c.balances.offset, c.tail.offset];
        }
        "#,
    )
    .expect("compile top level map contract");

    let artifact = output.to_compilation_artifact();
    let abi = &artifact.abi;
    abi.contract.state_layout.validate().expect("state layout validates standalone");
    abi.validate_layout_update_from(abi).expect("self layout update validates");

    let state = &abi.contract.state;
    assert_eq!(state[0].offset, 0);
    assert_eq!(state[1].offset, 4);
    assert_eq!(state[1].felt_size, 20);
    assert_eq!(state[2].offset, 24);
    assert_eq!(abi.contract.state_layout.fields[1].payload_offset, 3);

    let offsets_circuit = output
        .circuit_definitions
        .iter()
        .find(|def| def.name == "field_offsets")
        .expect("field_offsets circuit");
    let ctx = ExecutionContext {
        user_id: 1,
        contract_id: 9,
        caller_contract_id: 0,
        checkpoint_id: 1,
        nonce: 0,
        start_session_user_balance: 0,
        user_public_key_hash: [0; 4],
        session_proof_tree_root: [0; 4],
        transaction_log: vec![],
        transaction_stack_hash: [0; 4],
    };
    let mut reader = VmExecutor::new(InMemoryStateBackend::new());
    let res = reader.execute(offsets_circuit, &ctx, &[]).expect("execute field_offsets");
    assert!(res.success, "field_offsets failed: {:?}", res.failure);
    assert_eq!(res.outputs, vec![0, 4, 24]);

    let mut program = psy_ast::Program::<u32>::new();
    let loc = Location::default();
    let felt_id = program.interner.intern_ident("Felt");
    let map_id = program.interner.intern_ident("Map");
    let bucket_id = program.interner.intern_ident("Bucket");
    let contract_id = program.interner.intern_ident("CompositeMapContract");
    let contract_attr_id = program.interner.intern_ident("contract");
    let prefix_id = program.interner.intern_ident("prefix");
    let bucket_field_id = program.interner.intern_ident("bucket");
    let balances_id = program.interner.intern_ident("balances");
    let tail_id = program.interner.intern_ident("tail");
    let mk_field = |id, ty| {
        (
            Identifier::new(id, loc),
            StructField {
                ty,
                attrs: vec![],
                visibility: Visibility::Public,
                comments: vec![],
                location: loc,
            },
        )
    };
    let map_ty = UncheckedType::Generic(
        Identifier::new(map_id, loc),
        vec![
            UncheckedType::Basic(Identifier::new(felt_id, loc)),
            UncheckedType::Basic(Identifier::new(felt_id, loc)),
            UncheckedType::Const(ConstValue::U32(4), loc),
        ],
        loc,
    );
    program.defs.alloc_item(DefinitionNode::Struct(StructNode {
        name: Identifier::new(bucket_id, loc),
        generic_parameters: vec![],
        fields: [mk_field(balances_id, map_ty)].into_iter().collect(),
        attrs: vec![],
        visibility: Visibility::Public,
        comments: vec![],
        location: loc,
        is_generated: false,
    }));
    program.defs.alloc_item(DefinitionNode::Struct(StructNode {
        name: Identifier::new(contract_id, loc),
        generic_parameters: vec![],
        fields: [
            mk_field(prefix_id, UncheckedType::Basic(Identifier::new(felt_id, loc))),
            mk_field(bucket_field_id, UncheckedType::Basic(Identifier::new(bucket_id, loc))),
            mk_field(tail_id, UncheckedType::Basic(Identifier::new(felt_id, loc))),
        ]
        .into_iter()
        .collect(),
        attrs: vec![AttrNode {
            path: vec![],
            name: Identifier::new(contract_attr_id, loc),
            properties: vec![],
            location: loc,
        }],
        visibility: Visibility::Public,
        comments: vec![],
        location: loc,
        is_generated: false,
    }));

    let extractor = AbiExtractor::new("CompositeMapContract".into());
    let composite_abi = extractor
        .extract_contract_abi(&mut program, Vec::<(&str, u32, bool)>::new())
        .expect("extract composite map ABI");
    composite_abi.contract.state_layout.validate().expect("composite layout validates standalone");
    composite_abi.validate_layout_update_from(&composite_abi).expect("composite self update validates");
    assert_eq!(composite_abi.contract.state[0].offset, 0);
    assert_eq!(composite_abi.contract.state[1].offset, 4);
    assert_eq!(composite_abi.contract.state[1].felt_size, 20);
    assert_eq!(composite_abi.contract.state[2].offset, 24);
    assert_eq!(composite_abi.contract.state_layout.fields[1].payload_offset, 3);

    let mut bad_abi = composite_abi.clone();
    bad_abi.contract.state_layout.fields[1].payload_offset = 0;
    bad_abi.contract.state_layout.fields[1].slot_count = 20;
    bad_abi.contract.state_layout.fields[2].start_slot = 21;
    bad_abi.contract.state_layout.slot_count = 22;
    assert!(bad_abi.contract.state_layout.validate().is_err());
    assert!(bad_abi.validate_layout_update_from(&composite_abi).is_err());
}
