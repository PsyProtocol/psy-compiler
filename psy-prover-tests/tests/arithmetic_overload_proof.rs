use std::time::{SystemTime, UNIX_EPOCH};

use kvq::memory::simple::KVQSimpleMemoryBackingStore;
use plonky2::field::{
    goldilocks_field::GoldilocksField,
    types::{Field, PrimeField64},
};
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
        eval::executor::{ExecutionContext, InMemoryStateBackend, StateBackend, VmExecutor},
        ops::{exec_context::QExecContext, sym_felt::SymFeltRef},
        vm::{compile::PsyCompileResult, def::DPNFunctionCircuitDefinition},
    },
    vm::exec::PsyEvalSessionResult,
};
use serial_test::serial;

fn compile_inline_contract(
    label: &str,
    source: &str,
    methods: &[&str],
) -> Vec<DPNFunctionCircuitDefinition> {
    let path = std::env::temp_dir().join(format!(
        "psy_proof_{label}_{}.psy",
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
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

async fn deploy_and_prove_contract_calls(
    compile_results: &[DPNFunctionCircuitDefinition],
    calls: &[(usize, Vec<u64>)],
) -> Vec<(Vec<u64>, Vec<u64>)> {
    let priv_key = QHashOut::rand();
    let wallet = SimplePsyZKSignatureManager::<C, D>::new();
    let priv_key_w = SimplePsyPrivateKey::new(priv_key);
    let pub_key_param = priv_key_w.get_public_key_param::<PsyHasher>();
    let contract_state_tree_height = GLOBAL_USER_TREE_HEIGHT as usize;

    let deployer: u64 = 0;
    let (circuits, deploy_cmd) =
        gen_contract_deploy_and_circuits_for_functions::<C, D>(deployer, contract_state_tree_height as u8, compile_results)
            .unwrap();

    let store = KVQSimpleMemoryBackingStore::new();
    store.set_block_state(&PsyBlockState::get_genesis_value()).unwrap();
    store
        .set_checkpoint_leaf_data(
            0,
            &PsyCheckpointLeaf {
                global_chain_root: QHashOut::ZERO,
                stats: PsyCheckpointLeafStats::new_empty(),
            },
        )
        .unwrap();
    let final_store = SimpleBlockProcessor::prepare_environment_with_real_contract(
        vec![QBCRegisterUser::new(wallet.get_zksig_circuit_fingerprint(), pub_key_param)],
        vec![deploy_cmd],
        store,
    )
    .await
    .unwrap();
    let latest_block_state = final_store.get_latest_block_state().await.unwrap();
    let checkpoint_id = PsyFelt::from_canonical_u64(latest_block_state.checkpoint_id);
    let user_id = PsyFelt::from_canonical_u64(5);
    let mut lps = PsyLocalProvingSessionStore::<_, _, PsyHasher>::new_at(
        final_store,
        checkpoint_id,
        user_id,
        PsyFelt::ZERO,
        PsyFelt::ZERO,
        GLOBAL_USER_TREE_HEIGHT as usize,
    );
    let contract_id = GoldilocksField::from_canonical_u64(2);

    let mut call_results = Vec::with_capacity(calls.len());
    for (idx, params) in calls {
        let def = &compile_results[*idx];
        let circuit = &circuits[*idx];
        let field_params: Vec<GoldilocksField> = params.iter().map(|v| GoldilocksField::from_canonical_u64(*v)).collect();
        let cfc_input = PsyEvalSessionResult::new()
            .exec_contract_call(&mut lps, contract_id, def, field_params)
            .await
            .unwrap();
        let proof = circuit.prove_base(&cfc_input).expect("Plonky2 DPN proof generation failed");
        circuit
            .minifier_chain
            .verify(proof.clone())
            .expect("Plonky2 DPN proof verification failed");
        let vm_outputs: Vec<u64> = cfc_input.outputs.iter().map(|v| v.to_canonical_u64()).collect();
        let public_inputs: Vec<u64> = proof.public_inputs.iter().map(|v| v.to_canonical_u64()).collect();
        println!(
            "verified Plonky2 DPN proof method={} degree_bits={} gates={} vm_outputs={:?}",
            def.name,
            circuit.circuit_data.common.degree_bits(),
            circuit.circuit_data.common.gates.len(),
            vm_outputs
        );
        call_results.push((vm_outputs, public_inputs));
    }
    call_results
}

#[tokio::test(flavor = "multi_thread")]
#[serial]
async fn dpn_proof_custom_overloaded_struct_and_storage_ref_arithmetic() {
    let source = r#"
#[derive(Storage)]
pub struct Vec2 {
    pub x: u64,
    pub y: u64,
}

impl Add<Vec2> for Vec2 {
    pub type Output = Vec2;
    pub fn add(self: Self, rhs: Vec2) -> Self::Output {
        return Vec2 { x: self.x + rhs.x, y: self.y + rhs.y };
    }
}

impl Sub<Vec2> for Vec2 {
    pub type Output = Vec2;
    pub fn sub(self: Self, rhs: Vec2) -> Self::Output {
        return Vec2 { x: self.x - rhs.x, y: self.y - rhs.y };
    }
}

impl Mul<Vec2> for Vec2 {
    pub type Output = Vec2;
    pub fn mul(self: Self, rhs: Vec2) -> Self::Output {
        return Vec2 { x: self.x * rhs.x, y: self.y * rhs.y };
    }
}

impl Div<Vec2> for Vec2 {
    pub type Output = Vec2;
    pub fn div(self: Self, rhs: Vec2) -> Self::Output {
        return Vec2 { x: self.x / rhs.x, y: self.y / rhs.y };
    }
}

fn generic_sum<T: Add<T>>(a: T, b: T) -> T::Output {
    return a + b;
}

#[contract]
#[derive(Storage)]
pub struct ArithmeticVault {
    pub x: u64,
    pub y: u64,
    pub v1: Vec2,
    pub v2: Vec2,
}

pub fn seed_state() -> (u64, u64) {
    let c = ArithmeticVaultRef::new(ContractMetadata::current());
    c.x = 20u64;
    c.y = 4u64;
    c.v1 = Vec2 { x: 10u64, y: 12u64 };
    c.v2 = Vec2 { x: 2u64, y: 3u64 };
    return (c.x.get(), c.y.get());
}

pub fn eval_custom_and_storage_ops(sx: u64, sy: u64) -> (u64, u64, u64, u64) {
    let c = ArithmeticVaultRef::new(ContractMetadata::current());
    let arg = Vec2 { x: sx, y: sy };
    // Pure custom struct + - * / and generic add:
    let custom = (c.v1 + arg) * c.v2 - c.v1 / c.v2;
    let gen = generic_sum::<Vec2>(custom, Vec2 { x: 1u64, y: 2u64 });
    // Native StorageRef<u64> + StorageRef<u64> + literal inference:
    let prim = (c.x + c.y) + 6;
    // StorageRef struct writeback via overloaded +:
    c.v1 = c.v1 + c.v2;
    c.x = prim;
    return (gen.x, gen.y, c.x.get(), c.v1.get().x);
}
"#;

    let compile_results = compile_inline_contract(
        "dpn_arith_overload",
        source,
        &["seed_state", "eval_custom_and_storage_ops"],
    );

    // 1. Real Plonky2 contract deployment + base circuit proving & verification for both calls:
    // After seed_state: x=20, y=4, v1=(10,12), v2=(2,3).
    // With sx=5, sy=4:
    // custom = ((10,12)+(5,4))*(2,3) - (10,12)/(2,3) = (15*2 - 5, 16*3 - 4) = (25, 44).
    // gen = (25, 44) + (1, 2) = (26, 46).
    // prim = (20 + 4) + 6 = 30.
    // c.v1 updated = (10,12) + (2,3) = (12, 15).
    // Returned (u64 each = 2 limbs): (26, 46, 30, 12).
    let proven = deploy_and_prove_contract_calls(&compile_results, &[(0, vec![]), (1, vec![5, 0, 4, 0])]).await;
    assert_eq!(proven[0].0, vec![20, 0, 4, 0]);
    assert_eq!(proven[1].0, vec![26, 0, 46, 0, 30, 0, 12, 0]);

    // 2. Also verify persisted VM storage slots with VmExecutor + InMemoryStateBackend:
    const UID: u64 = 5;
    const CID: u64 = 2;
    let exec_ctx = ExecutionContext {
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
    let mut backend = InMemoryStateBackend::new();
    let mut leaf = vec![0u64; 17];
    leaf[9] = 16;
    backend.set_contract_leaf(CID, leaf);

    let mut exec0 = VmExecutor::new(backend);
    let r0 = exec0.execute(&compile_results[0], &exec_ctx, &[]).unwrap();
    assert!(r0.success, "{:?}", r0.failure);
    let mut exec1 = VmExecutor::new(exec0.apply_writes_to_state());
    let r1 = exec1.execute(&compile_results[1], &exec_ctx, &[5, 0, 4, 0]).unwrap();
    assert!(r1.success, "{:?}", r1.failure);
    assert_eq!(r1.outputs, vec![26, 0, 46, 0, 30, 0, 12, 0]);
    let final_backend = exec1.apply_writes_to_state();
    // Slot 0 = x = 30; Slot 4 = v1.x = 12, Slot 6 = v1.y = 15
    assert_eq!(final_backend.get_contract_slot(UID, CID, 0).unwrap(), 30);
    assert_eq!(final_backend.get_contract_slot(UID, CID, 4).unwrap(), 12);
    assert_eq!(final_backend.get_contract_slot(UID, CID, 6).unwrap(), 15);
}
