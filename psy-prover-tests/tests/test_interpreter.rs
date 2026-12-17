use psy_sema::AstVisualizer;
use kvq::memory::simple::KVQSimpleMemoryBackingStore;
use plonky2::field::{goldilocks_field::GoldilocksField, types::Field};
use psy_common::data::qhashout::QHashOut;
use psy_common_circuit::circuits::zk_signature3::manager::SimplePsyZKSignatureManager;
use psy_config::network_constants::GLOBAL_USER_TREE_HEIGHT;
use psy_crypto::signature::zk::wallet::SimplePsyPrivateKey;
use psy_data::{
    config::store_config::{PsyFelt, PsyHasher, C, D},
    qblock::{cmds::register_user::QBCRegisterUser, process::simple::SimpleBlockProcessor},
    qdata::checkpoint::{PsyBlockState, PsyCheckpointLeaf, PsyCheckpointLeafStats},
    qstore::controllers::proving_session::PsyLocalProvingSessionStore,
    traits::qdatastore::qmetadata::{QMetaDataStoreReaderSync, QMetaDataStoreWriterSync},
};
use psy_interpreter::Interpreter;
use psy_prover::session::gen_contract_deploy_and_circuits_for_functions;
use psy_vm::{
    dpn::{
        ops::{exec_context::QExecContext, sym_felt::SymFeltRef},
        vm::compile::PsyCompileResult,
    },
    vm::exec::PsyEvalSessionResult,
};
use serial_test::serial;

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn test_interpreter() {
    psy_common::setup_logging().ok();

    insta::glob!("../../tests", "{struct*.psy,fn_test.psy,fn_chain_call_test.psy}", |path| {
        let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
        let (mut typechecker, mut ctx) = interpreter.typecheck_single(path.into()).unwrap();

        let compile_results = interpreter
            .interpret(
                &mut typechecker,
                &mut ctx,
                None::<String>,
                vec!["main".to_string()],
                |context, (method_name, method_id, outputs)| {
                    PsyCompileResult::compile_exec(method_name, method_id, &context.store, context, &outputs)
                },
            )
            .unwrap();

        let priv_key = QHashOut::rand();
        let wallet = SimplePsyZKSignatureManager::<C, D>::new();
        let priv_key_w = SimplePsyPrivateKey::new(priv_key);
        let pub_key_param = priv_key_w.get_public_key_param::<PsyHasher>();
        let contract_state_tree_height = GLOBAL_USER_TREE_HEIGHT as usize;

        let deployer: u64 = 0;
        let (_circuits, deploy_cmd) =
            gen_contract_deploy_and_circuits_for_functions::<C, D>(deployer, contract_state_tree_height as u8, &compile_results).unwrap();

        let mut lps = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                let store = KVQSimpleMemoryBackingStore::new();
                store.set_block_state(&PsyBlockState::get_genesis_value())?;
                store.set_checkpoint_leaf_data(
                    0,
                    &PsyCheckpointLeaf {
                        global_chain_root: QHashOut::ZERO,
                        stats: PsyCheckpointLeafStats::new_empty(),
                    },
                )?;
                let final_store = SimpleBlockProcessor::prepare_environment_with_real_contract(
                    vec![QBCRegisterUser::new(wallet.get_zksig_circuit_fingerprint(), pub_key_param)],
                    vec![deploy_cmd],
                    store,
                )
                .await?;
                let latest_block_state = final_store.get_latest_block_state().await?;
                let checkpoint_id = PsyFelt::from_canonical_u64(latest_block_state.checkpoint_id);
                let user_id = PsyFelt::from_canonical_u64(5);
                Ok::<_, anyhow::Error>(PsyLocalProvingSessionStore::<_, _, PsyHasher>::new_at(
                    final_store,
                    checkpoint_id,
                    user_id,
                    PsyFelt::ZERO,
                    PsyFelt::ZERO,
                    GLOBAL_USER_TREE_HEIGHT as usize,
                ))
            })
        })
        .unwrap();
        let contract_id = GoldilocksField::from_canonical_u64(2);

        let cfc_input = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                PsyEvalSessionResult::new()
                    .exec_contract_call(&mut lps, contract_id, &compile_results[0], vec![])
                    .await
            })
        })
        .unwrap();

        println!("result_vm: {:?}", cfc_input.outputs);
        println!("result_events: {:?}", cfc_input.events);

        insta::assert_snapshot!("prover_tests__test_interpreter", ctx.debug_scope(psy_sema::ScopeId::root()));
    });
}

