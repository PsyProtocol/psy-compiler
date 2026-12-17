use std::{
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use plonky2::field::{
    goldilocks_field::GoldilocksField as F,
    types::{Field, PrimeField64},
};
use psy_ast::BinaryOperator;
use psy_common::Graph;
use psy_interpreter::{interpret_virtual_files, Interpreter};
use psy_sema::{CheckedDefinitionNode, CheckedExprNode};
use psy_vm::dpn::{
    eval::executor::{ExecutionContext, InMemoryStateBackend, StateBackend, VmExecutor},
    ops::{exec_context::QExecContext, sym_felt::SymFeltRef},
    vm::{compile::PsyCompileResult, def::DPNFunctionCircuitDefinition, exec::SimpleDPNExecutor},
};
use serial_test::serial;

fn unique_temp_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    std::env::temp_dir().join(format!("psy_arith_{label}_{nanos}.psy"))
}

fn compile_virtual(source: &str, methods: &[&str]) -> anyhow::Result<Vec<DPNFunctionCircuitDefinition>> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/arith_virtual.psy");
    let mut graph = Graph::new();
    graph.add_node(path.clone());
    let compilation = interpret_virtual_files(
        None,
        methods.iter().map(|m| (*m).to_string()).collect(),
        graph,
        vec![(path, Arc::from(source))],
    )?;
    Ok(compilation.compile_results)
}

fn typecheck_temp_file(
    label: &str,
    source: &str,
) -> anyhow::Result<(
    PathBuf,
    psy_sema::TypeChecker<SymFeltRef, QExecContext>,
    psy_sema::TypeCheckerVisitorContext<SymFeltRef, QExecContext>,
)> {
    let path = unique_temp_path(label);
    std::fs::write(&path, source).unwrap();
    let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
    let res = interpreter.typecheck_single(path.clone());
    match res {
        Ok((tc, ctx)) => Ok((path, tc, ctx)),
        Err(err) => {
            let _ = std::fs::remove_file(&path);
            Err(err)
        }
    }
}

fn eval_pure_outputs(def: &DPNFunctionCircuitDefinition, inputs: &[u64]) -> Vec<u64> {
    let mut exec = SimpleDPNExecutor::<F>::new();
    exec.inputs = inputs.iter().map(|v| F::from_canonical_u64(*v)).collect();
    for definition in &def.definitions {
        exec.process_var_def(definition);
    }
    for assertion in &def.assertions {
        assert_eq!(
            exec.resolve_target(assertion.left),
            exec.resolve_target(assertion.right),
            "DPN assertion failed in {}",
            def.name
        );
    }
    exec.resolve_targets(&def.circuit_outputs)
        .into_iter()
        .map(|v| v.to_canonical_u64())
        .collect()
}

fn eval_pure_ok(source: &str, inputs: &[u64]) -> Vec<u64> {
    let defs = compile_virtual(source, &["main"]).expect("expected compilation to succeed");
    assert_eq!(defs.len(), 1);
    eval_pure_outputs(&defs[0], inputs)
}

fn execute_contract(
    label: &str,
    source: &str,
    methods: &[&str],
    slots: &[(u64, u64)],
    inputs: &[u64],
) -> (Vec<u64>, InMemoryStateBackend) {
    let path = unique_temp_path(label);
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

    const UID: u64 = 5;
    const CID: u64 = 2;
    let mut backend = InMemoryStateBackend::new();
    let mut leaf = vec![0u64; 17];
    leaf[9] = 16;
    backend.set_contract_leaf(CID, leaf);
    for &(slot, value) in slots {
        backend.set_slot(UID, CID, slot, value);
    }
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
    let mut exec = VmExecutor::new(backend);
    let res = exec.execute(&compiled[0], &exec_ctx, inputs).unwrap();
    assert!(res.success, "contract execution failed: {:?}", res.failure);
    let final_backend = exec.apply_writes_to_state();
    (res.outputs, final_backend)
}

fn expect_typecheck_err_contains(label: &str, source: &str, expected_substrings: &[&str]) {
    let err = typecheck_temp_file(label, source).err().unwrap_or_else(|| {
        panic!("[{label}] expected compilation failure, but succeeded");
    });
    let msg = format!("{err:?}").to_lowercase();
    assert!(
        expected_substrings.iter().any(|s| msg.contains(&s.to_lowercase())),
        "[{label}] expected one of {expected_substrings:?}, got:\n{err:?}"
    );
}

