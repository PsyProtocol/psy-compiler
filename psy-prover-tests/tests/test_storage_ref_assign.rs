use psy_interpreter::Interpreter;
use psy_vm::{
    dpn::{
        eval::executor::{ExecutionContext, InMemoryStateBackend, StateBackend, VmExecutor},
        ops::{exec_context::QExecContext, sym_felt::SymFeltRef},
        vm::{compile::PsyCompileResult, def::DPNFunctionCircuitDefinition},
    },
};
use serial_test::serial;

fn compile_inline_contract(label: &str, source: &str, methods: &[&str]) -> Vec<DPNFunctionCircuitDefinition> {
    let path = std::env::temp_dir().join(format!(
        "psy_repro_{label}_{}.psy",
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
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
async fn storage_ref_assignment_writes_destination_slot() {
    let pair_src = r#"
#[contract]
#[derive(Storage)]
pub struct Pair {
    pub alice: Felt,
    pub bob: Felt,
}

pub fn copy_then_add() -> (Felt, Felt) {
    let c = PairRef::new(ContractMetadata::current());
    c.alice = c.bob;
    c.alice += 10;
    (c.alice.get(), c.bob.get())
}

pub fn local_ref_then_add() -> (Felt, Felt) {
    let c = PairRef::new(ContractMetadata::current());
    let mut r = c.alice;
    r = c.bob;
    r += 10;
    (c.alice.get(), c.bob.get())
}

pub fn add_ref() -> (Felt, Felt) {
    let c = PairRef::new(ContractMetadata::current());
    c.alice += c.bob;
    (c.alice.get(), c.bob.get())
}

pub fn copy_if(cond: bool) -> (Felt, Felt) {
    let c = PairRef::new(ContractMetadata::current());
    if cond {
        c.alice = c.bob;
    };
    c.alice += 10;
    (c.alice.get(), c.bob.get())
}
"#;

    let array_src = r#"
#[contract]
#[derive(Storage)]
pub struct Arrays {
    pub arr_a: [Felt; 2],
    pub arr_b: [Felt; 2],
}

pub fn copy_then_add() -> (Felt, Felt, Felt, Felt) {
    let c = ArraysRef::new(ContractMetadata::current());
    c.arr_a = c.arr_b;
    c.arr_a.index(0) += 10;
    let a = c.arr_a.get();
    let b = c.arr_b.get();
    (a[0], a[1], b[0], b[1])
}
"#;

    let profile_src = r#"
#[derive(Storage)]
pub struct Profile {
    pub score: Felt,
    pub level: Felt,
}

#[contract]
#[derive(Storage)]
pub struct Players {
    #[ref]
    pub p_a: Profile,
    #[ref]
    pub p_b: Profile,
}

pub fn copy_then_add() -> (Felt, Felt, Felt, Felt) {
    let c = PlayersRef::new(ContractMetadata::current());
    c.p_a = c.p_b;
    c.p_a.score += 10;
    (c.p_a.score.get(), c.p_a.level.get(), c.p_b.score.get(), c.p_b.level.get())
}
"#;

    let wide_src = r#"
#[contract]
#[derive(Storage)]
pub struct Wide {
    pub alice: u64,
    pub bob: u64,
}

pub fn copy_then_add() -> (u64, u64) {
    let c = WideRef::new(ContractMetadata::current());
    c.alice = c.bob;
    c.alice += 10u64;
    (c.alice.get(), c.bob.get())
}
"#;

    let generic_src = r#"
#[contract]
#[derive(Storage)]
pub struct Pair {
    pub alice: Felt,
    pub bob: Felt,
}

fn copy<T: Storage>(a: StorageRef<T>, b: StorageRef<T>) {
    a = b;
}

fn replace<T>(a: T, b: T) -> T {
    let mut r = a;
    r = b;
    r
}

pub fn copy_refs() -> (Felt, Felt) {
    let c = PairRef::new(ContractMetadata::current());
    copy(c.alice, c.bob);
    (c.alice.get(), c.bob.get())
}

pub fn replace_felt() -> Felt {
    replace(5, 9)
}

pub fn replace_ref() -> (Felt, Felt, Felt) {
    let c = PairRef::new(ContractMetadata::current());
    let r = replace(c.alice, c.bob);
    r += 10;
    (c.alice.get(), c.bob.get(), r.offset)
}
"#;

    let indexed_src = r#"
#[contract]
#[derive(Storage)]
pub struct Arrays {
    pub arr_a: [Felt; 2],
    pub arr_b: [Felt; 2],
}

pub fn copy_index() -> (Felt, Felt) {
    let c = ArraysRef::new(ContractMetadata::current());
    c.arr_a.index(0) = c.arr_b.index(1);
    c.arr_a.index(0) += 10;
    (c.arr_a.index(0).get(), c.arr_b.index(1).get())
}
"#;

    let foreign_src = r#"
#[contract]
#[derive(Storage)]
pub struct Pair {
    pub alice: Felt,
    pub bob: Felt,
}

pub fn copy_from_foreign(foreign_id: Felt, foreign_user: Felt) -> (Felt, Felt) {
    let c = PairRef::new(ContractMetadata::current());
    let foreign = PairRef::new(ContractMetadata::new(foreign_id, foreign_user));
    c.alice = foreign.bob;
    c.alice += 10;
    (c.alice.get(), foreign.bob.get())
}
"#;

    let pair = compile_inline_contract("storage_pair", pair_src, &["copy_then_add", "local_ref_then_add", "add_ref", "copy_if"]);
    let arrays = compile_inline_contract("storage_arrays", array_src, &["copy_then_add"]);
    let players = compile_inline_contract("storage_players", profile_src, &["copy_then_add"]);
    let wide = compile_inline_contract("storage_wide", wide_src, &["copy_then_add"]);
    let generic = compile_inline_contract("storage_generic", generic_src, &["copy_refs", "replace_felt", "replace_ref"]);
    let indexed = compile_inline_contract("storage_indexed", indexed_src, &["copy_index"]);
    let foreign = compile_inline_contract("storage_foreign", foreign_src, &["copy_from_foreign"]);

    const UID: u64 = 5;
    const CID: u64 = 2;
    let ctx = ExecutionContext {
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
    let seed = |slots: &[(u64, u64)]| {
        let mut backend = InMemoryStateBackend::new();
        let mut leaf = vec![0u64; 17];
        leaf[9] = 16;
        backend.set_contract_leaf(CID, leaf);
        for (slot, value) in slots {
            backend.set_slot(UID, CID, *slot, *value);
        }
        backend
    };
    let run = |def: &DPNFunctionCircuitDefinition, slots: &[(u64, u64)], inputs: &[u64]| {
        let mut exec = VmExecutor::new(seed(slots));
        let res = exec.execute(def, &ctx, inputs).unwrap();
        assert!(res.success, "{:?}", res.failure);
        let backend = exec.apply_writes_to_state();
        (res.outputs, backend)
    };

    let (outs, backend) = run(&pair[0], &[(0, 5), (1, 42)], &[]);
    assert_eq!(outs, vec![52, 42]);
    assert_eq!(backend.get_contract_slot(UID, CID, 0).unwrap(), 52);
    assert_eq!(backend.get_contract_slot(UID, CID, 1).unwrap(), 42);

    let (outs, backend) = run(&pair[1], &[(0, 5), (1, 42)], &[]);
    assert_eq!(outs, vec![52, 42]);
    assert_eq!(backend.get_contract_slot(UID, CID, 0).unwrap(), 52);
    assert_eq!(backend.get_contract_slot(UID, CID, 1).unwrap(), 42);

    let (outs, backend) = run(&pair[2], &[(0, 5), (1, 42)], &[]);
    assert_eq!(outs, vec![47, 42]);
    assert_eq!(backend.get_contract_slot(UID, CID, 0).unwrap(), 47);
    assert_eq!(backend.get_contract_slot(UID, CID, 1).unwrap(), 42);

    let (outs, backend) = run(&pair[3], &[(0, 5), (1, 42)], &[1]);
    assert_eq!(outs, vec![52, 42]);
    assert_eq!(backend.get_contract_slot(UID, CID, 0).unwrap(), 52);
    assert_eq!(backend.get_contract_slot(UID, CID, 1).unwrap(), 42);

    let (outs, backend) = run(&pair[3], &[(0, 5), (1, 42)], &[0]);
    assert_eq!(outs, vec![15, 42]);
    assert_eq!(backend.get_contract_slot(UID, CID, 0).unwrap(), 15);
    assert_eq!(backend.get_contract_slot(UID, CID, 1).unwrap(), 42);

    // arr_a is slots 0..1, arr_b is slots 2..3.
    let (outs, backend) = run(&arrays[0], &[(0, 1), (1, 2), (2, 7), (3, 8)], &[]);
    assert_eq!(outs, vec![17, 8, 7, 8]);
    assert_eq!(backend.get_contract_slot(UID, CID, 0).unwrap(), 17);
    assert_eq!(backend.get_contract_slot(UID, CID, 1).unwrap(), 8);
    assert_eq!(backend.get_contract_slot(UID, CID, 2).unwrap(), 7);
    assert_eq!(backend.get_contract_slot(UID, CID, 3).unwrap(), 8);

    // p_a is score/level at 0/1, p_b at 2/3.
    let (outs, backend) = run(&players[0], &[(0, 1), (1, 2), (2, 30), (3, 4)], &[]);
    assert_eq!(outs, vec![40, 4, 30, 4]);
    assert_eq!(backend.get_contract_slot(UID, CID, 0).unwrap(), 40);
    assert_eq!(backend.get_contract_slot(UID, CID, 1).unwrap(), 4);
    assert_eq!(backend.get_contract_slot(UID, CID, 2).unwrap(), 30);
    assert_eq!(backend.get_contract_slot(UID, CID, 3).unwrap(), 4);

    // u64 occupies two limbs: alice at 0..1, bob at 2..3. 0x1_0000_002a + 10.
    let (outs, backend) = run(&wide[0], &[(2, 42), (3, 1)], &[]);
    assert_eq!(outs, vec![52, 1, 42, 1]);
    assert_eq!(backend.get_contract_slot(UID, CID, 0).unwrap(), 52);
    assert_eq!(backend.get_contract_slot(UID, CID, 1).unwrap(), 1);
    assert_eq!(backend.get_contract_slot(UID, CID, 2).unwrap(), 42);
    assert_eq!(backend.get_contract_slot(UID, CID, 3).unwrap(), 1);

    let (outs, backend) = run(&generic[0], &[(0, 5), (1, 42)], &[]);
    assert_eq!(outs, vec![42, 42]);
    assert_eq!(backend.get_contract_slot(UID, CID, 0).unwrap(), 42);
    assert_eq!(backend.get_contract_slot(UID, CID, 1).unwrap(), 42);

    let (outs, _) = run(&generic[1], &[], &[]);
    assert_eq!(outs, vec![9]);

    let (outs, backend) = run(&generic[2], &[(0, 5), (1, 42)], &[]);
    assert_eq!(outs, vec![52, 42, 0]);
    assert_eq!(backend.get_contract_slot(UID, CID, 0).unwrap(), 52);
    assert_eq!(backend.get_contract_slot(UID, CID, 1).unwrap(), 42);

    // arr_b[1] is slot 3.
    let (outs, backend) = run(&indexed[0], &[(0, 1), (1, 2), (2, 7), (3, 8)], &[]);
    assert_eq!(outs, vec![18, 8]);
    assert_eq!(backend.get_contract_slot(UID, CID, 0).unwrap(), 18);
    assert_eq!(backend.get_contract_slot(UID, CID, 3).unwrap(), 8);

    const FOREIGN: u64 = 3;
    let mut backend = seed(&[(0, 5)]);
    let mut foreign_leaf = vec![0u64; 17];
    foreign_leaf[9] = 16;
    backend.set_contract_leaf(FOREIGN, foreign_leaf);
    backend.set_slot(UID, FOREIGN, 1, 42);
    let mut exec = VmExecutor::new(backend);
    let copied = exec.execute(&foreign[0], &ctx, &[FOREIGN, UID]).unwrap();
    assert!(copied.success, "{:?}", copied.failure);
    let backend = exec.apply_writes_to_state();
    assert_eq!(copied.outputs, vec![52, 42]);
    assert_eq!(backend.get_contract_slot(UID, CID, 0).unwrap(), 52);
    assert_eq!(backend.get_contract_slot(UID, FOREIGN, 1).unwrap(), 42);
}