fn compile_inline_contract(
    label: &str,
    source: &str,
    methods: &[&str],
) -> Vec<psy_vm::dpn::vm::def::DPNFunctionCircuitDefinition> {
    let path = std::env::temp_dir().join(format!(
        "psy_repro_{label}_{}.psy",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::write(&path, source).unwrap();
    let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
    let (mut typechecker, mut ctx) = interpreter.typecheck_single(path.clone()).unwrap();
    let compiled = interpreter
        .interpret(
            &mut typechecker,
            &mut ctx,
            None::<String>,
            methods.iter().map(|m| (*m).to_string()).collect(),
            |context, (method_name, method_id, outputs)| {
                PsyCompileResult::compile_exec(method_name, method_id, &context.store, context, &outputs)
            },
        )
        .unwrap();
    let _ = std::fs::remove_file(&path);
    compiled
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn regression_533_non_transmute_storage_read_and_external_return_enforce_bool_canonicality() {
    use psy_vm::dpn::{
        eval::executor::{ExecutionContext, InMemoryStateBackend, VmExecutor},
        ops::op_types::DPNOpType,
    };

    // 1) Non-transmute user code reading scalar `bool` and composite `[bool; 2]` from storage,
    //    plus an external `context::invoke_sync::<bool, ...>` return value.
    let storage_contract_src = r#"
use std::prelude::*;

#[contract]
#[derive(Storage)]
pub struct BoolVault {
    pub flag: bool,
    pub flags: [bool; 2],
}

pub fn read_scalar_flag() -> (Felt, bool, bool) {
    let c = BoolVaultRef::new(ContractMetadata::current());
    let b: bool = c.flag.get();
    let mut if_res: Felt = 20;
    if b {
        if_res = 10;
    };
    (if_res, b == true, b == false)
}

pub fn read_array_flags() -> (Felt, bool, bool) {
    let c = BoolVaultRef::new(ContractMetadata::current());
    let arr: [bool; 2] = c.flags.get();
    let b: bool = arr[1];
    let mut if_res: Felt = 20;
    if b {
        if_res = 10;
    };
    (if_res, b == true, b == false)
}

pub fn read_external_bool(target_cid: Felt) -> (Felt, bool, bool) {
    let args: [Felt; 1] = [0];
    let b: bool = invoke_sync::<bool, [Felt; 1]>(target_cid, 0, args);
    let mut if_res: Felt = 20;
    if b {
        if_res = 10;
    };
    (if_res, b == true, b == false)
}
"#;

    let fns = compile_inline_contract(
        "533_non_transmute",
        storage_contract_src,
        &["read_scalar_flag", "read_array_flags", "read_external_bool"],
    );
    let read_scalar = &fns[0];
    let read_array = &fns[1];
    let read_external = &fns[2];

    // All three non-transmute entry points must emit CastBool so Plonky2 asserts `b ∈ {0, 1}`.
    assert!(
        read_scalar.definitions.iter().any(|d| d.op_type == DPNOpType::CastBool),
        "scalar bool storage read must emit CastBool"
    );
    assert!(
        read_array.definitions.iter().any(|d| d.op_type == DPNOpType::CastBool),
        "composite [bool; 2] storage read must emit CastBool"
    );
    assert!(
        read_external.definitions.iter().any(|d| d.op_type == DPNOpType::CastBool),
        "InvokeSync returning bool must emit CastBool"
    );

    const CID: u64 = 2;
    const UID: u64 = 5;
    let make_ctx = || ExecutionContext {
        user_id: UID,
        contract_id: CID,
        caller_contract_id: 0,
        checkpoint_id: 1,
        nonce: 0,
        start_session_user_balance: 0,
        user_public_key_hash: [0; 4],
        session_proof_tree_root: [0; 4],
        transaction_log: Vec::new(),
        transaction_stack_hash: [0; 4],
    };

    let make_backend = |slot0: u64, slot1: u64, slot2: u64| {
        let mut backend = InMemoryStateBackend::new();
        let mut leaf = vec![0u64; 17];
        leaf[9] = 16;
        backend.set_contract_leaf(CID, leaf);
        backend.set_slot(UID, CID, 0, slot0);
        backend.set_slot(UID, CID, 1, slot1);
        backend.set_slot(UID, CID, 2, slot2);
        backend
    };

    // Canonical storage values 0 / 1 succeed cleanly.
    let res0 = VmExecutor::new(make_backend(0, 0, 0)).execute(read_scalar, &make_ctx(), &[]).unwrap();
    assert!(res0.success && res0.outputs == vec![20, 0, 1]);
    let res1 = VmExecutor::new(make_backend(1, 0, 1)).execute(read_array, &make_ctx(), &[]).unwrap();
    assert!(res1.success && res1.outputs == vec![10, 1, 0]);

    // Non-canonical storage value 2 MUST fail in BOTH scalar bool read and composite [bool; 2] read.
    let bad_scalar = VmExecutor::new(make_backend(2, 0, 0)).execute(read_scalar, &make_ctx(), &[]);
    assert!(
        bad_scalar.is_err(),
        "non-canonical scalar bool=2 from storage must be rejected, got {bad_scalar:?}"
    );
    let bad_array = VmExecutor::new(make_backend(0, 0, 2)).execute(read_array, &make_ctx(), &[]);
    assert!(
        bad_array.is_err(),
        "non-canonical composite [bool; 2] element=2 from storage must be rejected, got {bad_array:?}"
    );
}