#[test]
#[serial]
fn custom_struct_operators_precedence_heterogeneous_and_non_self_output() {
    let src = r#"
pub struct Vec2 {
    pub x: Felt,
    pub y: Felt,
}

pub struct ScaledVec {
    pub sx: Felt,
    pub sy: Felt,
    pub scale: Felt,
}

impl Add<Vec2> for Vec2 {
    pub type Output = Vec2;
    pub fn add(self: Self, rhs: Vec2) -> Self::Output {
        return Vec2 { x: self.x + rhs.x, y: self.y + rhs.y };
    }
}

impl Sub<Vec2> for Vec2 {
    pub type Output = Felt;
    pub fn sub(self: Self, rhs: Vec2) -> Self::Output {
        return (self.x - rhs.x) + (self.y - rhs.y);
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

impl Add<Felt> for Vec2 {
    pub type Output = ScaledVec;
    pub fn add(self: Self, rhs: Felt) -> Self::Output {
        return ScaledVec { sx: self.x + rhs, sy: self.y + rhs, scale: rhs };
    }
}

fn main() -> (Felt, Felt, Felt, Felt, Felt) {
    let a = Vec2 { x: 10, y: 20 };
    let b = Vec2 { x: 2, y: 4 };
    let c = Vec2 { x: 3, y: 2 };
    let d = Vec2 { x: 12, y: 16 };
    let e = Vec2 { x: 4, y: 2 };
    // Precedence: (a + b) * c - d / e
    // (a + b) = (12, 24), * c = (36, 48), d / e = (3, 8), sub -> Felt((36-3)+(48-8)) = 73
    let expr = (a + b) * c - d / e;
    // Standard operator precedence without parentheses around mul/div:
    // b + c * e = (2 + 3*4, 4 + 2*2) = (14, 8)
    let prec = b + c * e;
    // Heterogeneous `impl Add<Felt> for Vec2` producing non-Self `ScaledVec`:
    let scaled = b + 5;
    return (expr, prec.x, prec.y, scaled.sx, scaled.scale);
}
"#;
    assert_eq!(eval_pure_ok(src, &[]), vec![73, 14, 8, 7, 5]);
}

#[test]
#[serial]
fn custom_heterogeneous_u64_unsuffixed_literal_and_missing_impl_rejection() {
    let hetero_u64 = r#"
pub struct BoxU64 {
    pub val: u64,
}

impl Add<u64> for BoxU64 {
    pub type Output = u64;
    pub fn add(self: Self, rhs: u64) -> Self::Output {
        return self.val + rhs;
    }
}

impl Add<BoxU64> for u64 {
    pub type Output = u64;
    pub fn add(self: Self, rhs: BoxU64) -> Self::Output {
        return self + rhs.val;
    }
}

fn main() -> (u64, u64) {
    let b = BoxU64 { val: 40u64 };
    return (b + 2, 10 + b);
}
"#;
    assert_eq!(eval_pure_ok(hetero_u64, &[]), vec![42, 0, 50, 0]);

    // Missing `Sub` on BoxU64 rejects cleanly with UnresolvedMember
    expect_typecheck_err_contains(
        "missing_sub",
        r#"
pub struct OnlyAdd { pub x: Felt }
impl Add<OnlyAdd> for OnlyAdd {
    pub type Output = OnlyAdd;
    pub fn add(self: Self, rhs: OnlyAdd) -> Self::Output { return self; }
}
fn main() -> OnlyAdd {
    let a = OnlyAdd { x: 1 };
    let b = OnlyAdd { x: 2 };
    return a - b;
}
"#,
        &["UnresolvedMember", "unresolved"],
    );

    // Ambiguous heterogeneous integer literal fallback (both Add<u64> and Add<u128>) rejects cleanly
    expect_typecheck_err_contains(
        "ambiguous_lit",
        r#"
pub struct Dual { pub x: u64 }
impl Add<u64> for Dual {
    pub type Output = u64;
    pub fn add(self: Self, rhs: u64) -> Self::Output { return self.x + rhs; }
}
impl Add<u128> for Dual {
    pub type Output = u128;
    pub fn add(self: Self, rhs: u128) -> Self::Output { return rhs; }
}
fn main() -> Felt {
    let d = Dual { x: 1u64 };
    let _ambig = d + 5;
    return 0;
}
"#,
        &["Ambiguous", "ambiguous"],
    );
}

#[test]
#[serial]
fn native_numerics_const_fold_split_bits_and_short_circuit_preserved() {
    let src = r#"
const X_FELT: Felt = 1 + 2 * 3;
const X_U64: u64 = 10u64 + 20u64 - 5u64;

fn main(cond: bool, y: Felt) -> (Felt, u32, u64, u128, u256, bool) {
    let f = (10 + 5) * 2 / 3 - X_FELT; // 10 - 7 = 3
    let u32v = (10u32 + 5u32) * 2u32 / 3u32 - 4u32; // 6u32
    let u64v = X_U64 + 17; // 42u64
    let u128v = 100u128 - 42u128; // 58u128
    let u256v = (3u256 + 4u256) * 6u256 / 2u256; // 21u256
    let parts = split_bits(15, 32 + 32);
    assert_eq(parts[0], 1, "split_bits bit 0");
    assert_eq(parts[3], 1, "split_bits bit 3");
    assert_eq(parts[4], 0, "split_bits bit 4");
    // Short-circuit must NOT execute `10 / y` when `cond == false` and `y == 0`
    let sc = cond && (10 / y == 1);
    return (f, u32v, u64v, u128v, u256v, sc);
}
"#;
    assert_eq!(
        eval_pure_ok(src, &[0, 0]),
        vec![
            3, // Felt
            6, // u32
            42, 0, // u64
            58, 0, 0, 0, // u128
            21, 0, 0, 0, 0, 0, 0, 0, // u256
            0, // bool short-circuit false
        ]
    );

    // Overflow & division-by-zero checks still caught on native const/runtime ops
    expect_typecheck_err_contains(
        "native_u32_overflow",
        "const C: u32 = 0xffffffffu32 + 1u32;\nfn main() -> u32 { C }",
        &["overflow", "Overflow"],
    );
    expect_typecheck_err_contains(
        "native_u32_div_zero",
        "const C: u32 = 1u32 / 0u32;\nfn main() -> u32 { C }",
        &["zero", "DivisionByZero"],
    );
}

#[test]
#[serial]
fn literal_inference_and_u32_bool_mismatch_preserved() {
    let src = r#"
#[contract]
#[derive(Storage)]
pub struct Counters {
    pub x64: u64,
    pub x256: u256,
}

fn pure_literals() -> (u64, u128, u256, u256) {
    let a: u64 = 10u64;
    let b = a + 5;
    let c = 5 + b;
    let d: u128 = 7u128 + 3;
    let e: u256 = 0u256 + 11;
    let f: u256 = 1 + 2;
    return (c, d, e, f);
}

pub fn contract_storage_literals() -> (u64, u64, u256, u256) {
    let st = CountersRef::new(ContractMetadata::current());
    let l1 = st.x64 + 1;
    let l2 = 2 + st.x64;
    let w1 = st.x256 + 3;
    let w2 = 4 + st.x256;
    return (l1, l2, w1, w2);
}
"#;
    let (outs, _) = execute_contract(
        "storage_literals",
        src,
        &["contract_storage_literals"],
        &[(0, 40), (2, 100)],
        &[],
    );
    assert_eq!(
        outs,
        vec![
            41, 0, // l1 = 40 + 1 (u64)
            42, 0, // l2 = 2 + 40 (u64)
            103, 0, 0, 0, 0, 0, 0, 0, // w1 = 100 + 3 (u256)
            104, 0, 0, 0, 0, 0, 0, 0, // w2 = 4 + 100 (u256)
        ]
    );
    let pure_src = r#"
fn main() -> (u64, u128, u256, u256) {
    let a: u64 = 10u64;
    let b = a + 5;
    let c = 5 + b;
    let d: u128 = 7u128 + 3;
    let e: u256 = 0u256 + 11;
    let f: u256 = 1 + 2;
    return (c, d, e, f);
}
"#;
    assert_eq!(
        eval_pure_ok(pure_src, &[]),
        vec![20, 0, 10, 0, 0, 0, 11, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0]
    );

    // Native u32 accepts range-checked bare integer literals on the RHS
    let u32_rhs_ops_src = r#"
fn main() -> (u32, u32, u32, u32) {
    let x: u32 = 8u32;
    return (x + 2, x - 2, x * 2, x / 2);
}
"#;
    assert_eq!(eval_pure_ok(u32_rhs_ops_src, &[]), vec![10, 6, 16, 4]);

    let u32_max_rhs_src = r#"
fn main() -> (u32, u32) {
    let zero: u32 = 0u32;
    let max_val: u32 = 4294967295u32;
    return (zero + 4294967295, max_val - 4294967295);
}
"#;
    assert_eq!(eval_pure_ok(u32_max_rhs_src, &[]), vec![u32::MAX as u64, 0]);

    let u32_storage_rhs_src = r#"
#[contract]
#[derive(Storage)]
pub struct C32Ops { pub x: u32 }
pub fn main() -> (u32, u32, u32, u32) {
    let c = C32OpsRef::new(ContractMetadata::current());
    return (c.x + 2, c.x - 2, c.x * 2, c.x / 2);
}
"#;
    let (u32_storage_outs, _) = execute_contract(
        "u32_storage_rhs",
        u32_storage_rhs_src,
        &["main"],
        &[(0, 8)],
        &[],
    );
    assert_eq!(u32_storage_outs, vec![10, 6, 16, 4]);

    expect_typecheck_err_contains(
        "u32_rhs_overflow_literal_rejected",
        "fn main() -> u32 { let x: u32 = 0u32; x + 4294967296 }",
        &["TypeMismatch", "mismatch"],
    );
    expect_typecheck_err_contains(
        "u32_strict_lhs",
        "fn main() -> u32 { let x: u32 = 1u32; 2 + x }",
        &["TypeMismatch", "mismatch"],
    );
    expect_typecheck_err_contains(
        "u32_storage_strict",
        r#"
#[contract]
#[derive(Storage)]
pub struct C32 { pub x: u32 }
pub fn main() -> u32 { let c = C32Ref::new(ContractMetadata::current()); 1 + c.x }
"#,
        &["TypeMismatch", "mismatch"],
    );
    expect_typecheck_err_contains(
        "u32_plus_felt_rejected",
        "fn main() -> u32 { let x: u32 = 1u32; let f: Felt = 2; x + f }",
        &["TypeMismatch", "mismatch"],
    );
    expect_typecheck_err_contains(
        "u32_plus_u64_rejected",
        "fn main() -> u32 { let x: u32 = 1u32; let y: u64 = 2u64; x + y }",
        &["TypeMismatch", "mismatch"],
    );
    expect_typecheck_err_contains(
        "custom_struct_self_add_bare_literal_rejected",
        r#"
pub struct Wrap32 { pub v: u32 }
impl Add<Wrap32> for Wrap32 {
    pub type Output = Wrap32;
    pub fn add(self: Self, rhs: Wrap32) -> Self::Output { return Wrap32 { v: self.v + rhs.v }; }
}
fn main() -> Wrap32 {
    let w = Wrap32 { v: 1u32 };
    return w + 2;
}
"#,
        &["TypeMismatch", "UnresolvedMember", "mismatch", "unresolved"],
    );
    // Custom struct with `impl Add<u32>` works with explicit `2u32`, NOT bare `2`
    let box_u32_explicit = r#"
pub struct BoxU32 { pub v: u32 }
impl Add<u32> for BoxU32 {
    pub type Output = u32;
    pub fn add(self: Self, rhs: u32) -> Self::Output { return self.v + rhs; }
}
fn main() -> u32 {
    let b = BoxU32 { v: 1u32 };
    return b + 2u32;
}
"#;
    assert_eq!(eval_pure_ok(box_u32_explicit, &[]), vec![3]);
    expect_typecheck_err_contains(
        "custom_struct_u32_impl_bare_literal_not_coerced",
        r#"
pub struct BoxU32 { pub v: u32 }
impl Add<u32> for BoxU32 {
    pub type Output = u32;
    pub fn add(self: Self, rhs: u32) -> Self::Output { return self.v + rhs; }
}
fn main() -> u32 {
    let b = BoxU32 { v: 1u32 };
    return b + 2;
}
"#,
        &["TypeMismatch", "UnresolvedMember", "mismatch", "unresolved"],
    );
    expect_typecheck_err_contains(
        "bool_add_mismatch",
        "fn main() -> Felt { let a: bool = true; let b: Felt = a + 1; b }",
        &["TypeMismatch", "mismatch"],
    );
}

#[test]
#[serial]
fn storage_ref_primitives_structs_arrays_nested_and_map_rejection() {
    let src = r#"
#[derive(Storage)]
pub struct Point {
    pub x: u64,
    pub y: u64,
}

impl Add<Point> for Point {
    pub type Output = Point;
    pub fn add(self: Self, rhs: Point) -> Self::Output {
        return Point { x: self.x + rhs.x, y: self.y + rhs.y };
    }
}

#[contract]
#[derive(Storage)]
pub struct BoxState {
    pub a: u64,
    pub b: u64,
    pub p1: Point,
    pub p2: Point,
    pub arr: [u64; 2],
}

pub fn test_ops() -> (u64, u64, u64, u64, u64, u64, u64) {
    let c = BoxStateRef::new(ContractMetadata::current());
    let sum_prim = c.a + c.b;
    let diff_prim = c.a - c.b;
    let prod_prim = c.a * c.b;
    let quot_prim = c.a / c.b;
    let p_sum = c.p1 + c.p2;
    let arr_sum = c.arr[0] + c.arr[1];
    // Writeback & += preserved (#723)
    c.a += c.b;
    return (sum_prim, diff_prim, prod_prim, quot_prim, p_sum.x, p_sum.y, arr_sum);
}
"#;
    // Field layout in BoxState:
    // slot 0..2: a (u64), slot 2..4: b (u64), slot 4..8: p1 (x,y), slot 8..12: p2 (x,y), slot 12..16: arr[0..2]
    let (outs, final_backend) = execute_contract(
        "storage_ref_ops",
        src,
        &["test_ops"],
        &[
            (0, 20), // a = 20u64
            (2, 4),  // b = 4u64
            (4, 10), // p1.x = 10
            (6, 11), // p1.y = 11
            (8, 30), // p2.x = 30
            (10, 5), // p2.y = 5
            (12, 7), // arr[0] = 7
            (14, 8), // arr[1] = 8
        ],
        &[],
    );
    assert_eq!(
        outs,
        vec![
            24, 0, // sum_prim
            16, 0, // diff_prim
            80, 0, // prod_prim
            5, 0, // quot_prim
            40, 0, // p_sum.x
            16, 0, // p_sum.y
            15, 0, // arr_sum
        ]
    );
    assert_eq!(final_backend.get_contract_slot(5, 2, 0).unwrap(), 24);

    // Keyed MapRef MUST be rejected (get takes 2 arguments)
    expect_typecheck_err_contains(
        "map_ref_arith_rejected",
        r#"
#[contract]
#[derive(Storage)]
pub struct WithMap {
    pub m: Map<Felt, Felt, 4u32>,
}
pub fn main() -> Felt {
    let c = WithMapRef::new(ContractMetadata::current());
    c.m + 1;
    return 0;
}
"#,
        &["TypeMismatch", "UnresolvedMember"],
    );
}

#[test]
#[serial]
fn generics_and_explicit_trait_calls_compile_without_recursion_or_extra_calls() {
    let src = r#"
pub struct Vec2 {
    pub x: Felt,
    pub y: Felt,
}

impl Add<Vec2> for Vec2 {
    pub type Output = Vec2;
    pub fn add(self: Self, rhs: Vec2) -> Self::Output {
        return Vec2 { x: self.x + rhs.x, y: self.y + rhs.y };
    }
}

impl Mul<Vec2> for Vec2 {
    pub type Output = Vec2;
    pub fn mul(self: Self, rhs: Vec2) -> Self::Output {
        return Vec2 { x: self.x * rhs.x, y: self.y * rhs.y };
    }
}

fn sum<T: Add<T>>(a: T, b: T) -> T::Output {
    return a + b;
}

fn sum_via_let<T: Add<T> + Mul<T>>(a: T, b: T) -> <T as Add<T>>::Output {
    let s = a + b;
    return s;
}

fn add_const_generic<N: Felt>() -> Felt {
    return N + 1;
}

fn main() -> (Felt, u256, Felt, Felt, Felt, u64, Felt) {
    let f = sum::<Felt>(10, 32);
    let w = sum::<u256>(100u256, 23u256);
    let v = sum::<Vec2>(Vec2 { x: 2, y: 3 }, Vec2 { x: 5, y: 7 });
    let f_let = sum_via_let::<Felt>(20, 22);
    let ef = <Felt as Add<Felt>>::add(11, 31);
    let eu = <u64 as Add<u64>>::add(15u64, 27u64);
    let cg = add_const_generic::<41>();
    return (f, w, v.x, v.y, f_let, eu, cg);
}
"#;
    assert_eq!(eval_pure_ok(src, &[]), vec![42, 123, 0, 0, 0, 0, 0, 0, 0, 7, 10, 42, 42, 0, 42]);

    // Verify native fast-path in AST + Rewriter:
    // Every arithmetic op inside `sum::<Felt>` and `impl Add<Felt> for Felt` must be
    // `CheckedExprNode::Binary(Add)`, NEVER a recursive `CheckedExprNode::MemberCall`!
    let (path, tc, _ctx) = typecheck_temp_file("ast_native_fastpath", src).unwrap();
    let _ = std::fs::remove_file(&path);
    let mut found_instantiated_sum_felt_binary = false;
    for def in tc.program.defs.iter() {
        if let CheckedDefinitionNode::Function(func) = def {
            if func.generic_parameters.contains(&psy_sema::FELT_TYPE) {
                if let Some(body) = func.body {
                    // Check recursively in checked expr arena for Binary(Add) in generic sum<Felt>
                    let mut stack = vec![body];
                    let mut saw_member_call = false;
                    let mut saw_binary_add = false;
                    while let Some(eid) = stack.pop() {
                        match &tc.program.exprs[eid] {
                            CheckedExprNode::BlockExpr(b) => {
                                if let Some(tail) = b.expr {
                                    stack.push(tail);
                                }
                                for &sid in &b.stmts {
                                    if let psy_sema::CheckedStmtNode::Return(r) = &tc.program.stmts[sid] {
                                        if let Some(re) = r.ret {
                                            stack.push(re);
                                        }
                                    } else if let psy_sema::CheckedStmtNode::Variable(v) = &tc.program.stmts[sid] {
                                        stack.push(v.value);
                                    }
                                }
                            }
                            CheckedExprNode::Binary(bin) if bin.operator == BinaryOperator::Add => {
                                saw_binary_add = true;
                            }
                            CheckedExprNode::MemberCall(_) => {
                                saw_member_call = true;
                            }
                            _ => {}
                        }
                    }
                    if saw_binary_add {
                        assert!(!saw_member_call, "sum::<Felt> should lower `a + b` directly to Binary, not MemberCall");
                        found_instantiated_sum_felt_binary = true;
                    }
                }
            }
        }
    }
    assert!(
        found_instantiated_sum_felt_binary,
        "expected instantiated generic sum::<Felt> to contain direct Binary(Add)"
    );
}

#[test]
#[serial]
fn shadowing_inherent_method_isolation_and_fmt_preservation() {
    // 1. User `struct Add` + user `trait Mul` in module scope must NOT break operator lowering
    let shadowed_src = r#"
pub struct Add {
    pub tag: Felt,
}

pub trait Mul {
    fn mul_tag(self: Self) -> Felt;
}

pub struct Box {
    pub v: Felt,
}

impl std::prelude::Add<Box> for Box {
    pub type Output = Box;
    pub fn add(self: Self, rhs: Box) -> Self::Output {
        return Box { v: self.v + rhs.v };
    }
}

impl std::prelude::Mul<Box> for Box {
    pub type Output = Box;
    pub fn mul(self: Self, rhs: Box) -> Self::Output {
        return Box { v: self.v * rhs.v };
    }
}

fn main() -> (Felt, Felt) {
    let dummy = Add { tag: 9 };
    let a = Box { v: 3 };
    let b = Box { v: 4 };
    let s = a + b;
    let p = a * b;
    return (s.v + dummy.tag, p.v);
}
"#;
    assert_eq!(eval_pure_ok(shadowed_src, &[]), vec![16, 12]);

    // 2. Wildcard import `use pub_mod::*;` bringing `struct Add` into scope works cleanly alongside `impl Add`
    let path_mod = unique_temp_path("shadow_mod");
    std::fs::write(&path_mod, "pub struct Add { pub val: Felt }\n").unwrap();
    let mod_stem = path_mod.file_stem().unwrap().to_str().unwrap().to_string();
    let entry_path = path_mod.parent().unwrap().join(format!("{mod_stem}_main.psy"));
    let entry_src = format!(
        r#"
mod {mod_stem};
use {mod_stem}::*;

pub struct Pair {{
    pub x: Felt,
}}

impl std::prelude::Add<Pair> for Pair {{
    pub type Output = Pair;
    pub fn add(self: Self, rhs: Pair) -> Self::Output {{
        return Pair {{ x: self.x + rhs.x }};
    }}
}}

fn main() -> Felt {{
    let a = Add {{ val: 100 }};
    let p = Pair {{ x: 1 }} + Pair {{ x: 2 }};
    return a.val + p.x;
}}
"#
    );
    std::fs::write(&entry_path, &entry_src).unwrap();
    let mut graph = Graph::new();
    graph.add_node(entry_path.clone());
    let compilation = psy_interpreter::interpret(None, vec!["main".to_string()], graph).unwrap();
    let _ = std::fs::remove_file(&path_mod);
    let _ = std::fs::remove_file(&entry_path);
    assert_eq!(eval_pure_outputs(&compilation.compile_results[0], &[]), vec![103]);

    // 3. Struct with ONLY inherent `fn add` must be REJECTED for `f1 + f2`
    expect_typecheck_err_contains(
        "inherent_add_rejected",
        r#"
pub struct InherentOnly { pub x: Felt }
impl InherentOnly {
    pub fn add(self: Self, rhs: Self) -> Self {
        return InherentOnly { x: self.x + rhs.x };
    }
}
fn main() -> InherentOnly {
    let a = InherentOnly { x: 1 };
    let b = InherentOnly { x: 2 };
    return a + b;
}
"#,
        &["UnresolvedMember", "unresolved"],
    );

    // 4. Struct with BOTH inherent `fn add` AND trait `impl Add` calls trait `Add::add` for `+`
    let both_src = r#"
pub struct Both { pub x: Felt }
impl Both {
    pub fn add(self: Self, rhs: Self) -> Self {
        return Both { x: 999 };
    }
}
impl Add<Both> for Both {
    pub type Output = Both;
    pub fn add(self: Self, rhs: Self) -> Self::Output {
        return Both { x: self.x + rhs.x };
    }
}
fn main() -> Felt {
    let a = Both { x: 3 };
    let b = Both { x: 4 };
    let via_op = a + b;
    let via_dot = a.add(b);
    return via_op.x + via_dot.x;
}
"#;
    assert_eq!(eval_pure_ok(both_src, &[]), vec![7 + 999]);

    // 5. Formatting preservation: unchecked AST operators remain `+`, never `.add(` or promoted `5u64`
    let fmt_src = r#"
pub struct BoxU {
    pub val: u64,
}

impl Add<u64> for BoxU {
    pub type Output = u64;
    pub fn add(self: Self, rhs: u64) -> Self::Output {
        return self.val + rhs;
    }
}

fn main() -> u64 {
    let b = BoxU { val: 40u64 };
    let sum = b + 5;
    return sum;
}
"#;
    let (fmt_path, _tc, mut fmt_ctx) = typecheck_temp_file("fmt_preserved", fmt_src).unwrap();
    let formatted = fmt_ctx.format_file(&fmt_path).unwrap();
    let _ = std::fs::remove_file(&fmt_path);
    assert!(formatted.contains("b + 5;"), "formatted code altered operator syntax:\n{formatted}");
    assert!(!formatted.contains(".add("), "formatted code lowered binary op into .add():\n{formatted}");
    assert!(!formatted.contains("5u64"), "formatted code mutated IntLiteral into 5u64:\n{formatted}");
}
