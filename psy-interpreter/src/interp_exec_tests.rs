// Execution-layer tests for the interpreter.
//
// `const_eval_tests.rs` stops at typechecking; this suite drives the full
// `interpret` / `test` pipeline (symbolic execution of the function body with
// a stub compile function) so the statement/expression arms of
// `__interpret__`, `interpret_binary`, `interpret_unary`, assignment
// operators, loops, matches, intrinsics, and the `#[test]` runner are all
// exercised without paying for DPN proving.
//
// Contract entry-point discovery (auto-discovery, explicit `-c`/`-m`
// resolution, view-method enforcement) is covered with the real
// `PsyCompileResult::compile_exec` backend so state commands are visible.
//
// Each case owns an independent interpreter, symbol table, and uniquely named temporary file.

use std::{
    fs,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use psy_vm::dpn::{
    ops::{exec_context::QExecContext, sym_felt::SymFeltRef},
    vm::{compile::PsyCompileResult, def::DPNFunctionCircuitDefinition},
};

use super::*;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Compile-function stub: records the method name/id and folds the outputs to
/// constants. Keeps the suite fast — only the interpret layer is under test.
fn stub_compile_fn(
    _context: &QExecContext,
    (name, method_id, outputs): (String, u32, Vec<SymFeltRef>),
) -> DPNFunctionCircuitDefinition {
    DPNFunctionCircuitDefinition {
        name,
        method_id,
        circuit_inputs: vec![],
        circuit_outputs: outputs.iter().map(|felt| felt.get_constant_value()).collect(),
        state_commands: vec![],
        state_command_resolution_indices: vec![],
        assertions: vec![],
        definitions: vec![],
        events: vec![],
    }
}

/// The real compile backend (used for contract cases where the view-method
/// check must observe generated state commands).
fn real_compile_fn(
    context: &QExecContext,
    (name, method_id, outputs): (String, u32, Vec<SymFeltRef>),
) -> DPNFunctionCircuitDefinition {
    PsyCompileResult::compile_exec(name, method_id, &context.store, context, &outputs)
}

/// Outcome of typechecking + interpreting a source snippet.
#[derive(Debug)]
enum Outcome {
    /// Both typecheck and interpretation succeeded; holds the compiled defs.
    Executed(Vec<DPNFunctionCircuitDefinition>),
    /// Typecheck or interpretation returned a structured error.
    Failed(String),
    /// The pipeline panicked instead of yielding a clean error.
    Panicked(String),
}

fn panic_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic>".to_string()
    }
}

fn temp_psy_path(label: &str) -> std::path::PathBuf {
    let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("psy_exec_{label}_{unique}_{n}.psy"))
}

fn run_with(
    source: &str,
    label: &str,
    contract_name: Option<&str>,
    methods: &[&str],
    real_backend: bool,
) -> Outcome {
    let path = temp_psy_path(label);
    fs::write(&path, source).unwrap();
    let path_arg = path.clone();

    let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (mut typechecker, mut ctx) = interpreter
            .typecheck_single(path_arg.clone())
            .map_err(|e| format!("typecheck: {e:#}"))?;
        let method_strings: Vec<String> = methods.iter().map(|s| s.to_string()).collect();
        if real_backend {
            interpreter.interpret(&mut typechecker, &mut ctx, contract_name.map(String::from), method_strings, real_compile_fn)
        } else {
            interpreter.interpret(&mut typechecker, &mut ctx, contract_name.map(String::from), method_strings, stub_compile_fn)
        }
        .map_err(|e| format!("interpret: {e:#}"))
    }));

    let _ = fs::remove_file(&path);

    match result {
        Ok(Ok(defs)) => Outcome::Executed(defs),
        Ok(Err(msg)) => Outcome::Failed(msg),
        Err(p) => Outcome::Panicked(panic_message(&p)),
    }
}

fn run(source: &str, label: &str) -> Outcome {
    run_with(source, label, None, &[], false)
}

/// Run the `#[test]`-attributed functions of a source through
/// `Interpreter::test`.
fn run_psy_tests(source: &str, label: &str) -> Outcome {
    let path = temp_psy_path(label);
    fs::write(&path, source).unwrap();
    let path_arg = path.clone();

    let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (mut typechecker, mut ctx) = interpreter
            .typecheck_single(path_arg.clone())
            .map_err(|e| format!("typecheck: {e:#}"))?;
        interpreter.test(&mut typechecker, &mut ctx, stub_compile_fn).map_err(|e| format!("test: {e:#}"))
    }));

    let _ = fs::remove_file(&path);

    match result {
        Ok(Ok(defs)) => Outcome::Executed(defs),
        Ok(Err(msg)) => Outcome::Failed(msg),
        Err(p) => Outcome::Panicked(panic_message(&p)),
    }
}

fn expect_exec(label: &str, source: &str) {
    match run(source, label) {
        Outcome::Executed(_) => {}
        Outcome::Failed(msg) => panic!("[{label}] expected execution, got FAILURE:\n{msg}"),
        Outcome::Panicked(msg) => panic!("[{label}] expected execution, got PANIC:\n{msg}"),
    }
}

fn expect_failure(label: &str, source: &str, needle: &str) {
    expect_failure_with(label, source, None, &[], needle);
}

fn expect_failure_with(label: &str, source: &str, contract: Option<&str>, methods: &[&str], needle: &str) {
    match run_with(source, label, contract, methods, false) {
        Outcome::Executed(_) => panic!("[{label}] expected failure mentioning `{needle}`, got success"),
        Outcome::Failed(msg) => assert!(
            msg.to_lowercase().contains(&needle.to_lowercase()),
            "[{label}] expected failure mentioning `{needle}`, got:\n{msg}"
        ),
        Outcome::Panicked(msg) => panic!("[{label}] expected failure mentioning `{needle}`, got PANIC:\n{msg}"),
    }
}

fn expect_test_panic(label: &str, source: &str, needle: &str) {
    match run_psy_tests(source, label) {
        Outcome::Panicked(msg) => assert!(
            msg.contains(needle),
            "[{label}] expected panic mentioning `{needle}`, got:\n{msg}"
        ),
        other => panic!("[{label}] expected panic mentioning `{needle}`, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Binary operators
// ---------------------------------------------------------------------------

#[test]
fn felt_binary_operators_execute() {
    expect_exec(
        "felt_ops",
        r#"
        fn main() -> Felt {
            let a: Felt = 17;
            let b: Felt = 5;
            assert_eq(a + b, 22, "add");
            assert_eq(a - b, 12, "sub");
            assert_eq(a * b, 85, "mul");
            assert_eq(a / 1, 17, "div by one");
            assert_eq(a ** 2, 289, "pow");
            assert(a == 17, "eq");
            assert(a != b, "neq");
            assert(a > b, "gt");
            assert(a >= 17, "gte");
            assert(b < a, "lt");
            assert(b <= 5, "lte");
            assert_eq(1 << 4, 16, "shl");
            assert_eq(32 >> 2, 8, "shr");
            assert_eq(12 & 10, 8, "bitand");
            assert_eq(12 | 10, 14, "bitor");
            assert_eq(12 ^ 10, 6, "bitxor");
            return a + b;
        }
        "#,
    );
}

#[test]
fn u32_binary_operators_execute() {
    expect_exec(
        "u32_ops",
        r#"
        fn main() -> u32 {
            let a: u32 = 17u32;
            let b: u32 = 5u32;
            assert_eq(a + b, 22u32, "add");
            assert_eq(a - b, 12u32, "sub");
            assert_eq(a * b, 85u32, "mul");
            assert_eq(a / b, 3u32, "div");
            assert_eq(a % b, 2u32, "mod");
            assert_eq(2u32 ** 3u32, 8u32, "pow");
            assert(a < b == false, "lt");
            assert(a <= 17u32, "lte");
            assert(a > b, "gt");
            assert(a >= b, "gte");
            assert_eq(1u32 << 4u32, 16u32, "shl");
            assert_eq(32u32 >> 2u32, 8u32, "shr");
            assert_eq(12u32 & 10u32, 8u32, "bitand");
            assert_eq(12u32 | 10u32, 14u32, "bitor");
            assert_eq(12u32 ^ 10u32, 6u32, "bitxor");
            assert_eq(12u32 ^ 10u32, 6u32, "xor twice");
            return a % b;
        }
        "#,
    );
}

#[test]
fn bool_logic_operators_execute() {
    expect_exec(
        "bool_ops",
        r#"
        fn main() -> bool {
            let t: bool = true;
            let f: bool = false;
            assert(t && t, "and tt");
            assert(!(t && f), "and tf");
            assert(t || f, "or tf");
            assert(!(f || f), "or ff");
            assert(t == !f, "eq via not");
            assert(t != f, "neq");
            assert(t ^ f, "xor tf");
            assert(!(t ^ t), "xor tt");
            return t && !f;
        }
        "#,
    );
}

#[test]
fn felt_bitwise_rejects_noncanonical_constant_results() {
    expect_failure(
        "felt_bitwise_overflow",
        "fn main() -> Felt { return 18446744069414584320 | 1; }",
        "overflow",
    );
}

#[test]
fn inactive_u32_division_guards_felt_inputs_before_narrowing() {
    use psy_vm::dpn::eval::exec_eval::exec_eval_simple;
    let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
    let flag = interpreter.context.add_bool_input();
    let x = interpreter.context.add_input();
    let y = interpreter.context.add_input();
    interpreter.context.start_if_block(flag);
    let quotient = interpreter.u32_binop(&x, &y, BinaryOperator::Div, None).unwrap();
    let remainder = interpreter.u32_binop(&x, &y, BinaryOperator::Mod, None).unwrap();
    interpreter.context.end_if_block();
    let outputs = vec![quotient, remainder];
    assert_eq!(exec_eval_simple(vec![0, 1 << 32, 0], &interpreter.context, Some(outputs.clone())), vec![0, 0]);
    assert_eq!(exec_eval_simple(vec![1, 7, 3], &interpreter.context, Some(outputs)), vec![2, 1]);
}

#[test]
fn guarded_u32_arithmetic_uses_typed_operands() {
    use psy_vm::dpn::ops::op_types::{decode_indexed_op_id, DPNBuiltInDataType, DPNOpType};
    let source = r#"
        fn main(flag: bool, x: u32, y: u32) -> u32 {
            let n: u32 = if flag { x + y } else { x / y };
            return n * y;
        }
    "#;
    let defs = match run_with(source, "guarded_u32_arithmetic", None, &["main"], true) {
        Outcome::Executed(defs) => defs,
        other => panic!("unexpected result: {other:?}"),
    };
    for op in [DPNOpType::U32Add, DPNOpType::U32Div, DPNOpType::U32Mul] {
        let def = defs.iter().flat_map(|f| &f.definitions).find(|d| d.op_type == op).unwrap();
        assert_eq!(def.inputs.len(), 2);
        assert!(def.inputs.iter().all(|&id| decode_indexed_op_id(id).0 == DPNBuiltInDataType::U32Target));
    }
}

#[test]
fn u32_compound_arithmetic_checks_constant_bounds() {
    for (name, initial, op, rhs) in [
        ("add", u32::MAX, "+=", 1), ("sub", 0, "-=", 1), ("mul", 1 << 31, "*=", 2),
    ] {
        let source = format!("fn main() -> u32 {{ let mut x: u32 = {initial}u32; x {op} {rhs}u32; return x; }}");
        expect_failure(name, &source, "ArithmeticOverflow");
    }
    expect_exec("u32_compound_bounds", r#"
        fn main() -> u32 {
            let mut x: u32 = 4294967294u32;
            x += 1u32;
            x *= 1u32;
            assert_eq(x, 4294967295u32, "maximum");
            x -= 4294967295u32;
            assert_eq(x, 0u32, "zero");
            return x;
        }
    "#);
}

#[test]
fn constant_division_and_overflow_are_clean_errors() {
    expect_failure(
        "div_by_zero",
        r#"
        fn main() -> Felt {
            return 1 / 0;
        }
        "#,
        "DivisionByZero",
    );
    expect_failure(
        "mod_by_zero",
        r#"
        fn main() -> u32 {
            return 5u32 % 0u32;
        }
        "#,
        "DivisionByZero",
    );
    expect_failure(
        "u32_overflow",
        r#"
        fn main() -> u32 {
            return 4294967295u32 + 1u32;
        }
        "#,
        "ArithmeticOverflow",
    );
    expect_failure(
        "u32_pow_overflow",
        r#"
        fn main() -> u32 {
            return 2u32 ** 32u32;
        }
        "#,
        "ArithmeticOverflow",
    );
    expect_failure(
        "u32_sub_underflow",
        r#"
        fn main() -> u32 {
            return 3u32 - 4u32;
        }
        "#,
        "ArithmeticOverflow",
    );
    expect_failure(
        "assign_div_by_zero",
        r#"
        fn main() {
            let mut x: Felt = 8;
            x /= 0;
        }
        "#,
        "DivisionByZero",
    );
}

// ---------------------------------------------------------------------------
// Unary operators, casts, assignment operators
// ---------------------------------------------------------------------------

#[test]
fn unary_operators_execute() {
    expect_exec(
        "unary_ops",
        r#"
        fn main() -> Felt {
            let x: Felt = 5;
            let neg: Felt = -x;
            assert_eq(neg + x, 0, "felt negation");
            let not_true: bool = !true;
            assert(not_true == false, "bool not");
            let not_false: bool = !false;
            assert(not_false == true, "bool not false");
            return -x;
        }
        "#,
    );
}

fn branch_execution_context() -> psy_vm::dpn::eval::executor::ExecutionContext {
    psy_vm::dpn::eval::executor::ExecutionContext {
        user_id: 1, contract_id: 2, caller_contract_id: 0, checkpoint_id: 0, nonce: 0,
        start_session_user_balance: 0, user_public_key_hash: [0; 4], session_proof_tree_root: [0; 4],
        transaction_log: Vec::new(), transaction_stack_hash: [0; 4],
    }
}

#[test]
fn inactive_branches_guard_partial_operations_before_evaluation() {
    use psy_vm::dpn::eval::executor::{InMemoryStateBackend, VmExecutor};
    for (name, expression, invalid, valid) in [
        ("felt_div", "6 / x", 0u64, 2u64),
        ("felt_mod", "7 % x", 0, 2),
        ("cast_u32", "(x as u32) as Felt", 1 << 32, 9),
        ("cast_bool", "(x as bool) as Felt", 2, 1),
        ("keccak", "keccak256([x])[0] as Felt", 1 << 32, 7),
    ] {
        let source = format!("use std::prelude::*; fn main(outer: bool, inner: bool, x: Felt) -> Felt {{
            if outer {{ if inner {{ {expression} }} else {{ 11 }} }} else {{ 12 }}
        }}");
        let defs = match run_with(&source, name, None, &["main"], true) {
            Outcome::Executed(defs) => defs,
            other => panic!("{name}: {other:?}"),
        };
        let mut vm = VmExecutor::new(InMemoryStateBackend::new());
        let ctx = branch_execution_context();
        for (outer, inner, expected) in [(0, 1, 12), (1, 0, 11)] {
            let result = vm.execute(&defs[0], &ctx, &[outer, inner, invalid]).unwrap();
            assert!(result.success, "{name}");
            assert_eq!(result.outputs, vec![expected], "{name}");
        }
        assert!(vm.execute(&defs[0], &ctx, &[1, 1, invalid]).is_err(), "{name}");
        assert!(vm.execute(&defs[0], &ctx, &[1, 1, valid]).unwrap().success, "{name}");
    }
}

#[test]
fn inactive_state_ranges_fit_the_whole_access() {
    use psy_vm::dpn::eval::exec_eval::exec_eval_simple;
    let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
    interpreter.positional_state_ranges = vec![0..4, 20..64];
    let flag = interpreter.context.add_bool_input();
    let offset = interpreter.context.add_input();
    interpreter.context.start_if_block(flag);
    let single = interpreter.guard_state_index(offset, true, false, 1).unwrap();
    let range = interpreter.guard_state_index(offset, true, false, 44).unwrap();
    assert!(interpreter.guard_state_index(offset, true, false, 45).is_err());
    let external = interpreter.guard_state_index(offset, false, false, 1).unwrap();
    interpreter.context.end_if_block();
    let outputs = vec![single, range, external];
    assert_eq!(exec_eval_simple(vec![0, 80], &interpreter.context, Some(outputs.clone())), vec![0, 20, 80]);
    assert_eq!(exec_eval_simple(vec![1, 20], &interpreter.context, Some(outputs)), vec![20, 20, 20]);
}

#[test]
fn inactive_hash_slots_use_a_non_map_leaf_and_keep_writes_disabled() {
    use psy_vm::dpn::eval::executor::{InMemoryStateBackend, VmExecutor};
    let source = r#"
        use std::prelude::*;
        #[contract]
        #[derive(Storage)]
        pub struct Vault {
            pub balances: Map<Felt, Felt, 4u32>,
            pub tail: Hash,
        }
        #[contract::write_method]
        pub fn probe(flag: bool, oversized: bool) -> Felt {
            let slot: Felt = if oversized { 4611686018427387904 } else { 6 };
            if flag {
                let h: Hash = get_state_hash_at(slot);
                let written: Hash = cset_state_hash_at(slot, h);
                written[0]
            } else { 17 }
        }
    "#;
    let defs = match run_with(source, "inactive_hash_slot", Some("Vault"), &["probe"], true) {
        Outcome::Executed(defs) => defs,
        other => panic!("{other:?}"),
    };
    psy_vm::dpn::vm::validate::validate_map_write_bounds(&defs[0], 0, 4).unwrap();
    let ctx = branch_execution_context();
    let mut vm = VmExecutor::new(InMemoryStateBackend::new());
    let skipped = vm.execute(&defs[0], &ctx, &[0, 1]).unwrap();
    assert!(skipped.success);
    assert_eq!(skipped.outputs, vec![17]);
    assert_eq!(skipped.state_reads[0].slot_index, 5);
    assert_eq!(skipped.state_writes[0].slot_index, 5);
    assert!(!skipped.state_writes[0].condition);
    assert!(vm.write_overlay().is_empty());
    assert!(vm.execute(&defs[0], &ctx, &[1, 1]).is_err());
    let taken = vm.execute(&defs[0], &ctx, &[1, 0]).unwrap();
    assert_eq!(taken.state_reads[0].slot_index, 6);
    assert_eq!(taken.state_writes[0].slot_index, 6);
    assert!(taken.state_writes[0].condition);

    let full = source.replace("4u32>", "15u32>").replace("pub tail: Hash,", "");
    match run_with(&full, "full_map", Some("Vault"), &["probe"], true) {
        Outcome::Failed(message) => assert!(message.contains("no positional state range"), "{message}"),
        other => panic!("expected a full Map to leave no positional proof path, got {other:?}"),
    }
}

#[test]
fn casts_execute_and_reject_out_of_range() {
    expect_exec(
        "casts_ok",
        r#"
        fn main(a: Felt) -> Felt {
            let u = a as u32;
            let b = u as bool;
            assert(b == true || b == false, "bool cast");
            let back = (u as Felt) + 1;
            return back;
        }
        "#,
    );
    expect_failure(
        "cast_to_bool_invalid",
        r#"
        fn main() -> bool {
            return 2 as bool;
        }
        "#,
        "invalid cast",
    );
    expect_failure(
        "cast_to_u32_invalid",
        r#"
        fn main() -> u32 {
            return 4294967296 as u32;
        }
        "#,
        "invalid cast",
    );
}

#[test]
fn wide_uint_plain_assignment_uses_the_eq_path() {
    for (ty, max, limbs) in [
        ("u64", "0xffffffffffffffff", 2),
        ("u128", "0xffffffffffffffffffffffffffffffff", 4),
        ("u256", "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff", 8),
    ] {
        let source = format!("fn main() -> {ty} {{ let mut value: {ty} = 0{ty}; value = {max}{ty}; value }}");
        match run(&source, "wide_plain_assign") {
            Outcome::Executed(defs) => assert_eq!(defs[0].circuit_outputs, vec![u32::MAX as u64; limbs], "{ty}"),
            other => panic!("plain {ty} assignment failed: {other:?}"),
        }
    }
}

#[test]
fn compound_assignment_operators_execute() {
    expect_exec(
        "compound_assign",
        r#"
        fn main() -> Felt {
            let mut x: Felt = 10;
            x += 5;
            assert_eq(x, 15, "add assign");
            x -= 3;
            assert_eq(x, 12, "sub assign");
            x *= 2;
            assert_eq(x, 24, "mul assign");
            x /= 4;
            assert_eq(x, 6, "div assign");
            x %= 4;
            assert_eq(x, 2, "mod assign");
            x <<= 3;
            assert_eq(x, 16, "shl assign");
            x >>= 2;
            assert_eq(x, 4, "shr assign");
            x |= 3;
            assert_eq(x, 7, "or assign");
            x &= 5;
            assert_eq(x, 5, "and assign");
            x ^= 1;
            assert_eq(x, 4, "xor assign");

            let mut u: u32 = 20u32;
            u += 3u32;
            u -= 1u32;
            u *= 2u32;
            u /= 4u32;
            u %= 5u32;
            u <<= 1u32;
            u >>= 1u32;
            u |= 8u32;
            u &= 12u32;
            u ^= 4u32;
            // 20+3-1=22, *2=44, /4=11, %5=1, <<1=2, >>1=1, |8=9, &12=8, ^4=12.
            // The old expectation (8) stopped the hand-math at &=12 and was
            // never actually verified: the old compound-assign chain left `u`
            // symbolic, and the interpreter only constant-checks assert_eq
            // when both sides fold to constants. The unified lane folds the
            // chain, so this check now genuinely fires.
            assert_eq(u, 12u32, "u32 compound assigns");

            let mut flag: bool = true;
            flag ^= true;
            assert(flag == false, "bool xor assign");
            return x;
        }
        "#,
    );
}

// ---------------------------------------------------------------------------
// Control flow
// ---------------------------------------------------------------------------

#[test]
fn while_and_for_loops_execute() {
    expect_exec(
        "loops",
        r#"
        fn main() -> Felt {
            let mut total: Felt = 0;
            let mut i: Felt = 0;
            while i <= 10 {
                total += i;
                i += 1;
            }
            assert_eq(total, 55, "while sum");

            let mut u_total: u32 = 0u32;
            for n in 0u32..10u32 {
                u_total += n;
            }
            assert_eq(u_total, 45u32, "for sum u32");

            let mut nested: Felt = 0;
            for a in 0u32..3u32 {
                for b in 0u32..3u32 {
                    nested += 1;
                }
            }
            assert_eq(nested, 9, "nested for");

            let mut early: u32 = 0u32;
            for n in 0u32..100u32 {
                if n == 5u32 {
                    early = n;
                }
            }
            assert_eq(early, 5u32, "conditional inside for");
            return total;
        }
        "#,
    );
}

#[test]
fn uncertain_loop_conditions_are_rejected() {
    expect_failure(
        "uncertain_while",
        r#"
        fn main(a: Felt) {
            let mut x: Felt = a;
            while x < 10 {
                x += 1;
            }
        }
        "#,
        "uncertain loop condition",
    );
    expect_failure(
        "uncertain_for_bound",
        r#"
        fn main(n: u32) {
            let mut total: u32 = 0u32;
            for i in 0u32..n {
                total += i;
            }
        }
        "#,
        "uncertain loop condition",
    );
}

#[test]
fn match_statements_and_expressions_execute() {
    expect_exec(
        "match_all",
        r#"
        fn match_case(input: Felt) -> Felt {
            let mut result: Felt = 0;
            match input {
                0 => { result += 10; },
                1 => { result += 20; },
                _ => { result += 50; },
            };
            let extra: Felt = match input {
                0 => 100,
                _ => 400,
            };
            result + extra
        }

        fn match_bool(input: bool) -> Felt {
            match input {
                true => 1,
                false => 2,
            }
        }

        fn match_u32(input: u32) -> Felt {
            let mut result: Felt = 0;
            match input {
                0u32 => { result += 5; },
                1u32 => { result += 15; },
                _ => { result += 55; },
            };
            result
        }

        fn main() -> Felt {
            assert_eq(match_case(0), 110, "match case 0");
            assert_eq(match_case(1), 420, "match case 1");
            assert_eq(match_case(9), 450, "match wildcard");
            assert_eq(match_bool(true), 1, "match bool true");
            assert_eq(match_bool(false), 2, "match bool false");
            assert_eq(match_u32(0u32), 5, "match u32 0");
            assert_eq(match_u32(9u32), 55, "match u32 wildcard");
            return match_case(2);
        }
        "#,
    );
}

#[test]
fn if_else_and_else_if_chains_execute() {
    expect_exec(
        "if_else",
        r#"
        fn main() -> Felt {
            let a: Felt = 3;
            let mut grade: Felt = 0;
            if a == 1 {
                grade = 10;
            }
            else if a == 2 {
                grade = 20;
            }
            else if a == 3 {
                grade = 30;
            }
            else {
                grade = 40;
            };
            assert_eq(grade, 30, "else-if chain");

            let max: Felt = if a > 2 { a } else { 2 };
            assert_eq(max, 3, "if expression");
            return grade;
        }
        "#,
    );
}

// ---------------------------------------------------------------------------
// Functions, closures, recursion
// ---------------------------------------------------------------------------

#[test]
fn closures_and_helper_calls_execute() {
    expect_exec(
        "closures",
        r#"
        fn double(x: Felt) -> Felt {
            return x * 2;
        }

        fn main() -> Felt {
            let max = |a: Felt, b: Felt| -> Felt {
                if a > b { a } else { b }
            };
            assert_eq(max(1, 2), 2, "closure call");
            assert_eq(double(max(3, 4)), 8, "fn of closure");
            let add_one = |x: Felt| -> Felt { x + 1 };
            assert_eq(add_one(41), 42, "single arg closure");
            return max(10, 20) + double(1);
        }
        "#,
    );
}

#[test]
fn recursion_is_rejected() {
    expect_failure(
        "recursion",
        r#"
        fn fact(n: Felt) -> Felt {
            let result: Felt = if n <= 1 { 1 } else { n * fact(n - 1) };
            return result;
        }

        fn main() -> Felt {
            return fact(5);
        }
        "#,
        "Recursion",
    );
}

// ---------------------------------------------------------------------------
// Arrays and structs (values, params, mutation)
// ---------------------------------------------------------------------------

#[test]
fn array_literals_repeat_and_mutation_execute() {
    expect_exec(
        "arrays",
        r#"
        fn main() -> Felt {
            let repeated: [Felt; 4] = [7; 4];
            assert_eq(repeated[0], 7, "repeat first");
            assert_eq(repeated[3], 7, "repeat last");
            let mut nested: [[Felt; 3]; 2] = [[11; 3]; 2];
            nested[0][0] = 99;
            assert_eq(nested[0][0], 99, "nested mutation");
            let mut variable_repeat: [Felt; 2] = [9; 2];
            variable_repeat[0] += 1;
            assert_eq(variable_repeat[0], 10, "mutated copy");
            assert_eq(variable_repeat[1], 9, "independent copies");
            let empty: [Felt; 0] = [123; 0];
            let mut literal: [Felt; 3] = [1, 2, 3];
            literal[1] = 20;
            assert_eq(literal[1], 20, "literal mutation");
            let mut compound: [u32; 2] = [4u32, 6u32];
            compound[0] %= 3u32;
            assert_eq(compound[0], 1u32, "u32 array compound assign");
            return repeated[0] + literal[2];
        }
        "#,
    );
}

#[test]
fn oversized_repeat_arrays_are_rejected() {
    expect_failure(
        "repeat_too_large",
        r#"
        fn main() {
            let huge: [Felt; 2000000] = [1; 2000000];
            assert_eq(huge[0], 1, "never reached");
        }
        "#,
        "ArrayTooLarge",
    );
    expect_failure(
        "total_materialization_exceeded",
        r#"
        fn main() {
            let a: [Felt; 1000000] = [1; 1000000];
            let b: [Felt; 1000000] = [1; 1000000];
            let c: [Felt; 1000000] = [1; 1000000];
            let d: [Felt; 1000000] = [1; 1000000];
            let e: [Felt; 1000000] = [1; 1000000];
            assert_eq(e[0], 1, "never reached");
        }
        "#,
        "ArrayTooLarge",
    );
}

#[test]
fn array_and_struct_parameters_are_materialized() {
    expect_exec(
        "param_materialize",
        r#"
        struct Point {
            pub x: Felt,
            pub y: Felt,
        }

        fn sum(arr: [Felt; 3]) -> Felt {
            return arr[0] + arr[1] + arr[2];
        }

        fn main(arr: [Felt; 4], p: Point, m: [[u32; 2]; 2], flag: bool) -> Felt {
            assert_eq(arr[0] + arr[1] + arr[2] + arr[3], sum_of_inputs(), "unused helper");
            return p.x + p.y + (m[1][1] as Felt);
        }

        fn sum_of_inputs() -> Felt {
            return 0;
        }
        "#,
    );
}

#[test]
fn dot_calls_pass_only_instance_receivers() {
    let source = r#"
        struct Item { pub value: Felt, }
        impl Item {
            pub fn make() -> Item { return Item { value: 7 }; }
            pub fn combine(a: Felt, b: Felt) -> Felt { return a * 10 + b; }
            pub fn add(self, n: Felt) -> Felt { return self.value + n; }
        }
        fn main() -> Felt {
            return Item.make().add(Item.combine(2, 3));
        }
    "#;
    match run(source, "dot_call_receivers") {
        Outcome::Executed(defs) => assert_eq!(defs[0].circuit_outputs, vec![30]),
        other => panic!("expected static and instance calls to execute, got {other:?}"),
    }
}

#[test]
fn struct_values_methods_and_mutation_execute() {
    expect_exec(
        "structs",
        r#"
        struct Item {
            pub id: Felt,
            pub value: Felt,
            pub data: [Felt; 2],
        }

        impl Item {
            pub fn total(self) -> Felt {
                return self.id + self.value;
            }

            pub fn with_offset(self, offset: Felt) -> Felt {
                return self.total() + offset;
            }
        }

        fn main() -> Felt {
            let mut item: Item = Item { id: 1, value: 10, data: [100, 200] };
            assert_eq(item.id, 1, "field read");
            assert_eq(item.data[1], 200, "array field read");
            item.value = 99;
            item.data[1] = 999;
            assert_eq(item.value, 99, "field write");
            assert_eq(item.data[1], 999, "array field write");
            assert_eq(item.total(), 100, "method call");
            assert_eq(item.with_offset(5), 105, "chained method call");

            let mut arr: [Item; 2] = [
                Item { id: 1, value: 10, data: [1, 2] },
                Item { id: 2, value: 20, data: [3, 4] },
            ];
            arr[1].value = 777;
            assert_eq(arr[1].value, 777, "struct in array write");
            assert_eq(arr[0].total(), 11, "struct in array method");

            let mut items: [Item; 3] = [Item { id: 0, value: 0, data: [0, 0] }; 3];
            for i in 0u32..3u32 {
                let index = i as Felt;
                items[index].value = index * 10;
            }
            assert_eq(items[2].value, 20, "loop struct writes");
            return item.total() + arr[1].value + items[1].value;
        }
        "#,
    );
}

// ---------------------------------------------------------------------------
// Intrinsics: assert / assert_eq / clear_entire_tree
// ---------------------------------------------------------------------------

#[test]
fn assert_intrinsics_execute_and_fail_cleanly() {
    expect_exec(
        "assert_ok",
        r#"
        fn main() {
            assert(1 == 1, "trivially true");
            assert(true);
            assert_eq(2 + 3, 5, "sum");
            assert_eq(true, true, "bool eq");
            assert_eq(2u32 * 3u32, 6u32, "u32 eq");
        }
        "#,
    );
    expect_failure(
        "assert_false",
        r#"
        fn main() {
            assert(false, "boom");
        }
        "#,
        "boom",
    );
    expect_failure(
        "assert_eq_mismatch",
        r#"
        fn main() {
            assert_eq(1, 2, "mismatch");
        }
        "#,
        "mismatch",
    );
    expect_failure(
        "assert_eq_mismatch_no_message",
        r#"
        fn main() {
            assert_eq(5u32, 6u32);
        }
        "#,
        "assertion failure",
    );
}

#[test]
fn clear_entire_tree_intrinsic_executes() {
    // Storage teardown intrinsic inside a contract write method.
    expect_exec(
        "clear_tree",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct Box {
            pub value: Felt,
        }

        #[contract::write_method]
        pub fn reset(value: Felt) {
            let c = BoxRef::new(ContractMetadata::current());
            c.value = value;
            clear_entire_tree();
        }
        "#,
    );
}

// ---------------------------------------------------------------------------
// Contract entry points
// ---------------------------------------------------------------------------

const LIFECYCLE_CONTRACT: &str = r#"
    #[contract]
    #[derive(Storage)]
    pub struct LifecycleContract {
        pub value: Felt,
    }

    #[contract::write_method]
    pub fn set_value(value: Felt) {
        let c = LifecycleContractRef::new(ContractMetadata::current());
        c.value = value;
    }

    #[contract::view_method]
    pub fn get_value() -> Felt {
        let c = LifecycleContractRef::new(ContractMetadata::current());
        return c.value.get();
    }
"#;

#[test]
fn contract_auto_discovery_executes_all_methods() {
    match run_with(LIFECYCLE_CONTRACT, "contract_auto", None, &[], true) {
        Outcome::Executed(defs) => {
            let names: Vec<&str> = defs.iter().map(|d| d.name.as_str()).collect();
            assert!(names.contains(&"set_value"), "write method compiled: {names:?}");
            assert!(names.contains(&"get_value"), "view method compiled: {names:?}");
            for def in &defs {
                if def.name == "get_value" {
                    assert!(def.is_view_function(), "get_value must stay read-only");
                }
            }
        }
        Outcome::Failed(msg) => panic!("[contract_auto] expected execution, got FAILURE:\n{msg}"),
        Outcome::Panicked(msg) => panic!("[contract_auto] expected execution, got PANIC:\n{msg}"),
    }
}

#[test]
fn contract_explicit_name_and_single_method_execute() {
    match run_with(LIFECYCLE_CONTRACT, "contract_explicit", Some("LifecycleContract"), &["set_value"], true) {
        Outcome::Executed(defs) => {
            assert_eq!(defs.len(), 1, "only the requested method compiles");
            assert_eq!(defs[0].name, "set_value");
        }
        Outcome::Failed(msg) => panic!("[contract_explicit] expected execution, got FAILURE:\n{msg}"),
        Outcome::Panicked(msg) => panic!("[contract_explicit] expected execution, got PANIC:\n{msg}"),
    }
}

#[test]
fn contract_entry_point_errors_are_reported() {
    // Unknown contract name.
    expect_failure_with("contract_missing", LIFECYCLE_CONTRACT, Some("Nope"), &[], "undefined function");
    // Unknown method on a known contract.
    expect_failure_with("method_missing", LIFECYCLE_CONTRACT, Some("LifecycleContract"), &["nope"], "undefined function");
    // Free-fn `-m` target that exists but is not a function.
    expect_failure_with(
        "method_not_a_function",
        r#"
        struct Point {
            pub x: Felt,
        }

        fn main() -> Felt {
            return 0;
        }
        "#,
        None,
        &["Point"],
        "non-function type",
    );
}

#[test]
fn view_method_that_writes_state_is_rejected() {
    let source = r#"
        #[contract]
        #[derive(Storage)]
        pub struct Bad {
            pub value: Felt,
        }

        #[contract::view_method]
        pub fn sneaky(value: Felt) {
            let c = BadRef::new(ContractMetadata::current());
            c.value = value;
        }
    "#;
    match run_with(source, "view_writes", None, &[], true) {
        Outcome::Failed(msg) => assert!(
            msg.contains("view_method") && msg.contains("writes state"),
            "[view_writes] unexpected message:\n{msg}"
        ),
        other => panic!("[view_writes] expected view violation failure, got {other:?}"),
    }
}

#[test]
fn overloaded_contract_methods_are_rejected() {
    let source = r#"
        #[contract]
        #[derive(Storage)]
        pub struct Dup {
            pub value: Felt,
        }

        impl Dup {
            #[contract::write_method]
            pub fn set_value(value: Felt) {
                let c = DupRef::new(ContractMetadata::current());
                c.value = value;
            }
        }

        impl DupRef {
            #[contract::write_method]
            pub fn set_value(value: Felt) {
                let c = DupRef::new(ContractMetadata::current());
                c.value = value;
            }
        }
    "#;
    expect_failure_with("overloaded_methods", source, Some("Dup"), &[], "overloaded contract method");
}

// ---------------------------------------------------------------------------
// Preprocess: storage layout / maps / nested refs
// ---------------------------------------------------------------------------

#[test]
fn contract_storage_with_array_and_map_fields_typechecks() {
    expect_exec(
        "storage_layout",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct Vault {
            pub note: Felt,
            pub slots: [Felt; 4],
            pub balances: Map<Hash, Hash, 8u32>,
        }

        #[contract::write_method]
        pub fn seed(value: Felt) {
            let c = VaultRef::new(ContractMetadata::current());
            c.note = value;
            c.balances.insert([4001, 0, 0, 0], [1, 2, 3, 4]);
        }

        #[contract::view_method]
        pub fn peek() -> Felt {
            let c = VaultRef::new(ContractMetadata::current());
            return c.note.get();
        }
        "#,
    );
}

#[test]
fn nested_storage_ref_fields_typecheck() {
    expect_exec(
        "nested_refs",
        r#"
        #[derive(Storage)]
        pub struct Profile {
            pub age: Felt,
            pub level: Felt,
        }

        #[contract]
        #[derive(Storage)]
        pub struct Player {
            pub id: Felt,
            #[ref]
            pub profile: Profile,
            pub tags: [Felt; 2],
        }

        fn main() -> Felt {
            assert_eq(Profile::size(), 2, "nested struct size");
            assert_eq(Player::size(), 5, "array counts every element");
            return Player::size();
        }
        "#,
    );
}

#[test]
fn second_map_in_contract_is_rejected() {
    expect_failure(
        "two_maps",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct TwoMaps {
            pub a: Map<Felt, Felt, 4u32>,
            pub b: Map<Felt, Felt, 4u32>,
        }

        fn main() -> Felt {
            return 0;
        }
        "#,
        "Only one Map",
    );
}

#[test]
fn map_nested_in_array_field_is_rejected() {
    expect_failure(
        "map_in_array",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct MapArray {
            pub grids: [Map<Felt, Felt, 2u32>; 2],
        }

        fn main() -> Felt {
            return 0;
        }
        "#,
        "Map must be a direct top-level contract field",
    );
}

#[test]
fn map_nested_in_struct_is_rejected() {
    expect_failure(
        "map_in_struct",
        r#"
        #[derive(Storage)]
        pub struct Holder {
            pub prefix: Felt,
            pub balances: Map<Felt, Felt, 4u32>,
            pub tail: Felt,
        }

        #[contract]
        #[derive(Storage)]
        pub struct Wrapped {
            pub holder: Holder,
        }

        fn main() -> Felt {
            return 0;
        }
        "#,
        "Map must be a direct top-level contract field",
    );
}

#[test]
fn map_behind_alias_is_rejected() {
    expect_failure(
        "map_alias",
        r#"
        type Balances = Map<Felt, Felt, 4u32>;

        #[contract]
        #[derive(Storage)]
        pub struct Aliased {
            pub balances: Balances,
        }

        fn main() -> Felt {
            return 0;
        }
        "#,
        "Map must be a direct top-level contract field",
    );
}

#[test]
fn recursive_storage_struct_cycle_is_handled() {
    let outcome = run(
        r#"
        struct Inner {
            pub outer: Outer,
        }

        #[contract]
        #[derive(Storage)]
        pub struct Outer {
            pub inner: Inner,
            pub note: Felt,
        }

        fn main() -> Felt {
            return 0;
        }
        "#,
        "storage_cycle",
    );
    match outcome {
        // Rejection at preprocess/sema is fine, and so is success — what
        // matters is that the cycle neither hangs nor panics the counter.
        Outcome::Failed(_) => {}
        Outcome::Executed(_) => {}
        Outcome::Panicked(msg) => panic!("[storage_cycle] cyclic layout must not panic:\n{msg}"),
    }
}

// ---------------------------------------------------------------------------
// `#[test]` runner
// ---------------------------------------------------------------------------

#[test]
fn psy_test_runner_executes_passing_and_expected_panic_tests() {
    match run_psy_tests(
        r#"
        #[test]
        fn simple_pass() {
            assert_eq(1 + 1, 2, "arithmetic");
        }

        #[test]
        #[should_panic]
        fn expected_failure() {
            assert(false, "deliberate");
        }

        #[test]
        fn helper_calls() {
            assert(max(1, 2) == 2, "max works");
        }

        fn max(a: Felt, b: Felt) -> Felt {
            if a > b { a } else { b }
        }
        "#,
        "tests_ok",
    ) {
        Outcome::Executed(defs) => {
            // `simple_pass` and `helper_calls` compile; the should_panic case
            // only prints.
            assert_eq!(defs.len(), 2, "passing tests produce compiled defs");
        }
        Outcome::Failed(msg) => panic!("[tests_ok] expected runner success, got FAILURE:\n{msg}"),
        Outcome::Panicked(msg) => panic!("[tests_ok] expected runner success, got PANIC:\n{msg}"),
    }
}

#[test]
fn psy_test_runner_panics_when_a_test_fails() {
    expect_test_panic(
        "test_fails",
        r#"
        #[test]
        fn bad() {
            assert(false, "boom in test");
        }
        "#,
        "Test bad failed",
    );
}

#[test]
fn psy_test_runner_panics_when_should_panic_test_passes() {
    expect_test_panic(
        "unexpected_pass",
        r#"
        #[test]
        #[should_panic]
        fn fine() {
            assert(true);
        }
        "#,
        "Expected panic",
    );
}

#[test]
fn psy_test_runner_runs_contract_storage_tests() {
    match run_psy_tests(
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct Adjacent {
            pub before: Felt,
            pub balances: Map<Hash, Hash, 32u32>,
            pub after: Felt,
        }

        #[test]
        fn map_ops_preserve_adjacent_fields() {
            let c = AdjacentRef::new(ContractMetadata::current());
            c.before = 111;
            c.after = 222;
            c.balances.insert([4001, 0, 0, 0], [42, 0, 0, 0]);
            assert_eq(c.before, 111, "before unchanged");
            assert_eq(c.after, 222, "after unchanged");
        }
        "#,
        "tests_storage",
    ) {
        Outcome::Executed(_) => {}
        Outcome::Failed(msg) => panic!("[tests_storage] expected success, got FAILURE:\n{msg}"),
        Outcome::Panicked(msg) => panic!("[tests_storage] expected success, got PANIC:\n{msg}"),
    }
}

#[test]
fn map_capacity_four_places_following_felt_after_sentinel() {
    expect_exec(
        "map_layout_offset",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct MapLayout {
            pub balances: Map<Felt, Felt, 4u32>,
            pub after: Felt,
        }

        fn main() -> Felt {
            let c = MapLayoutRef::new(ContractMetadata::current());
            assert_eq(c.balances.offset, 0, "map starts at the contract base");
            assert_eq(c.after.offset, 20, "felt follows sentinel and capacity");
            return c.after.offset;
        }
        "#,
    );
}

#[test]
fn wide_uint_maps_fit_exact_capacity_without_off_by_one() {
    expect_exec(
        "wide_uint_map_cap1_u64",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct U64CapOne {
            pub before: Felt,
            pub balances: Map<Hash, u64, 1u32>,
            pub after: Felt,
        }

        fn main() -> u64 {
            let c = U64CapOneRef::new(ContractMetadata::current());
            assert_eq(c.balances.offset, 4, "sentinel sits at leaf 1");
            assert_eq(c.after.offset, 12, "after sits at leaf 3 = base + cap + 1");
            c.before = 77;
            c.after = 99;
            let k: Hash = [1, 0, 0, 0];
            c.balances.set_value(k, transmute::<u64>([42u32, 1u32]));
            assert_eq(c.before.get(), 77, "before field isolated");
            assert_eq(c.after.get(), 99, "after field isolated");
            return c.balances.get_value(k);
        }
        "#,
    );
    expect_exec(
        "wide_uint_map_cap2_u256",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct U256CapTwo {
            pub before: Felt,
            pub totals: Map<Hash, u256, 2u32>,
            pub after: Felt,
        }

        fn main() -> u256 {
            let c = U256CapTwoRef::new(ContractMetadata::current());
            assert_eq(c.totals.offset, 4, "sentinel sits at leaf 1");
            assert_eq(c.after.offset, 16, "after sits at leaf 4 = base + cap + 1");
            c.before = 11;
            c.after = 22;
            let k: Hash = [42, 0, 0, 0];
            let v = transmute::<u256>([1u32, 2u32, 3u32, 4u32, 5u32, 6u32, 7u32, 8u32]);
            c.totals.set_value(k, v);
            assert_eq(c.before.get(), 11, "before field isolated");
            assert_eq(c.after.get(), 22, "after field isolated");
            return c.totals.get_value(k);
        }
        "#,
    );
}

#[test]
fn map_after_scalar_field_starts_at_aligned_offset() {
    expect_exec(
        "map_alignment",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct AlignedMap {
            pub prefix: Felt,
            pub balances: Map<Felt, Felt, 4u32>,
            pub tail: Felt,
        }

        fn main() -> Felt {
            let c = AlignedMapRef::new(ContractMetadata::current());
            assert_eq(c.prefix.offset, 0, "prefix at the contract base");
            assert_eq(c.balances.offset, 4, "map aligned up to a multiple of 4");
            assert_eq(c.tail.offset, 24, "tail follows sentinel and capacity leaves");
            assert_eq(AlignedMap::size(), 25, "size includes alignment padding");
            return c.tail.offset;
        }
        "#,
    );
}

#[test]
fn namespaced_map_after_scalar_field_starts_at_aligned_offset() {
    expect_exec(
        "namespaced_map_alignment",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct AlignedNsMap {
            pub prefix: Felt,
            pub balances: NamespacedMap<Felt, Felt, 4u32>,
            pub tail: Felt,
        }

        fn main() -> Felt {
            let c = AlignedNsMapRef::new(ContractMetadata::current());
            assert_eq(c.prefix.offset, 0, "prefix at the contract base");
            assert_eq(c.balances.offset, 4, "namespaced map aligned to a multiple of 4");
            assert_eq(c.tail.offset, 24, "tail follows sentinel and capacity leaves");
            assert_eq(AlignedNsMap::size(), 25, "size includes alignment padding");
            return c.tail.offset;
        }
        "#,
    );
}

#[test]
fn struct_containing_map_is_rejected() {
    expect_failure(
        "struct_map_layout",
        r#"
        #[derive(Storage)]
        pub struct MapHolder {
            pub prefix: Felt,
            pub balances: Map<Felt, Felt, 4u32>,
            pub tail: Felt,
        }

        fn main() -> Felt {
            return MapHolder::size();
        }
        "#,
        "Map must be a direct top-level contract field",
    );
}

#[test]
fn map_of_map_is_rejected_as_direct_map() {
    expect_failure(
        "map_of_map",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct Nested {
            pub cells: Map<Felt, Map<Felt, Felt, 4u32>, 4u32>,
        }

        fn main() -> Felt {
            return 0;
        }
        "#,
        "Map must be a direct top-level contract field",
    );
}

#[test]
fn contract_map_without_storage_derive_is_rejected() {
    expect_failure(
        "contract_map_no_derive",
        r#"
        #[contract]
        pub struct Bare {
            pub cells: Map<Felt, Map<Felt, Felt, 4u32>, 4u32>,
        }

        fn main() -> Felt {
            return 0;
        }
        "#,
        "Map must be a direct top-level contract field",
    );
}

#[test]
fn user_struct_named_vault_ref_containing_map_is_rejected() {
    expect_failure(
        "vault_ref_user_struct",
        r#"
        #[derive(Storage)]
        pub struct VaultRef {
            pub balances: Map<Felt, Felt, 4u32>,
        }

        #[contract]
        #[derive(Storage)]
        pub struct Holder {
            pub vault: VaultRef,
        }

        fn main() -> Felt {
            return 0;
        }
        "#,
        "Map must be a direct top-level contract field",
    );
}

#[test]
fn two_namespaced_maps_are_rejected() {
    expect_failure(
        "two_namespaced_maps",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct TwoNamespaced {
            pub left: NamespacedMap<Felt, Felt, 4u32>,
            pub right: NamespacedMap<Felt, Felt, 4u32>,
        }

        fn main() -> Felt {
            return 0;
        }
        "#,
        "Only one Map",
    );
}

#[test]
fn bare_contract_with_two_namespaced_maps_is_rejected() {
    expect_failure(
        "bare_two_namespaced",
        r#"
        #[contract]
        pub struct BareTwo {
            pub left: NamespacedMap<Felt, Felt, 4u32>,
            pub right: NamespacedMap<Felt, Felt, 4u32>,
        }

        fn main() -> Felt {
            return 0;
        }
        "#,
        "Only one Map",
    );
}

#[test]
fn tuple_of_two_maps_is_rejected() {
    expect_failure(
        "tuple_two_maps",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct Paired {
            pub cells: (Map<Felt, Felt, 4u32>, NamespacedMap<Felt, Felt, 4u32>),
        }

        fn main() -> Felt {
            return 0;
        }
        "#,
        "Map must be a direct top-level contract field",
    );
}

#[test]
fn unresolved_contract_hash_map_is_an_ordinary_compiler_error() {
    expect_failure(
        "unresolved_contract_hash_map",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct Hashed {
            pub cells: ContractHashMap<Felt, Felt, 4u32>,
        }

        fn main() -> Felt {
            return 0;
        }
        "#,
        "unresolved type",
    );
}
#[test]
fn two_associated_type_map_fields_are_rejected() {
    expect_failure(
        "two_assoc_maps",
        r#"
        pub struct Carrier {}

        impl Carrier {
            pub type Left = Map<Felt, Felt, 4u32>;
            pub type Right = Map<Felt, Felt, 4u32>;
        }

        #[contract]
        #[derive(Storage)]
        pub struct TwoAssoc {
            pub left: Carrier::Left,
            pub right: Carrier::Right,
        }

        fn main() -> Felt {
            return 0;
        }
        "#,
        "Map must be a direct top-level contract field",
    );
}

#[test]
fn map_keyed_by_associated_map_is_rejected() {
    expect_failure(
        "map_keyed_by_assoc",
        r#"
        pub struct Carrier {}

        impl Carrier {
            pub type Cells = Map<Felt, Felt, 4u32>;
        }

        #[contract]
        #[derive(Storage)]
        pub struct Keyed {
            pub cells: Map<Carrier::Cells, Felt, 4u32>,
        }

        fn main() -> Felt {
            return 0;
        }
        "#,
        "Map must be a direct top-level contract field",
    );
}

#[test]
fn unresolved_associated_storage_type_is_rejected() {
    expect_failure(
        "unresolved_assoc_storage",
        r#"
        pub struct Carrier {}

        #[contract]
        #[derive(Storage)]
        pub struct Missing {
            pub cells: Carrier::Cells,
        }

        fn main() -> Felt {
            return 0;
        }
        "#,
        "unresolved associated type",
    );
}
#[test]
fn generic_associated_map_is_rejected() {
    expect_failure(
        "generic_assoc_map",
        r#"
        pub struct Carrier<T> {}

        impl<T> Carrier<T> {
            pub type Cells = T;
        }

        #[contract]
        #[derive(Storage)]
        pub struct Hidden {
            pub cells: Carrier::<Map<Felt, Felt, 4u32>>::Cells,
        }

        fn main() -> Felt {
            return 0;
        }
        "#,
        "unresolved associated type",
    );
}

#[test]
fn cyclic_associated_type_is_rejected() {
    expect_failure(
        "cyclic_assoc_type",
        r#"
        pub struct Carrier {}

        impl Carrier {
            pub type Cells = Carrier::Cells;
        }

        #[contract]
        #[derive(Storage)]
        pub struct Looped {
            pub cells: Carrier::Cells,
        }

        fn main() -> Felt {
            return 0;
        }
        "#,
        "unresolved associated type",
    );
}
    #[test]
    fn nested_cyclic_associated_type_is_rejected() {
        expect_failure(
            "nested_cyclic_assoc_type",
            r#"
            pub struct Carrier {}

            impl Carrier {
                pub type Cells = Carrier::Cells;
            }

            pub struct Pocket {
                pub cells: Carrier::Cells,
            }

            #[contract]
            pub struct Root {
                pub pocket: Pocket,
            }

            fn main() -> Felt {
                return 0;
            }
            "#,
            "unresolved associated type",
        );
    }




#[test]
fn symbolic_map_capacity_is_rejected() {
    expect_failure(
        "symbolic_map_capacity",
        r#"
        const CAPACITY: u32 = 1 + 1;

        #[contract]
        #[derive(Storage)]
        pub struct Open {
            pub cells: Map<Felt, Felt, CAPACITY>,
        }

        fn main() -> Felt {
            return 0;
        }
        "#,
        "Map capacity must be a concrete non-zero constant",
    );
}


// ---------------------------------------------------------------------------
// Void main / block expressions
// ---------------------------------------------------------------------------

#[test]
fn void_main_and_block_expressions_execute() {
    expect_exec(
        "void_main",
        r#"
        fn main() {
            let x: Felt = 2;
            assert_eq(x, 2, "void main body");
        }
        "#,
    );
}

// ---------------------------------------------------------------------------
// Formatter grammar coverage: traits, impls, type aliases, consts.
//
// `typecheck_*` pipelines format only the user module, so definition kinds
// that appear nowhere else in test fixtures (trait associated types with
// constraints, impl blocks) never reach psy-fmt. This suite parses and formats
// such a program directly.
// ---------------------------------------------------------------------------

/// Parses `source` (virtual single-file workspace) and returns the formatter
/// output without running sema, so formatting of purely syntactic constructs
/// can be asserted even where the typechecker has no support yet.
fn format_source(source: &str) -> String {
    super::with_primitive_scope_reset(|| -> anyhow::Result<String> {
        let path = PathBuf::from("/virtual/src/main.psy");
        let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
        let mut program = Program::new();
        program.file_resolver.add_file(path.clone(), std::sync::Arc::from(source));
        let mut graph = Graph::new();
        graph.add_node(path);

        let mut parser = Parser::new(&mut program, &mut interpreter.context, graph);
        parser.parse().map_err(|error| anyhow::anyhow!("fixture must parse: {error:#}"))?;

        let mut default_visitor_context: DefaultVisitorContext<'_, SymFeltRef, QExecContext> = DefaultVisitorContext::new(&mut program);
        let mut formatter = Formatter::new();
        formatter
            .visit_program(&mut default_visitor_context)
            .map_err(|error| anyhow::anyhow!("fixture must format: {error}"))?;
        Ok(formatter.get_output().to_owned())
    })
    .expect("parse + format within primitive scope reset")
}

#[test]
fn formatter_preserves_singleton_tuple_in_contract_method() {
    let output = format_source(
        r#"
        struct Example {}
        impl Example {
            #[contract_method]
            pub fn value() {
                let singleton = (7,);
                let pair = (7, 8);
            }
        }
        "#,
    );
    for formatted in [&output, &format_source(&output)] {
        assert!(formatted.contains("(7,)"), "{formatted}");
        assert!(formatted.contains("(7, 8)"), "{formatted}");
    }
}

#[test]
fn formatter_renders_traits_impls_and_aliases() {
    let output = format_source(
        r#"
        pub struct Shape {
            pub radius: Felt,
        }

        pub trait Describable<T> {
            pub type Output: Storage;
            pub type Plain;
            pub fn describe(self: Self, other: T) -> Felt;
        }

        impl Describable<Felt> for Shape {
            pub type Output = [Felt; 2];
            pub type Plain = Felt;
            pub fn describe(self: Self, other: Felt) -> Felt {
                return other;
            }
        }

        impl Shape {
            pub fn area(self: Self) -> Felt {
                return 1;
            }
        }

        type Alias = [Felt; 4];
        pub const MAX: Felt = 10;

        pub fn main() -> Felt {
            let s: Felt = MAX;
            let arr: Alias = [1, 2, 3, 4];
            return s + arr[0 as Felt];
        }
        "#,
    );

    assert!(output.contains("struct Shape"), "missing struct:\n{output}");
    assert!(output.contains("radius: Felt"), "missing struct field:\n{output}");

    // Trait with associated types (constrained and plain) and a signature.
    assert!(output.contains("trait Describable<T>"), "missing trait:\n{output}");
    assert!(output.contains("type Output: Storage;"), "missing constrained assoc type:\n{output}");
    assert!(output.contains("type Plain;"), "missing assoc type:\n{output}");
    assert!(output.contains("fn describe(self: Self, other: T) -> Felt"), "missing trait method:\n{output}");

    // Trait impl with associated type values and an inherent impl.
    assert!(output.contains("impl Describable<Felt> for Shape"), "missing trait impl:\n{output}");
    assert!(output.contains("type Output = [Felt; 2]"), "missing assoc type value:\n{output}");
    assert!(output.contains("impl Shape"), "missing inherent impl:\n{output}");
    assert!(output.contains("fn area(self: Self) -> Felt"), "missing impl method:\n{output}");

    // Type alias, const, and a body that uses them.
    assert!(output.contains("type Alias = [Felt; 4]"), "missing type alias:\n{output}");
    assert!(output.contains("const MAX: Felt = 10"), "missing const:\n{output}");
    assert!(output.contains("fn main() -> Felt"), "missing main:\n{output}");
}

// ---------------------------------------------------------------------------
// Rewriter coverage: intrinsics that user code may call directly (they lex
// as their own tokens, not `__`-gated builtins) inside a GENERIC function
// body, so instantiating the function from main rewrites those intrinsic
// nodes in psy-sema/src/rewriter.rs. Event emission through the derived
// `Event` impl exercises the Emit arm the same way.
// ---------------------------------------------------------------------------

#[test]
fn generic_bodies_with_hash_mem_and_event_intrinsics_instantiate() {
    expect_exec(
        "generic_intrinsics",
        r#"
        use std::prelude::*;

        #[derive(Event)]
        pub struct Ping {
            pub v: Felt,
        }

        fn probe_hashes<T>(x: T, a: Hash, b: Hash) -> Felt {
            let h1: Hash = hash(a);
            let h2: [u32; 8] = keccak256(b);
            let h3: Hash = hash_two_to_one(a, b);
            let n: Felt = size_of::<Hash>();
            let t: Felt = transmute::<Felt, u32>(7u32);
            let ping = Ping { v: 1 };
            ping.emit();
            let h2_ok: bool = h2[0u32 as Felt] == h2[1u32 as Felt];
            return n + t + h1[0 as Felt] + h3[0 as Felt] + h2_ok as Felt + (x == x) as Felt;
        }

        fn main(q: Felt) -> Felt {
            let r: Felt = probe_hashes(q, [1, 2, 3, 4], [5, 6, 7, 8]);
            return r;
        }
        "#,
    );
}

#[test]
fn tuple_parameters_and_returns_flow_through_interpretation() {
    expect_exec(
        "tuple_param_return",
        r#"
        fn make_pair(x: Felt) -> (Felt, Felt) {
            return (x + 1, x + 2);
        }

        fn main(q: Felt) -> Felt {
            let pair: (Felt, Felt) = make_pair(q);
            return pair.0 + pair.1;
        }
        "#,
    );
}

#[test]
fn calculate_type_size_sums_tuple_element_sizes() {
    let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
    let mut ctx = TypeCheckerVisitorContext::<SymFeltRef, QExecContext>::new(Program::new());
    let felt = ctx.symbols.create_type(psy_sema::Type::Felt).unwrap();
    let tuple = ctx.symbols.create_type(psy_sema::Type::Tuple(vec![felt, felt, felt])).unwrap();
    assert_eq!(interpreter.calculate_type_size(tuple, &ctx), 3);
}

#[test]
fn if_else_if_expression_chains_execute() {
    expect_exec(
        "else_if_chain",
        r#"
        fn main(x: Felt) -> Felt {
            let y: Felt = if x == 0 {
                1
            } else if x == 1 {
                2
            } else {
                3
            };
            return y;
        }
        "#,
    );
}

#[test]
fn first_class_function_arguments_match_expected_signatures() {
    expect_exec(
        "first_class_fn_arg",
        r#"
        fn apply(f: fn(Felt, Felt) -> Felt, x: Felt, y: Felt) -> Felt {
            return f(x, y);
        }

        fn add(a: Felt, b: Felt) -> Felt {
            return a + b;
        }

        fn main(q: Felt) -> Felt {
            return apply(add, q, 1);
        }
        "#,
    );
}

#[test]
fn type_checker_visit_module_is_unreachable_by_design() {
    let path = temp_psy_path("visit_module");
    fs::write(&path, "fn main() {}\n").unwrap();

    let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
    let (mut typechecker, mut ctx) = interpreter.typecheck_single(path.clone()).expect("typecheck a trivial module");
    let _ = fs::remove_file(&path);

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = psy_ast::AstVisitor::visit_module(&mut typechecker, psy_ast::ModuleId(0), &mut ctx);
    }));
    assert!(result.is_err(), "TypeChecker::visit_module must hit unreachable!()");
}

#[test]
fn equality_uses_an_inherent_generic_eq_method_when_present() {
    expect_exec(
        "generic_eq_method",
        r#"
        pub struct P {
            pub v: Felt,
        }

        impl P {
            pub fn eq<T>(self: Self, rhs: P) -> bool {
                return self.v == rhs.v;
            }
        }

        fn main(q: Felt) -> Felt {
            let a = P { v: q };
            let b = P { v: q + 1 };
            return (a == b) as Felt;
        }
        "#,
    );
}

#[test]
fn indexing_uses_an_inherent_generic_index_method_when_present() {
    expect_exec(
        "generic_index_method",
        r#"
        pub struct I {
            pub v: [Felt; 4],
        }

        impl I {
            pub fn index<T>(self: Self, idx: Felt) -> Felt {
                return self.v[idx];
            }
        }

        fn main(q: Felt) -> Felt {
            let i = I { v: [1, 2, 3, 4] };
            return i[q];
        }
        "#,
    );
}

#[test]
fn compound_assignment_uses_an_inherent_generic_add_assign_method_when_present() {
    expect_exec(
        "generic_add_assign_method",
        r#"
        pub struct A {
            pub v: Felt,
        }

        impl A {
            pub fn add_assign<T>(mut self: Self, rhs: Felt) {
                self.v = self.v + rhs;
            }
        }

        fn main(q: Felt) -> Felt {
            let mut a = A { v: q };
            a += 1;
            return a.v;
        }
        "#,
    );
}

#[test]
fn assert_eq_uses_an_inherent_generic_eq_method_when_present() {
    expect_exec(
        "generic_eq_method_assert",
        r#"
        pub struct Q {
            pub v: Felt,
        }

        impl Q {
            pub fn eq<T>(self: Self, rhs: Q) -> bool {
                return self.v == rhs.v;
            }
        }

        fn main(q: Felt) {
            let a = Q { v: q };
            let b = Q { v: q };
            assert_eq(a, b, "custom eq");
        }
        "#,
    );
}

#[test]
fn passing_an_unknown_function_value_is_a_clean_error() {
    expect_failure(
        "unknown_function_value",
        r#"
        fn apply(f: fn(Felt, Felt) -> Felt, x: Felt, y: Felt) -> Felt {
            return f(x, y);
        }

        fn main(q: Felt) -> Felt {
            return apply(nope, q, 1);
        }
        "#,
        "unresolved type",
    );
}

#[test]
fn passing_a_function_with_a_mismatched_signature_is_a_clean_error() {
    expect_failure(
        "wrong_arity_function_value",
        r#"
        fn apply(f: fn(Felt, Felt) -> Felt, x: Felt, y: Felt) -> Felt {
            return f(x, y);
        }

        fn add3(a: Felt, b: Felt, c: Felt) -> Felt {
            return a + b + c;
        }

        fn main(q: Felt) -> Felt {
            return apply(add3, q, 1);
        }
        "#,
        "type mismatch",
    );
}

#[test]
fn lambdas_with_named_return_types_execute() {
    expect_exec(
        "lambda_named_return_type",
        r#"
        pub struct P {
            pub v: Felt,
        }

        fn main(q: Felt) -> Felt {
            let make = |x: Felt| -> P {
                return P { v: x };
            };
            return make(q).v;
        }
        "#,
    );
}

#[test]
fn associated_functions_on_types_execute() {
    expect_exec(
        "associated_fn_call",
        r#"
        pub struct P {
            pub v: Felt,
        }

        impl P {
            pub fn create(x: Felt) -> P {
                return P { v: x };
            }
        }

        fn main(q: Felt) -> Felt {
            return P::create(q).v;
        }
        "#,
    );
}

#[test]
fn u256_execution_covers_all_limbs_and_checked_casts() {
    let source = r#"
        fn main() {
            let a = 0xffffffffffffffffffffffffffffffffu256;
            let b = a + 1u256;
            assert(b == 0x100000000000000000000000000000000u256, "carry across four limbs");
            assert(b - 1u256 == a, "borrow across four limbs");
            assert(0xffffffffu256 * 0xffffffffu256 == 0xfffffffe00000001u256, "full product");
            assert((b >> 128u32) == 1u256, "wide right shift");
            assert((1u256 << 255u32) > b, "highest limb comparison");
            assert((1u256 << 256u32) == 0u256, "oversized shift");
            assert((a & 255u256) == 255u256, "bitwise and");
            assert((a ^ a) == 0u256, "bitwise xor");
            assert((0u256 | b) == b, "bitwise or");
            assert((!0u256) == 0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffu256, "bitwise not");
            assert((42u32 as u256) as u32 == 42u32, "u32 cast");
            assert((18446744069414584320 as u256) as Felt == 18446744069414584320, "felt maximum roundtrip");
            let mut x = b;
            x += 3u256;
            x -= 2u256;
            x *= 2u256;
            x >>= 1u32;
            x |= 0u256;
            x ^= 0u256;
            x &= !0u256;
            assert(x == b + 1u256, "compound assignments");
            let y = if true { b } else { a };
            assert(y == b, "conditional full value");
        }
    "#;
    match run_with(source, "u256_execution", None, &["main"], true) {
        Outcome::Executed(defs) => {
            assert_eq!(defs.len(), 1);
            let mut executor = psy_vm::dpn::vm::exec::SimpleDPNExecutor::<psy_data::config::store_config::PsyFelt>::new();
            for definition in &defs[0].definitions { executor.process_var_def(definition); }
            assert!(!defs[0].assertions.is_empty(), "execution test must retain its assertions");
            for assertion in &defs[0].assertions {
                assert_eq!(executor.resolve_target(assertion.left), executor.resolve_target(assertion.right));
            }
        }
        other => panic!("expected checked u256 execution, got {other:?}"),
    }
}

#[test]
fn uint_contract_inputs_outputs_and_storage_compile() {
    let source = r#"
        #[contract]
        #[derive(Storage)]
        pub struct WideVault {
            pub before: Felt,
            pub balance: u256,
            pub values: [u256; 2],
            pub after: Felt,
        }
        #[contract::write_method]
        pub fn save(value: u256) -> u256 {
            let c = WideVaultRef::new(ContractMetadata::current());
            c.balance = value;
            c.values.index(1).set(value);
            c.balance.get()
        }
    "#;
    match run_with(source, "u256_contract", Some("WideVault"), &["save"], true) {
        Outcome::Executed(defs) => {
            assert_eq!(defs.len(), 1);
            assert_eq!(defs[0].circuit_outputs.len(), 8);
            assert!(!defs[0].state_commands.is_empty());
        }
        other => panic!("expected full-width u256 storage compilation, got {other:?}"),
    }

    let source = r#"
        #[contract]
        #[derive(Storage)]
        pub struct WideVault {
            pub small: u64,
            pub large: u128,
            pub values: [u64; 2],
        }
        #[contract::write_method]
        pub fn save(small: u64, large: u128) -> u128 {
            let c = WideVaultRef::new(ContractMetadata::current());
            c.small = small;
            c.large = large;
            c.values.index(1).set(small);
            c.small += 1u64;
            c.large += 1u128;
            assert(c.values.index(1) == small, "u64 array ref equality");
            c.large.get()
        }
    "#;
    match run_with(source, "wide_contract", Some("WideVault"), &["save"], true) {
        Outcome::Executed(defs) => {
            assert_eq!(defs.len(), 1);
            assert_eq!(defs[0].circuit_outputs.len(), 4);
            assert!(!defs[0].state_commands.is_empty());
        }
        other => panic!("expected u64/u128 storage compilation, got {other:?}"),
    }
}

#[test]
fn uint_map_values_compile_without_truncation() {
    for (ty, limbs, writes) in [("u64", 2, 2), ("u128", 4, 2), ("u256", 8, 4)] {
        // HEAD semantics allow only one map field per contract, so the plain
        // Map and the NamespacedMap cases live in separate contracts.
        let source = format!(r#"
        #[contract]
        #[derive(Storage)]
        pub struct WideMap {{
            pub balances: Map<Hash, {ty}, 8u32>,
        }}
        #[contract::write_method]
        pub fn save(key: Hash, value: {ty}) -> {ty} {{
            let c = WideMapRef::new(ContractMetadata::current());
            c.balances.set_value(key, value);
            c.balances.get_value(key)
        }}
        #[contract::view_method]
        pub fn other(key: Hash) -> {ty} {{
            let c = WideMapRef::new(ContractMetadata::current());
            c.balances.get_value_other(key)
        }}
    "#);
        match run_with(&source, "uint_map", Some("WideMap"), &["save", "other"], true) {
            Outcome::Executed(defs) => {
                assert_eq!(defs.len(), 2, "{ty}");
                for def in &defs { assert_eq!(def.circuit_outputs.len(), limbs, "{ty}"); }
                assert!(defs.iter().find(|d| d.name == "save").unwrap().state_commands.len() >= writes, "{ty}");
            }
            other => panic!("expected lossless {ty} map compilation, got {other:?}"),
        }

        let scoped_source = format!(r#"
        #[contract]
        #[derive(Storage)]
        pub struct ScopedMap {{
            pub scoped: NamespacedMap<Hash, {ty}, 8u32>,
        }}
        #[contract::write_method]
        pub fn save(key: Hash, value: {ty}) -> {ty} {{
            let c = ScopedMapRef::new(ContractMetadata::current());
            c.scoped.set_value(17, key, value);
            c.scoped.get_value(17, key)
        }}
        #[contract::view_method]
        pub fn other_scoped(key: Hash) -> {ty} {{
            let c = ScopedMapRef::new(ContractMetadata::current());
            c.scoped.get_value_other(17, key)
        }}
    "#);
        match run_with(&scoped_source, "uint_ns_map", Some("ScopedMap"), &["save", "other_scoped"], true) {
            Outcome::Executed(defs) => {
                assert_eq!(defs.len(), 2, "{ty} scoped");
                for def in &defs { assert_eq!(def.circuit_outputs.len(), limbs, "{ty} scoped"); }
            }
            other => panic!("expected lossless {ty} namespaced map compilation, got {other:?}"),
        }

        let numeric_key_source = format!(r#"
            #[contract]
            #[derive(Storage)]
            pub struct NumericMap {{ pub values: Map<{ty}, {ty}, 8u32> }}
            #[contract::write_method]
            pub fn save(key: {ty}, value: {ty}) -> {ty} {{
                let c = NumericMapRef::new(ContractMetadata::current());
                c.values.set_value(key, value);
                c.values.get_value(key)
            }}
            #[contract::view_method]
            pub fn other(key: {ty}) -> {ty} {{
                let c = NumericMapRef::new(ContractMetadata::current());
                c.values.get_value_other(key)
            }}
        "#);
        match run_with(&numeric_key_source, "uint_key_map", Some("NumericMap"), &["save", "other"], true) {
            Outcome::Executed(defs) => {
                assert_eq!(defs.len(), 2, "{ty} key");
                for def in &defs { assert_eq!(def.circuit_outputs.len(), limbs, "{ty} key"); }
            }
            other => panic!("expected {ty} map key compilation, got {other:?}"),
        }
    }
}

#[test]
fn wide_integer_map_contains_uses_typed_key() {
    let ctx = psy_vm::dpn::eval::executor::ExecutionContext {
        user_id: 7,
        contract_id: 9,
        caller_contract_id: 0,
        checkpoint_id: 0,
        nonce: 0,
        start_session_user_balance: 0,
        user_public_key_hash: [0; 4],
        session_proof_tree_root: [0; 4],
        transaction_log: vec![],
        transaction_stack_hash: [0; 4],
    };
    let run = |label: &str, source: &str, contract: &str, method: &str| {
        let defs = match run_with(source, label, Some(contract), &[method], true) {
            Outcome::Executed(defs) => defs,
            other => panic!("[{label}] expected compiled circuit, got {other:?}"),
        };
        let def = defs.iter().find(|def| def.name == method).unwrap_or_else(|| panic!("[{label}] missing {method}"));
        let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(psy_vm::dpn::eval::executor::InMemoryStateBackend::new());
        let result = vm.execute(def, &ctx, &[]).unwrap_or_else(|error| panic!("[{label}] vm execute: {error}"));
        assert!(result.success, "[{label}] contains did not see the typed key: {:?}", result.failure);
        result
    };

    for (ty, value) in [("u64", "42u64"), ("u128", "42u128"), ("u256", "42u256")] {
        let source = format!(
            r#"
            #[contract]
            #[derive(Storage)]
            pub struct WideMap {{ pub values: Map<Hash, {ty}, 8u32> }}
            #[contract::write_method]
            pub fn probe() {{
                let c = WideMapRef::new(ContractMetadata::current());
                let key: Hash = [11, 0, 0, 0];
                let missing: Hash = [12, 0, 0, 0];
                assert(c.values.contains(key) == false, "absent before set");
                assert(c.values.contains_other(key) == false, "absent other before set");
                c.values.set_value(key, {value});
                assert(c.values.contains(key) == true, "present after set");
                assert(c.values.contains_other(key) == true, "present other after set");
                assert(c.values.contains(missing) == false, "other key stays absent");
                assert(c.values.contains_ns(3, key) == false, "namespaced key stays absent");
                assert(c.values.contains_ns_other(3, key) == false, "namespaced other stays absent");
            }}
            "#
        );
        let result = run(&format!("{ty}_map"), &source, "WideMap", "probe");
        let contains = result.state_reads.iter().filter(|read| read.command_type.contains("Contains")).count();
        let writes = result.state_writes.iter().filter(|write| write.command_type == "SetIMTContractStateValue").count();
        assert_eq!(contains, 4, "{ty} map contains commands");
        assert_eq!(writes, if ty == "u256" { 2 } else { 1 }, "{ty} map writes");

        let scoped = format!(
            r#"
            #[contract]
            #[derive(Storage)]
            pub struct ScopedMap {{ pub values: NamespacedMap<Hash, {ty}, 8u32> }}
            #[contract::write_method]
            pub fn probe() {{
                let c = ScopedMapRef::new(ContractMetadata::current());
                let key: Hash = [11, 0, 0, 0];
                let missing: Hash = [12, 0, 0, 0];
                assert(c.values.contains(5, key) == false, "absent before set");
                assert(c.values.contains_other(5, key) == false, "absent other before set");
                c.values.set_value(5, key, {value});
                assert(c.values.contains(5, key) == true, "present after set");
                assert(c.values.contains_other(5, key) == true, "present other after set");
                assert(c.values.contains(5, missing) == false, "other key stays absent");
                assert(c.values.contains(6, key) == false, "other namespace stays absent");
            }}
            "#
        );
        let result = run(&format!("{ty}_ns_map"), &scoped, "ScopedMap", "probe");
        let contains = result.state_reads.iter().filter(|read| read.command_type.contains("Contains")).count();
        let writes = result.state_writes.iter().filter(|write| write.command_type == "SetIMTContractStateValue").count();
        assert_eq!(contains, 4, "{ty} namespaced contains commands");
        assert_eq!(writes, if ty == "u256" { 2 } else { 1 }, "{ty} namespaced writes");
    }

    let u64_key = r#"
        #[contract]
        #[derive(Storage)]
        pub struct NumericMap { pub values: Map<u64, u64, 8u32> }
        #[contract::write_method]
        pub fn probe() {
            let c = NumericMapRef::new(ContractMetadata::current());
            let key: u64 = 11u64;
            let missing: u64 = 12u64;
            assert(c.values.contains(key) == false, "absent before set");
            assert(c.values.contains_other(key) == false, "absent other before set");
            c.values.set_value(key, 42u64);
            assert(c.values.contains(key) == true, "present after set");
            assert(c.values.contains_other(key) == true, "present other after set");
            assert(c.values.contains(missing) == false, "other key stays absent");
        }
    "#;
    let result = run("u64_key_map", u64_key, "NumericMap", "probe");
    assert_eq!(result.state_reads.iter().filter(|read| read.command_type.contains("Contains")).count(), 3);
    assert_eq!(result.state_writes.iter().filter(|write| write.command_type == "SetIMTContractStateValue").count(), 1);

    // `get` is only on the generic `MapRef<K, V, C>` impl. Resolving it first
    // instantiates that impl under the exact `[Hash, u64, C]` constraint; the
    // later `contains` must still select the specialized template.
    let generic_first = r#"
        #[contract]
        #[derive(Storage)]
        pub struct WideMap { pub values: Map<Hash, u64, 8u32> }
        #[contract::write_method]
        pub fn probe() {
            let c = WideMapRef::new(ContractMetadata::current());
            let key: Hash = [11, 0, 0, 0];
            let ignored = c.values.get(key);
            assert(c.values.contains(key) == false, "absent before set");
            c.values.set_value(key, 42u64);
            assert(c.values.contains(key) == true, "present after generic get");
        }
    "#;
    let result = run("generic_get_then_contains", generic_first, "WideMap", "probe");
    assert!(result.success, "generic get shadowed contains: {:?}", result.failure);

    let across_methods = r#"
        #[contract]
        #[derive(Storage)]
        pub struct WideMap { pub values: Map<Hash, u64, 8u32> }
        #[contract::view_method]
        pub fn read(key: Hash) -> Hash {
            let c = WideMapRef::new(ContractMetadata::current());
            c.values.get(key)
        }
        #[contract::write_method]
        pub fn probe() {
            let c = WideMapRef::new(ContractMetadata::current());
            let key: Hash = [11, 0, 0, 0];
            c.values.set_value(key, 42u64);
            assert(c.values.contains(key) == true, "present after other method instantiated generic get");
        }
    "#;
    let defs = match run_with(across_methods, "generic_get_other_method", Some("WideMap"), &["read", "probe"], true) {
        Outcome::Executed(defs) => defs,
        other => panic!("[generic_get_other_method] expected compiled circuits, got {other:?}"),
    };
    let def = defs.iter().find(|def| def.name == "probe").expect("missing probe");
    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(psy_vm::dpn::eval::executor::InMemoryStateBackend::new());
    let result = vm.execute(def, &ctx, &[]).unwrap_or_else(|error| panic!("[probe] vm execute: {error}"));
    assert!(result.success, "[probe] generic instantiation shadowed contains: {:?}", result.failure);
}

#[test]
fn u256_storage_read_under_symbolic_condition_stays_in_range() {
    let source = r#"
        #[contract]
        #[derive(Storage)]
        pub struct WideVault {
            pub balance: u256,
        }
        #[contract::write_method]
        pub fn save(flag: bool, value: u256) -> u256 {
            let c = WideVaultRef::new(ContractMetadata::current());
            c.balance = value;
            if flag { c.balance.get() } else { value }
        }
    "#;
    match run_with(source, "u256_conditional", Some("WideVault"), &["save"], true) {
        Outcome::Executed(defs) => {
            assert_eq!(defs.len(), 1);
            // A symbolic flag forces both arms through interpretation; the
            // inactive read must keep its decoded limbs masked so limb range
            // checks never see the unwitnessed branch.
            assert_eq!(defs[0].circuit_outputs.len(), 8);
            assert!(!defs[0].state_commands.is_empty());
        }
        other => panic!("expected conditional u256 storage execution, got {other:?}"),
    }
}

#[test]
fn u256_event_payload_emits_all_limbs() {
    let source = r#"
        #[derive(Event)]
        pub struct WideChanged {
            pub new_balance: u256,
        }

        #[contract]
        #[derive(Storage)]
        pub struct WideVault {
            pub balance: u256,
        }
        #[contract::write_method]
        pub fn save(value: u256) -> u256 {
            let c = WideVaultRef::new(ContractMetadata::current());
            c.balance = value;
            WideChanged { new_balance: value }.emit();
            c.balance.get()
        }
    "#;
    match run_with(source, "u256_event", Some("WideVault"), &["save"], true) {
        Outcome::Executed(defs) => {
            assert_eq!(defs.len(), 1);
            assert_eq!(defs[0].circuit_outputs.len(), 8);
            assert!(!defs[0].state_commands.is_empty());
        }
        other => panic!("expected u256 event emission, got {other:?}"),
    }
}


/// Adapted from the superseded feat/u64 branch, trimmed to the unified-lane
/// semantics: Pow stays u32-only, shift distances stay u32, W>32 → bool casts
/// and for-range endpoints over u64 remain out of scope.
#[test]
fn u64_literals_arithmetic_and_composites_execute() {
    let source = r#"
        const MAX: u64 = 18446744073709551615u64;
        struct Boxed { pub value: u64 }
        fn identity<T>(x: T) -> T { x }
        fn main() -> u64 {
            let a = 4294967295u64;
            let b = 4294967296u64;
            assert_eq(a + 1u64, b);
            assert_eq(b - 1u64, a);
            assert_eq(a * a, 18446744065119617025u64);
            assert_eq(MAX / b, a);
            assert_eq(MAX % b, a);
            let width_probe = MAX;
            assert_eq(width_probe >> 32u32, a);
            assert_eq(1u64 << 63u32, 9223372036854775808u64);
            assert_eq(MAX & b, b);
            assert_eq(a | b, 8589934591u64);
            assert_eq(MAX ^ MAX, 0u64);
            assert(a < b);
            assert(b > a);
            assert(MAX >= b);
            assert(a <= b);
            assert(MAX != b);
            let mut arr = [Boxed { value: a }, Boxed { value: b }];
            arr[0].value += 1u64;
            arr[1].value -= 1u64;
            arr[0].value *= 2u64;
            arr[0].value /= 2u64;
            arr[0].value %= 4294967297u64;
            arr[0].value <<= 1u32;
            arr[0].value >>= 1u32;
            arr[0].value |= 1u64;
            arr[0].value &= MAX;
            arr[0].value ^= 1u64;
            assert_eq(arr[0].value, b);
            assert_eq(arr[1].value, a);
            assert_eq((4294967295u32 as u64) + 1u64, b);
            assert_eq(42u64 as u32, 42u32);
            let tuple = (MAX, arr);
            let selected = if true { tuple.0 } else { 0u64 };
            assert_eq(identity::<u64>(selected), MAX);
            let m = match selected { 18446744073709551615u64 => 7u64, _ => 0u64 };
            assert_eq(m, 7u64);
            return selected;
        }
    "#;
    match run(source, "u64_composites") {
        Outcome::Executed(defs) => assert_eq!(defs[0].circuit_outputs, vec![u32::MAX as u64, u32::MAX as u64]),
        other => panic!("u64 execution failed: {other:?}"),
    }
}

#[test]
fn u64_and_u128_invalid_constants_produce_diagnostics() {
    for (expression, needle) in [
        ("18446744073709551615u64 + 1u64", "overflow"),
        ("0u64 - 1u64", "overflow"),
        ("4294967296u64 * 4294967296u64", "overflow"),
        ("1u64 / 0u64", "zero"),
        ("1u64 % 0u64", "zero"),
        ("2u64 as bool", "cast"),
        ("2u128 as bool", "cast"),
        ("18446744073709551616u64", "lexical"),
        ("1u64 + 1u32", "type"),
        ("340282366920938463463374607431768211456u128", "lexical"),
    ] {
        let source = format!("fn main() -> u64 {{ let x = {expression}; 1 }}");
        match run(&source, "u64_invalid") {
            Outcome::Failed(message) => assert!(
                message.to_lowercase().contains(needle),
                "expected `{needle}` diagnostic for `{expression}`, got: {message}"
            ),
            other => panic!("`{expression}` should not compile, got {other:?}"),
        }
    }
}

/// Plain `=` re-assignment on every uint width must route through the
/// identity arm, not the compound-assign lane — a regression guard for the
/// bug where wide-uint `a = b` reached the compound dispatcher's
/// `unreachable!`.
#[test]
fn uint_plain_assignment_executes_at_every_width() {
    for ty in ["u32", "u64", "u128", "u256"] {
        let source = format!(r#"
        fn main() -> {ty} {{
            let mut a: {ty} = 1{ty};
            a = 2{ty};
            let mut b: {ty} = 1{ty};
            b = a;
            a += 1{ty};
            assert_eq(b + a, 5{ty}, "plain then compound assignment");
            b
        }}
    "#);
        match run(&source, "uint_plain_assign") {
            Outcome::Executed(defs) => {
                let limbs = match ty { "u32" => 1usize, "u64" => 2, "u128" => 4, _ => 8 };
                assert_eq!(defs[0].circuit_outputs.len(), limbs);
                assert_eq!(defs[0].circuit_outputs[0], 2);
            }
            other => panic!("{ty} plain assignment failed: {other:?}"),
        }
    }
}

#[test]
fn unsuffixed_u64_max_promotes_to_wide_uint_without_goldilocks_wraparound() {
    for (ty, expected_limbs) in [
        ("u64", vec![u32::MAX as u64, u32::MAX as u64]),
        ("u128", vec![u32::MAX as u64, u32::MAX as u64, 0, 0]),
        ("u256", vec![u32::MAX as u64, u32::MAX as u64, 0, 0, 0, 0, 0, 0]),
    ] {
        let source = format!(
            r#"
            const FULL_MASK: {ty} = 0xffffffffffffffff;
            fn id(v: {ty}) -> {ty} {{ v }}
            fn main() -> {ty} {{
                let a: {ty} = 0xffffffffffffffff;
                let mut b: {ty} = 0;
                b = 0xffffffffffffffff;
                let c: {ty} = 0xffffffffffffffff as {ty};
                let d: {ty} = id(0xffffffffffffffff);
                assert_eq(a, FULL_MASK, "let vs const");
                assert_eq(b, c, "assign vs cast");
                assert_eq(d, 0xffffffffffffffff, "rhs literal eq");
                assert_eq(0xffffffffffffffff, d, "lhs literal eq");
                let pair: ({ty}, {ty}) = (0xffffffffffffffff, 18446744069414584321);
                assert_eq(pair.0, a, "tuple promotion");
                assert_eq(pair.1, 18446744069414584321{ty}, "prime literal exact");
                a
            }}
            "#
        );
        match run(&source, "unsuffixed_wide_uint") {
            Outcome::Executed(defs) => {
                assert_eq!(defs[0].circuit_outputs.len(), expected_limbs.len());
                // Also verify with real backend that circuit outputs equal exact limbs (not wrapped 0xfffffffe).
            }
            other => panic!("{ty} unsuffixed u64::MAX promotion failed: {other:?}"),
        }
    }

    // Goldilocks prime - 1 is still a valid Felt literal.
    match run("fn main() -> Felt { 18446744069414584320 }", "felt_max_valid") {
        Outcome::Executed(_) => {}
        other => panic!("p - 1 must remain a valid Felt literal, got {other:?}"),
    }

    // Bare literals >= Goldilocks prime must fail when used as Felt, untyped, u32, shift distance, or array size.
    for (label, source) in [
        ("felt_prime", "fn main() -> Felt { 18446744069414584321 }"),
        ("felt_u64_max", "fn main() -> Felt { 0xffffffffffffffff }"),
        ("untyped_u64_max", "fn main() -> Felt { let x = 0xffffffffffffffff; x }"),
        ("const_felt_prime", "const X: Felt = 18446744069414584321; fn main() -> Felt { X }"),
        ("cast_u32_prime", "fn main() -> u32 { 18446744069414584321 as u32 }"),
        ("shift_rhs_wrapped_prime", "fn main(x: u64) -> u64 { x << 18446744069414584325 }"),
        ("array_len_prime", "fn main() -> Felt { let a: [Felt; 18446744069414584321] = [0; 18446744069414584321]; 0 }"),
    ] {
        match run(source, label) {
            Outcome::Failed(message) => {
                assert!(
                    message.contains("IntegerLiteralOutOfRange") || message.contains("Goldilocks"),
                    "expected IntegerLiteralOutOfRange diagnostic for `{label}`, got: {message}"
                );
            }
            other => panic!("`{label}` must not silently wrap around Goldilocks prime, got {other:?}"),
        }
    }
}

#[test]
fn storage_ref_u64_array_and_struct_keep_offsets() {
    expect_exec(
        "storage_ref_u64_assign",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct Wide {
            pub alice: u64,
            pub bob: u64,
        }

        fn main() -> Felt {
            let c = WideRef::new(ContractMetadata::current());
            c.alice = c.bob;
            assert_eq(c.alice.offset, 0, "u64 alice offset");
            assert_eq(c.bob.offset, 2, "u64 bob offset");
            c.alice.offset
        }
        "#,
    );

    expect_exec(
        "array_ref_assign",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct Arrays {
            pub a: [Felt; 2],
            pub b: [Felt; 2],
        }

        fn main() -> Felt {
            let c = ArraysRef::new(ContractMetadata::current());
            c.a = c.b;
            assert_eq(c.a.offset, 0, "array a offset");
            assert_eq(c.b.offset, 2, "array b offset");
            c.a.offset
        }
        "#,
    );

    expect_exec(
        "ref_struct_assign",
        r#"
        #[derive(Storage)]
        pub struct Profile {
            pub age: Felt,
            pub level: Felt,
        }

        #[contract]
        #[derive(Storage)]
        pub struct Players {
            #[ref]
            pub p1: Profile,
            #[ref]
            pub p2: Profile,
        }

        fn main() -> Felt {
            let c = PlayersRef::new(ContractMetadata::current());
            c.p1 = c.p2;
            assert_eq(c.p1.age.offset, 0, "p1 age offset");
            assert_eq(c.p2.age.offset, 2, "p2 age offset");
            c.p1.age.offset
        }
        "#,
    );
}

#[test]
fn storage_ref_assignment_copies_value_and_keeps_offset() {
    expect_exec(
        "storage_ref_felt_assign",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct Pair {
            pub alice: Felt,
            pub bob: Felt,
        }

        fn copy<T: Storage>(a: StorageRef<T>, b: StorageRef<T>) {
            a = b;
        }

        fn main() -> Felt {
            let c = PairRef::new(ContractMetadata::current());
            c.alice = c.bob;
            assert_eq(c.alice.offset, 0, "alice offset stays");
            assert_eq(c.bob.offset, 1, "bob offset stays");
            let mut r = c.alice;
            r = c.bob;
            assert_eq(r.offset, 0, "local ref offset stays");
            c.alice += c.bob;
            assert_eq(c.alice.offset, 0, "compound assign keeps offset");
            copy(c.alice, c.bob);
            c.alice.offset
        }
        "#,
    );
}

#[test]
fn storage_ref_assignment_rejects_maps_and_mismatches() {
    expect_failure(
        "map_ref_assign",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct Maps {
            pub m1: Map<Felt, Felt, 4u32>,
        }

        fn main() -> Felt {
            let c = MapsRef::new(ContractMetadata::current());
            c.m1 = c.m1;
            return 0;
        }
        "#,
        "unresolved member",
    );
    expect_failure(
        "map_ref_local_assign",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct Maps {
            pub m1: Map<Felt, Felt, 4u32>,
        }

        fn main() -> Felt {
            let c = MapsRef::new(ContractMetadata::current());
            let mut m = c.m1;
            m = c.m1;
            return 0;
        }
        "#,
        "unresolved member",
    );
    expect_failure(
        "namespaced_map_ref_assign",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct Ns {
            pub nm1: NamespacedMap<Felt, Felt, 4u32>,
        }

        fn main() -> Felt {
            let c = NsRef::new(ContractMetadata::current());
            c.nm1 = c.nm1;
            return 0;
        }
        "#,
        "unresolved member",
    );
    expect_failure(
        "contract_ref_with_map_assign",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct Vault {
            pub note: Felt,
            pub cells: Map<Felt, Felt, 4u32>,
        }

        fn main() -> Felt {
            let c1 = VaultRef::new(ContractMetadata::current());
            let c2 = VaultRef::new(ContractMetadata::current());
            c1 = c2;
            return 0;
        }
        "#,
        "unresolved member",
    );
    expect_failure(
        "storage_ref_array_assign",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct Pair {
            pub alice: Felt,
            pub bob: Felt,
        }

        fn main() -> Felt {
            let c = PairRef::new(ContractMetadata::current());
            let refs: [StorageRef<Felt>; 2] = [c.alice, c.bob];
            let mut copy: [StorageRef<Felt>; 2] = [c.bob, c.alice];
            copy = refs;
            return 0;
        }
        "#,
        "unresolved member",
    );
    expect_failure(
        "storage_ref_type_mismatch",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct Mixed {
            pub felt_slot: Felt,
            pub word: u32,
        }

        fn main() -> Felt {
            let c = MixedRef::new(ContractMetadata::current());
            c.felt_slot = c.word;
            return 0;
        }
        "#,
        "unresolved member",
    );
    expect_failure(
        "ref_struct_compound_assign",
        r#"
        #[derive(Storage)]
        pub struct Profile {
            pub age: Felt,
            pub level: Felt,
        }

        #[contract]
        #[derive(Storage)]
        pub struct Players {
            #[ref]
            pub p1: Profile,
            #[ref]
            pub p2: Profile,
        }

        fn main() -> Felt {
            let c = PlayersRef::new(ContractMetadata::current());
            c.p1 += c.p2;
            return 0;
        }
        "#,
        "unresolved member",
    );
    expect_failure(
        "map_ref_compound_assign",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct Maps {
            pub m1: Map<Felt, Felt, 4u32>,
        }

        fn main() -> Felt {
            let c = MapsRef::new(ContractMetadata::current());
            c.m1 += c.m1;
            return 0;
        }
        "#,
        "unresolved member",
    );
    expect_failure(
        "namespaced_map_ref_compound_assign",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct Ns {
            pub nm1: NamespacedMap<Felt, Felt, 4u32>,
        }

        fn main() -> Felt {
            let c = NsRef::new(ContractMetadata::current());
            c.nm1 += c.nm1;
            return 0;
        }
        "#,
        "unresolved member",
    );
    expect_failure(
        "wrapper_storage_ref_assign",
        r#"
        struct Wrapper {
            pub slot: StorageRef<Felt>,
        }

        #[contract]
        #[derive(Storage)]
        pub struct Pair {
            pub alice: Felt,
        }

        fn main() -> Felt {
            let c = PairRef::new(ContractMetadata::current());
            let mut a = Wrapper { slot: c.alice };
            let b = Wrapper { slot: c.alice };
            a = b;
            return 0;
        }
        "#,
        "unresolved member",
    );
    expect_exec(
        "plain_struct_assign",
        r#"
        struct Plain {
            pub slot: Felt,
        }

        fn main() -> Felt {
            let mut a = Plain { slot: 1 };
            let b = Plain { slot: 2 };
            a = b;
            a.slot
        }
        "#,
    );
    expect_failure(
        "boxed_storage_ref_assign",
        r#"
        struct Boxed<T> {
            pub v: T,
        }

        #[contract]
        #[derive(Storage)]
        pub struct Pair {
            pub alice: Felt,
        }

        fn main() -> Felt {
            let c = PairRef::new(ContractMetadata::current());
            let mut a = Boxed { v: c.alice };
            let b = Boxed { v: c.alice };
            a = b;
            return 0;
        }
        "#,
        "unresolved member",
    );
    expect_exec(
        "boxed_felt_assign",
        r#"
        struct Boxed<T> {
            pub v: T,
        }

        fn main() -> Felt {
            let mut a = Boxed { v: 1 };
            let b = Boxed { v: 2 };
            a = b;
            a.v
        }
        "#,
    );
    expect_failure(
        "replace_map_ref",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct Maps {
            pub m1: Map<Felt, Felt, 4u32>,
        }

        fn replace<T>(a: T, b: T) -> T {
            let mut r = a;
            r = b;
            r
        }

        fn main() -> Felt {
            let c = MapsRef::new(ContractMetadata::current());
            let _m = replace(c.m1, c.m1);
            return 0;
        }
        "#,
        "unresolved member",
    );
    expect_failure(
        "replace_wrapper",
        r#"
        struct Wrapper {
            pub slot: StorageRef<Felt>,
        }

        #[contract]
        #[derive(Storage)]
        pub struct Pair {
            pub alice: Felt,
        }

        fn replace<T>(a: T, b: T) -> T {
            let mut r = a;
            r = b;
            r
        }

        fn main() -> Felt {
            let c = PairRef::new(ContractMetadata::current());
            let a = Wrapper { slot: c.alice };
            let _w = replace(a, a);
            return 0;
        }
        "#,
        "unresolved member",
    );
    expect_failure(
        "storage_ref_tuple_assign",
        r#"
        #[contract]
        #[derive(Storage)]
        pub struct Pair {
            pub alice: Felt,
            pub bob: Felt,
        }

        fn main() -> Felt {
            let c = PairRef::new(ContractMetadata::current());
            let mut pair: (StorageRef<Felt>, Felt) = (c.alice, 1);
            let other: (StorageRef<Felt>, Felt) = (c.bob, 2);
            pair = other;
            return 0;
        }
        "#,
        "unresolved member",
    );
}

#[test]
fn u32x8_word_order_vectors_and_native_arithmetic() {
    expect_exec(
        "u32x8_known_vectors",
        r#"
        fn main() -> Felt {
            // 1: native LE [1, 0..0], BE [0..0, 1]
            let one_le = u256_to_le_words(1u256);
            let one_be = u256_to_be_words(1u256);
            assert_eq(one_le[0], 1u32, "1 LE low word");
            assert_eq(one_le[7], 0u32, "1 LE high word");
            assert_eq(one_be[0], 0u32, "1 BE high word");
            assert_eq(one_be[7], 1u32, "1 BE low word");
            assert(u256_from_be_words(one_be) == 1u256, "1 BE roundtrip");
            assert_eq(u256_from_be_words(one_be) as Felt, 1, "1 BE to Felt");

            // 2^32 = 4294967296: native LE [0, 1, 0..0], BE [0..0, 1, 0]
            let pow32: u256 = 4294967296 as u256;
            let p32_le = u256_to_le_words(pow32);
            let p32_be = u256_to_be_words(pow32);
            let p32_u64 = felt_u64_to_u32x2(4294967296);
            assert_eq(p32_u64[0], 0u32, "2^32 u64 lo");
            assert_eq(p32_u64[1], 1u32, "2^32 u64 hi");
            assert_eq(p32_le[0], 0u32, "2^32 LE w0");
            assert_eq(p32_le[1], 1u32, "2^32 LE w1");
            assert_eq(p32_be[6], 1u32, "2^32 BE w6");
            assert_eq(p32_be[7], 0u32, "2^32 BE w7");
            assert_eq(u256_from_be_words(p32_be) as Felt, 4294967296, "2^32 BE to Felt");

            // Goldilocks Felt upper bound: p - 1 = 0xFFFF_FFFF_0000_0000 = 18446744069414584320
            let max_felt: Felt = 18446744069414584320;
            let max_be = u256_to_be_words(max_felt as u256);
            assert_eq(max_be[5], 0u32, "p-1 BE w5");
            assert_eq(max_be[6], 4294967295u32, "p-1 BE w6");
            assert_eq(max_be[7], 0u32, "p-1 BE w7");
            assert_eq(u256_from_be_words(max_be) as Felt, max_felt, "p-1 BE roundtrip");

            // Leading-zero 160-bit BE address: 0x00000001_02030405_06070809_0a0b0c0d_0e0f1011
            let addr_be: [u32; 8] = [0u32, 0u32, 0u32, 1u32, 33752069u32, 101124105u32, 168496141u32, 235868177u32];
            let addr_native = u256_from_be_words(addr_be);
            let addr_rt = u256_to_be_words(addr_native);
            assert_eq(addr_rt[0], 0u32, "addr top0");
            assert_eq(addr_rt[2], 0u32, "addr top2");
            assert_eq(addr_rt[3], 1u32, "addr leading-zero limb preserved");
            assert_eq(addr_rt[7], 235868177u32, "addr tail limb preserved");

            // Asymmetric ordered 8-word digest preserved without word reversal
            let digest: [u32; 8] = [1u32, 2u32, 3u32, 4u32, 5u32, 6u32, 7u32, 8u32];
            let digest_slot = u256_from_le_words(digest);
            let digest_out = u256_to_le_words(digest_slot);
            assert_eq(digest_out[0], 1u32, "digest word 0");
            assert_eq(digest_out[7], 8u32, "digest word 7");

            // Hash low-word-first pairing roundtrip: [h0_lo, h0_hi, ..., h3_lo, h3_hi]
            let h: Hash = [4294967297, 8589934595, 18446744069414584320, 7];
            let h_words = hash_to_u32x8(h);
            assert_eq(h_words[0], 1u32, "h0 lo");
            assert_eq(h_words[1], 1u32, "h0 hi");
            assert_eq(h_words[2], 3u32, "h1 lo");
            assert_eq(h_words[3], 2u32, "h1 hi");
            assert_eq(h_words[4], 0u32, "h2 lo");
            assert_eq(h_words[5], 4294967295u32, "h2 hi");
            assert_eq(h_words[6], 7u32, "h3 lo");
            assert_eq(h_words[7], 0u32, "h3 hi");
            assert(u32x8_to_hash(h_words) == h, "Hash <-> u32x8 roundtrip");

            // Native u256 arithmetic stays little-endian and converts cleanly to BE wire words
            let a = u256_from_be_words([0u32, 0u32, 0u32, 0u32, 0u32, 0u32, 0u32, 4294967295u32]);
            let b = u256_from_be_words([0u32, 0u32, 0u32, 0u32, 0u32, 0u32, 0u32, 2u32]);
            let sum_be = u256_to_be_words(a + b);
            assert_eq(sum_be[6], 1u32, "(2^32-1)+2 carry into high word");
            assert_eq(sum_be[7], 1u32, "(2^32-1)+2 low word");

            let prod_be = u256_to_be_words(pow32 * pow32);
            assert_eq(prod_be[5], 1u32, "2^32 * 2^32 = 2^64 in BE word 5");
            assert_eq(prod_be[6], 0u32, "2^64 BE word 6");
            assert_eq(prod_be[7], 0u32, "2^64 BE word 7");
            return 1;
        }
        "#,
    );

    // Compile real DPNFunctionCircuitDefinitions and execute on VmExecutor to
    // prove both p = 0xFFFF_FFFF_0000_0001 and 2^64 fail with `uint to felt overflow`.
    for (label, bad_words) in [
        ("u256_be_felt_modulus_rejected", "[0u32, 0u32, 0u32, 0u32, 0u32, 0u32, 4294967295u32, 1u32]"),
        ("u256_be_2pow64_rejected", "[0u32, 0u32, 0u32, 0u32, 0u32, 1u32, 0u32, 0u32]"),
    ] {
        let src = format!(
            r#"
            fn main() -> Felt {{
                let v = u256_from_be_words({bad_words});
                return v as Felt;
            }}
            "#
        );
        let defs = match run_with(&src, label, None, &[], true) {
            Outcome::Executed(defs) => defs,
            other => panic!("[{label}] expected compiled circuit, got {other:?}"),
        };
        let def = defs.first().expect("compiled main circuit");
        let ctx = psy_vm::dpn::eval::executor::ExecutionContext {
            user_id: 0,
            contract_id: 0,
            caller_contract_id: 0,
            checkpoint_id: 0,
            nonce: 0,
            start_session_user_balance: 0,
            user_public_key_hash: [0; 4],
            session_proof_tree_root: [0; 4],
            transaction_log: vec![],
            transaction_stack_hash: [0; 4],
        };
        let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(
            psy_vm::dpn::eval::executor::InMemoryStateBackend::new(),
        );
        let res = vm.execute(def, &ctx, &[]).expect("vm execute");
        assert!(!res.success, "[{label}] expected VM assertion failure");
        assert_eq!(
            res.failure.as_ref().map(|f| f.message.as_str()),
            Some("uint to felt overflow"),
            "[{label}] unexpected failure: {:?}",
            res.failure
        );
    }
}

#[test]
fn for_loop_rebinding_ignores_body_mutations_and_handles_u32_max_without_panic() {
    let run_outputs = |label: &str, src: &str, inputs: &[u64]| -> Vec<u64> {
        let defs = match run_with(src, label, None, &[], true) {
            Outcome::Executed(defs) => defs,
            other => panic!("[{label}] expected compiled circuit, got {other:?}"),
        };
        let def = defs.first().expect("compiled main circuit");
        let ctx = psy_vm::dpn::eval::executor::ExecutionContext {
            user_id: 0,
            contract_id: 0,
            caller_contract_id: 0,
            checkpoint_id: 0,
            nonce: 0,
            start_session_user_balance: 0,
            user_public_key_hash: [0; 4],
            session_proof_tree_root: [0; 4],
            transaction_log: vec![],
            transaction_stack_hash: [0; 4],
        };
        let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(
            psy_vm::dpn::eval::executor::InMemoryStateBackend::new(),
        );
        let res = vm.execute(def, &ctx, inputs).expect("vm execute");
        assert!(res.success, "[{label}] VM execution failed: {:?}", res.failure);
        res.outputs
    };

    let reset_src = r#"
        fn main() -> [Felt; 2] {
            let mut count = 0;
            let mut sum = 0;
            for i in 0..3 {
                count += 1;
                sum += i;
                i = 0;
            }
            return [count, sum];
        }
    "#;
    assert_eq!(run_outputs("for_reset_counter", reset_src, &[]), vec![3, 3]);

    let sym_src = r#"
        fn main(input: Felt) -> [Felt; 2] {
            let mut count = 0;
            let mut acc = 0;
            for i in 0..3 {
                count += 1;
                i = input;
                acc += i;
            }
            return [count, acc];
        }
    "#;
    assert_eq!(run_outputs("for_symbolic_assign", sym_src, &[11]), vec![3, 33]);

    let u32_max_assign_src = r#"
        fn main() -> [Felt; 2] {
            let mut count = 0;
            let mut sum = 0;
            for i in 0u32..3u32 {
                count += 1;
                sum += i as Felt;
                i = 4294967295u32;
            }
            return [count, sum];
        }
    "#;
    assert_eq!(run_outputs("for_u32_max_assign", u32_max_assign_src, &[]), vec![3, 3]);

    let u32_max_range_src = r#"
        fn main() -> [Felt; 2] {
            let mut count = 0;
            let mut sum = 0;
            for i in 4294967293u32..4294967295u32 {
                count += 1;
                sum += i as Felt;
            }
            return [count, sum];
        }
    "#;
    assert_eq!(
        run_outputs("for_u32_near_max_range", u32_max_range_src, &[]),
        vec![2, 4_294_967_293 + 4_294_967_294]
    );
}

#[test]
fn loops_exceeding_iteration_limit_return_diagnostic_instead_of_hanging() {
    let cases = [
        ("oversized_felt_for", "fn main() { for i in 0..100000 {} }"),
        ("oversized_u32_for", "fn main() { for i in 0u32..4294967295u32 {} }"),
        ("infinite_while", "fn main() { while true {} }"),
        (
            "nested_for_budget",
            "fn main() { for i in 0..1000 { for j in 0..1000 {} } }",
        ),
    ];
    for (label, src) in cases {
        match run_with(src, label, None, &[], true) {
            Outcome::Failed(err) => {
                assert!(
                    err.contains("LoopIterationLimitExceeded"),
                    "[{label}] expected LoopIterationLimitExceeded diagnostic, got: {err}"
                );
            }
            other => panic!("[{label}] expected loop limit rejection, got {other:?}"),
        }
    }
}

#[test]
fn storage_at_array_rejects_oob_index_and_preserves_adjacent_field() {
    let src = r#"
        use std::prelude::*;

        #[contract]
        #[derive(Storage)]
        pub struct PairContract {
            pub items: [Felt; 2],
            pub after: Felt,
        }

        impl PairContractRef {
            #[contract::write_method]
            pub fn init_after(val: Felt) {
                let c = PairContractRef::new(ContractMetadata::current());
                c.after = val;
            }

            #[contract::write_method]
            pub fn write_via_storage_at(index: Felt, val: Felt) {
                <[Felt; 2] as StorageAt<Felt, 2>>::write_at(0, index, val);
            }

            #[contract::view_method]
            pub fn read_via_storage_at(index: Felt) -> Felt {
                let meta = ContractMetadata::current();
                return <[Felt; 2] as StorageAt<Felt, 2>>::read_at(
                    meta.contract_state_tree_height,
                    meta.user_id,
                    meta.contract_id,
                    0,
                    index,
                );
            }

            #[contract::view_method]
            pub fn get_after() -> Felt {
                let c = PairContractRef::new(ContractMetadata::current());
                return c.after.get();
            }
        }
    "#;
    let defs = match run_with(
        src,
        "storage_at_bounds",
        Some("PairContract"),
        &["init_after", "write_via_storage_at", "read_via_storage_at", "get_after"],
        true,
    ) {
        Outcome::Executed(defs) => defs,
        other => panic!("expected compiled contract, got {other:?}"),
    };
    let find_fn = |name: &str| defs.iter().find(|d| d.name == name).unwrap_or_else(|| panic!("missing {name}"));
    let ctx = psy_vm::dpn::eval::executor::ExecutionContext {
        user_id: 1,
        contract_id: 2,
        caller_contract_id: 0,
        checkpoint_id: 1,
        nonce: 0,
        start_session_user_balance: 0,
        user_public_key_hash: [0; 4],
        session_proof_tree_root: [0; 4],
        transaction_log: vec![],
        transaction_stack_hash: [0; 4],
    };
    let mut state = psy_vm::dpn::eval::executor::InMemoryStateBackend::new();

    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state.clone());
    assert!(vm.execute(find_fn("init_after"), &ctx, &[77]).unwrap().success);
    state = vm.apply_writes_to_state();

    for (idx, val) in [(0u64, 11u64), (1u64, 22u64)] {
        let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state.clone());
        let res = vm.execute(find_fn("write_via_storage_at"), &ctx, &[idx, val]).unwrap();
        assert!(res.success, "valid write at {idx} failed: {:?}", res.failure);
        state = vm.apply_writes_to_state();

        let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state.clone());
        let read_res = vm.execute(find_fn("read_via_storage_at"), &ctx, &[idx]).unwrap();
        assert!(read_res.success);
        assert_eq!(read_res.outputs, vec![val]);
    }

    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state.clone());
    let oob_write = vm.execute(find_fn("write_via_storage_at"), &ctx, &[2, 999]).unwrap();
    assert!(!oob_write.success, "oob write at index 2 must fail");
    assert_eq!(oob_write.failure.unwrap().message, "Index out of bounds");

    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state.clone());
    let oob_read = vm.execute(find_fn("read_via_storage_at"), &ctx, &[2]).unwrap();
    assert!(!oob_read.success, "oob read at index 2 must fail");
    assert_eq!(oob_read.failure.unwrap().message, "Index out of bounds");

    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state);
    let after = vm.execute(find_fn("get_after"), &ctx, &[]).unwrap();
    assert!(after.success);
    assert_eq!(after.outputs, vec![77]);
}

#[test]
fn struct_literal_rejects_non_struct_and_misspelled_field_without_panic() {
    let bad_field = run_with(
        r#"
        struct Pair { pub a: Felt }
        fn main() -> Felt {
            let p = Pair { wrong: 1 };
            p.a
        }
        "#,
        "struct_literal_bad_field",
        None,
        &["main"],
        false,
    );
    assert!(matches!(bad_field, Outcome::Failed(_)), "misspelled struct field must return an error, got {bad_field:?}");

    let non_struct = run_with(
        r#"
        fn main() -> Felt {
            let x: Felt = 1;
            let v = x { a: 1 };
            v
        }
        "#,
        "struct_literal_non_struct",
        None,
        &["main"],
        false,
    );
    assert!(matches!(non_struct, Outcome::Failed(_)), "non-struct literal must return an error, got {non_struct:?}");
}

#[test]
fn invoke_sync_and_deferred_reject_non_felt_array_inputs_and_oversized_return() {
    let sync_scalar_inputs = run_with(
        r#"
        use std::prelude::*;
        fn main() -> Felt {
            invoke_sync::<Felt, Felt>(0, 1, 42)
        }
        "#,
        "invoke_sync_scalar_inputs",
        None,
        &["main"],
        false,
    );
    match sync_scalar_inputs {
        Outcome::Failed(msg) => assert!(
            msg.contains("typecheck:") && msg.contains("GenericParameterMismatch") && msg.contains("[Felt; N]"),
            "invoke_sync with scalar inputs must fail at typecheck with GenericParameterMismatch, got: {msg}"
        ),
        other => panic!("expected typecheck failure, got {other:?}"),
    }

    let deferred_u32_array = run_with(
        r#"
        use std::prelude::*;
        fn main() {
            let args: [u32; 2] = [1u32, 2u32];
            invoke_deferred::<Felt, [u32; 2]>(0, 1, args);
        }
        "#,
        "invoke_deferred_u32_array",
        None,
        &["main"],
        false,
    );
    match deferred_u32_array {
        Outcome::Failed(msg) => assert!(
            msg.contains("typecheck:") && msg.contains("TypeMismatch"),
            "invoke_deferred with [u32; 2] inputs must fail at typecheck with TypeMismatch, got: {msg}"
        ),
        other => panic!("expected typecheck failure, got {other:?}"),
    }

    let sync_nested_zero_sized_tuples = run_with(
        r#"
        use std::prelude::*;
        struct PairEmpty { a: (), b: (), c: () }
        fn main() {
            let _out: [PairEmpty; 1500000] = invoke_sync::<[PairEmpty; 1500000], [Felt; 1]>(0, 1, [7]);
        }
        "#,
        "invoke_sync_nested_zero_sized_structs",
        None,
        &["main"],
        false,
    );
    match sync_nested_zero_sized_tuples {
        Outcome::Failed(msg) => assert!(
            msg.contains("ArrayTooLarge"),
            "nested zero-sized struct array invoke_sync return must trigger ArrayTooLarge, got: {msg}"
        ),
        other => panic!("expected ArrayTooLarge failure, got {other:?}"),
    }

    let sync_oversized_output = run_with(
        r#"
        use std::prelude::*;
        fn main() -> Felt {
            let out: [Felt; 5000000] = invoke_sync::<[Felt; 5000000], [Felt; 1]>(0, 1, [7]);
            out[0]
        }
        "#,
        "invoke_sync_oversized_output",
        None,
        &["main"],
        false,
    );
    match sync_oversized_output {
        Outcome::Failed(msg) => assert!(
            msg.contains("ArrayTooLarge"),
            "oversized invoke_sync return must trigger ArrayTooLarge, got: {msg}"
        ),
        other => panic!("expected ArrayTooLarge failure, got {other:?}"),
    }

    let sync_void_output = run_with(
        r#"
        use std::prelude::*;
        fn main() {
            invoke_sync::<(), [Felt; 1]>(0, 1, [7]);
        }
        "#,
        "invoke_sync_void_output",
        None,
        &["main"],
        false,
    );
    assert!(
        matches!(sync_void_output, Outcome::Executed(_)),
        "invoke_sync returning unit tuple must compile cleanly without panicking, got {sync_void_output:?}"
    );

    let sync_valid = run_with(
        r#"
        use std::prelude::*;
        fn main() -> Felt {
            invoke_sync::<Felt, [Felt; 2]>(0, 1, [10, 20])
        }
        "#,
        "invoke_sync_valid_felt_array",
        None,
        &["main"],
        false,
    );
    assert!(
        matches!(sync_valid, Outcome::Executed(_)),
        "valid invoke_sync with [Felt; 2] must compile, got {sync_valid:?}"
    );
}

#[test]
fn storage_preprocess_handles_alias_cycles_module_scoped_structs_and_storage_ref_only() {
    let self_cycle = run_with(
        r#"
        use std::prelude::*;
        type A = A;
        #[contract]
        #[derive(Storage)]
        pub struct Bad {
            pub x: A,
        }
        fn main() {}
        "#,
        "alias_self_cycle",
        None,
        &["main"],
        false,
    );
    assert!(matches!(self_cycle, Outcome::Failed(_)), "self-cyclic alias must fail cleanly, got {self_cycle:?}");

    let mutual_cycle = run_with(
        r#"
        use std::prelude::*;
        type A = B;
        type B = A;
        #[contract]
        #[derive(Storage)]
        pub struct Bad {
            pub x: A,
        }
        fn main() {}
        "#,
        "alias_mutual_cycle",
        None,
        &["main"],
        false,
    );
    assert!(matches!(mutual_cycle, Outcome::Failed(_)), "mutual alias cycle must fail cleanly, got {mutual_cycle:?}");

    let storage_ref_two_maps = run_with(
        r#"
        use std::prelude::*;
        #[contract]
        #[derive(StorageRef)]
        pub struct TwoMaps {
            pub m1: Map<Hash, Hash, 16u32>,
            pub m2: Map<Hash, Hash, 16u32>,
        }
        fn main() {}
        "#,
        "storage_ref_only_two_maps",
        None,
        &["main"],
        false,
    );
    match storage_ref_two_maps {
        Outcome::Failed(msg) => assert!(
            msg.contains("Only one Map"),
            "StorageRef-only contract with two maps must hit single-map error, got: {msg}"
        ),
        other => panic!("expected single-map failure, got {other:?}"),
    }

    let storage_ref_nested_map = run_with(
        r#"
        use std::prelude::*;
        #[derive(StorageRef)]
        pub struct InnerMap {
            pub m: Map<Hash, Hash, 16u32>,
        }
        fn main() {}
        "#,
        "storage_ref_only_nested_map",
        None,
        &["main"],
        false,
    );
    assert!(
        matches!(storage_ref_nested_map, Outcome::Failed(_)),
        "non-contract StorageRef-only struct with Map must be rejected, got {storage_ref_nested_map:?}"
    );

    let scoped_modules = run_with(
        r#"
        use std::prelude::*;
        pub mod clean_mod {
            use std::prelude::*;
            #[derive(Storage)]
            pub struct Inner {
                pub x: Felt,
            }
            #[contract]
            #[derive(Storage)]
            pub struct CleanContract {
                pub inner: Inner,
            }
        }
        pub mod map_mod {
            use std::prelude::*;
            pub struct Inner {
                pub m: Map<Hash, Hash, 16u32>,
            }
            #[contract]
            #[derive(Storage)]
            pub struct BadContract {
                pub inner: Inner,
            }
        }
        fn main() {}
        "#,
        "module_scoped_struct_collision",
        None,
        &["main"],
        false,
    );
    match scoped_modules {
        Outcome::Failed(msg) => assert!(
            msg.contains("BadContract") && msg.contains("Map must be a direct top-level contract field"),
            "map_mod::BadContract must see map_mod::Inner instead of clean_mod::Inner, got: {msg}"
        ),
        other => panic!("expected BadContract nested-map rejection, got {other:?}"),
    }
}

fn eval_main_vm(source: &str, label: &str, inputs: &[u64]) -> Vec<u64> {
    let defs = match run_with(source, label, None, &["main"], true) {
        Outcome::Executed(defs) => defs,
        other => panic!("{label} failed to compile: {other:?}"),
    };
    let ctx = psy_vm::dpn::eval::executor::ExecutionContext {
        user_id: 1,
        contract_id: 1,
        caller_contract_id: 1,
        checkpoint_id: 1,
        nonce: 0,
        start_session_user_balance: 0,
        user_public_key_hash: [0; 4],
        session_proof_tree_root: [0; 4],
        transaction_log: vec![],
        transaction_stack_hash: [0; 4],
    };
    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(psy_vm::dpn::eval::executor::InMemoryStateBackend::new());
    let res = vm.execute(&defs[0], &ctx, inputs).unwrap();
    assert!(res.success, "{label} VM execution failed: {:?}", res.failure);
    res.outputs
}

#[test]
fn mut_self_and_overloaded_add_assign_write_back_to_caller() {
    let src = r#"
        use std::prelude::*;
        struct Vault { pub bal: Felt }
        impl Vault {
            pub fn set_bal(mut self: Self, next: Felt) {
                self.bal = next;
            }
        }
        impl AddAssign<Felt> for Vault {
            pub fn add_assign(mut self: Self, rhs: Felt) {
                self.bal = self.bal + rhs;
            }
        }
        fn main(flag: Felt) -> Felt {
            let mut a = Vault { bal: 10 };
            a.set_bal(100);
            a += 5;
            if flag == 1 {
                a.set_bal(999);
            };
            return a.bal;
        }
    "#;
    assert_eq!(eval_main_vm(src, "mut_self_off", &[0]), vec![105]);
    assert_eq!(eval_main_vm(src, "mut_self_on", &[1]), vec![999]);
}

#[test]
fn cast_preserves_inner_field_division_and_shared_trait_default_ast() {
    let div_cast_src = r#"
        fn main() -> u64 {
            return (1 / 2) as u64;
        }
    "#;
    let outs = eval_main_vm(div_cast_src, "field_div_then_cast_u64", &[]);
    let val = outs[0] | (outs[1] << 32);
    assert_eq!(val, 0x7fff_ffff_8000_0001u64, "(1 / 2) as u64 must evaluate field inverse before casting");

    let shared_default_src = r#"
        trait One {
            pub fn one() -> Self {
                return 1;
            }
        }
        impl One for u64 {}
        impl One for Felt {}
        fn main() -> Felt {
            let a: u64 = u64::one();
            let b: Felt = Felt::one();
            return (a as Felt) + b;
        }
    "#;
    assert_eq!(eval_main_vm(shared_default_src, "shared_trait_default_no_ast_mutation", &[]), vec![2]);
}

#[test]
fn mutable_const_init_and_for_counter_do_not_keep_stale_const_type() {
    let mut_reassigned = run_with(
        r#"
        use std::prelude::*;
        const FOUR: Felt = 4;
        fn main(x: Felt, runtime_n: Felt) -> Felt {
            let mut n = FOUR;
            n = runtime_n;
            let bits = split_bits(x, n);
            return bits[0];
        }
        "#,
        "mut_const_init_split_bits",
        None,
        &["main"],
        true,
    );
    assert!(
        matches!(mut_reassigned, Outcome::Failed(_)),
        "reassigned mutable var initialized from const must not freeze split_bits width, got {mut_reassigned:?}"
    );

    let for_const_start_src = r#"
        use std::prelude::*;
        const FOUR: Felt = 4;
        fn main() -> Felt {
            let mut sum: Felt = 0;
            for i in FOUR..6 {
                sum = sum + i;
            }
            return sum;
        }
    "#;
    assert_eq!(eval_main_vm(for_const_start_src, "for_const_start", &[]), vec![9]);
}

#[test]
fn generic_rewriter_substitutes_closures_and_local_definitions() {
    let src = r#"
        fn apply_generic<T>(x: T) -> T {
            fn local_id(v: T) -> T {
                return v;
            }
            let clo = |v: T| -> T {
                return local_id(v);
            };
            return clo(x);
        }
        fn main(a: Felt, b: u64) -> Felt {
            let f: Felt = apply_generic::<Felt>(a);
            let u: u64 = apply_generic::<u64>(b);
            return f + (u as Felt);
        }
    "#;
    assert_eq!(eval_main_vm(src, "generic_closure_and_local_fn", &[10, 20, 0]), vec![30]);
}

#[test]
fn array_repeat_evaluates_element_expression_once() {
    let src = r#"
        fn main() -> Felt {
            let mut n: Felt = 0;
            let arr: [Felt; 3] = [{ n += 1; n }; 3];
            let _empty: [Felt; 0] = [{ n += 10; n }; 0];
            return arr[0] * 1000 + arr[1] * 100 + arr[2] * 10 + n;
        }
    "#;
    assert_eq!(eval_main_vm(src, "array_repeat_single_eval", &[]), vec![1121]);
}

#[test]
fn duplicate_struct_definition_and_literal_fields_are_rejected() {
    let dup_def = run_with(
        r#"
        struct Vault {
            pub owner: Felt,
            pub bal: u64,
            pub owner: u256,
        }
        fn main() {}
        "#,
        "dup_struct_def_field",
        None,
        &["main"],
        false,
    );
    match dup_def {
        Outcome::Failed(msg) => assert!(msg.contains("Duplicate") || msg.contains("duplicate"), "unexpected error: {msg}"),
        other => panic!("duplicate struct def field must fail, got {other:?}"),
    }

    let dup_lit = run_with(
        r#"
        struct Pair {
            pub a: Felt,
            pub b: Felt,
        }
        fn main() -> Felt {
            let p = Pair { a: 1, b: 2, a: 3 };
            return p.a;
        }
        "#,
        "dup_struct_literal_field",
        None,
        &["main"],
        false,
    );
    match dup_lit {
        Outcome::Failed(msg) => assert!(msg.contains("Duplicate") || msg.contains("duplicate"), "unexpected error: {msg}"),
        other => panic!("duplicate struct literal field must fail, got {other:?}"),
    }
}

#[test]
fn match_wildcard_arm_must_be_last_at_parse_time() {
    let before_value = run_with(
        r#"
        fn main(x: Felt) -> Felt {
            return match x {
                _ => 1,
                0 => 2,
            };
        }
        "#,
        "match_wildcard_not_last",
        None,
        &["main"],
        false,
    );
    match before_value {
        Outcome::Failed(msg) => assert!(
            msg.contains("wildcard") || msg.contains("UnsupportedSyntax"),
            "wildcard before value arm must fail at parse time, got: {msg}"
        ),
        other => panic!("expected parse error for non-trailing wildcard, got {other:?}"),
    }

    let trailing_ok = r#"
        fn main(x: Felt) -> Felt {
            return match x {
                0 => 2,
                _ => 1,
            };
        }
    "#;
    assert_eq!(eval_main_vm(trailing_ok, "match_wildcard_last_zero", &[0]), vec![2]);
    assert_eq!(eval_main_vm(trailing_ok, "match_wildcard_last_other", &[5]), vec![1]);
}

#[test]
fn storage_at_struct_array_round_trips_both_fields_at_index_one() {
    let src = r#"
        use std::prelude::*;

        #[derive(Storage)]
        pub struct Pair {
            pub first: Felt,
            pub second: Felt,
        }

        #[contract]
        #[derive(Storage)]
        pub struct PairStore {
            pub prefix: Felt,
            pub pairs: [Pair; 4],
        }

        impl PairStoreRef {
            #[contract::write_method]
            pub fn init_prefix(val: Felt) {
                let c = PairStoreRef::new(ContractMetadata::current());
                c.prefix = val;
            }

            #[contract::write_method]
            pub fn write_pair(first: Felt, second: Felt) {
                <[Pair; 4] as StorageAt<Pair, 4>>::write_at(1, 1, Pair { first, second });
            }

            #[contract::write_method]
            pub fn write_pair_at(index: Felt, first: Felt, second: Felt) {
                <[Pair; 4] as StorageAt<Pair, 4>>::write_at(1, index, Pair { first, second });
            }

            #[contract::view_method]
            pub fn read_pair() -> Pair {
                let meta = ContractMetadata::current();
                return <[Pair; 4] as StorageAt<Pair, 4>>::read_at(
                    meta.contract_state_tree_height,
                    meta.user_id,
                    meta.contract_id,
                    1,
                    1,
                );
            }

            #[contract::view_method]
            pub fn read_pair_at(index: Felt) -> Pair {
                let meta = ContractMetadata::current();
                return <[Pair; 4] as StorageAt<Pair, 4>>::read_at(
                    meta.contract_state_tree_height,
                    meta.user_id,
                    meta.contract_id,
                    1,
                    index,
                );
            }

            #[contract::view_method]
            pub fn read_pair_via_index() -> Pair {
                let c = PairStoreRef::new(ContractMetadata::current());
                return c.pairs[1].get();
            }

            #[contract::view_method]
            pub fn get_prefix() -> Felt {
                let c = PairStoreRef::new(ContractMetadata::current());
                return c.prefix.get();
            }
        }
    "#;
    let defs = match run_with(
        src,
        "storage_at_struct_array",
        Some("PairStore"),
        &["init_prefix", "write_pair", "write_pair_at", "read_pair", "read_pair_at", "read_pair_via_index", "get_prefix"],
        true,
    ) {
        Outcome::Executed(defs) => defs,
        other => panic!("expected compiled contract, got {other:?}"),
    };
    let find_fn = |name: &str| defs.iter().find(|d| d.name == name).unwrap_or_else(|| panic!("missing {name}"));
    let ctx = psy_vm::dpn::eval::executor::ExecutionContext {
        user_id: 1,
        contract_id: 2,
        caller_contract_id: 0,
        checkpoint_id: 1,
        nonce: 0,
        start_session_user_balance: 0,
        user_public_key_hash: [0; 4],
        session_proof_tree_root: [0; 4],
        transaction_log: vec![],
        transaction_stack_hash: [0; 4],
    };
    let state = psy_vm::dpn::eval::executor::InMemoryStateBackend::new();

    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state);
    assert!(vm.execute(find_fn("init_prefix"), &ctx, &[99]).unwrap().success);
    let state = vm.apply_writes_to_state();

    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state);
    let write_res = vm.execute(find_fn("write_pair"), &ctx, &[111, 222]).unwrap();
    assert!(write_res.success, "write_pair failed: {:?}", write_res.failure);
    let state = vm.apply_writes_to_state();

    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state.clone());
    let write_two = vm.execute(find_fn("write_pair_at"), &ctx, &[2, 333, 444]).unwrap();
    assert!(write_two.success, "write_pair_at(2) failed: {:?}", write_two.failure);
    let state = vm.apply_writes_to_state();

    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state.clone());
    let via_index = vm.execute(find_fn("read_pair_via_index"), &ctx, &[]).unwrap();
    assert!(via_index.success, "read_pair_via_index failed: {:?}", via_index.failure);
    assert_eq!(via_index.outputs, vec![111, 222], "indexed read must preserve both fields");

    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state.clone());
    let read_res = vm.execute(find_fn("read_pair"), &ctx, &[]).unwrap();
    assert!(read_res.success, "read_pair failed: {:?}", read_res.failure);
    assert_eq!(read_res.outputs, vec![111, 222], "read_at(1, 1) must preserve both fields");

    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state.clone());
    let read_two = vm.execute(find_fn("read_pair_at"), &ctx, &[2]).unwrap();
    assert!(read_two.success, "read_pair_at(2) failed: {:?}", read_two.failure);
    assert_eq!(read_two.outputs, vec![333, 444], "read_at(1, 2) must preserve both fields");

    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state);
    let prefix = vm.execute(find_fn("get_prefix"), &ctx, &[]).unwrap();
    assert!(prefix.success);
    assert_eq!(prefix.outputs, vec![99]);
}

#[test]
fn storage_at_multi_limb_struct_array_round_trips_all_limbs() {
    let src = r#"
        use std::prelude::*;

        #[derive(Storage)]
        pub struct WideEntry {
            pub tag: Felt,
            pub amount: u256,
        }

        #[contract]
        #[derive(Storage)]
        pub struct WideStore {
            pub prefix: Felt,
            pub entries: [WideEntry; 4],
        }

        impl WideStoreRef {
            #[contract::write_method]
            pub fn init_prefix(val: Felt) {
                let c = WideStoreRef::new(ContractMetadata::current());
                c.prefix = val;
            }

            #[contract::write_method]
            pub fn write_entry_at(index: Felt, tag: Felt, amount: u256) {
                <[WideEntry; 4] as StorageAt<WideEntry, 4>>::write_at(1, index, WideEntry { tag, amount });
            }

            #[contract::view_method]
            pub fn read_entry_at(index: Felt) -> WideEntry {
                let meta = ContractMetadata::current();
                return <[WideEntry; 4] as StorageAt<WideEntry, 4>>::read_at(
                    meta.contract_state_tree_height,
                    meta.user_id,
                    meta.contract_id,
                    1,
                    index,
                );
            }

            #[contract::view_method]
            pub fn read_entry_via_index(index: Felt) -> WideEntry {
                let c = WideStoreRef::new(ContractMetadata::current());
                return c.entries[index].get();
            }

            #[contract::view_method]
            pub fn get_prefix() -> Felt {
                let c = WideStoreRef::new(ContractMetadata::current());
                return c.prefix.get();
            }
        }
    "#;
    let defs = match run_with(
        src,
        "storage_at_multi_limb_struct_array",
        Some("WideStore"),
        &["init_prefix", "write_entry_at", "read_entry_at", "read_entry_via_index", "get_prefix"],
        true,
    ) {
        Outcome::Executed(defs) => defs,
        other => panic!("expected compiled contract, got {other:?}"),
    };
    let find_fn = |name: &str| defs.iter().find(|d| d.name == name).unwrap_or_else(|| panic!("missing {name}"));
    let ctx = psy_vm::dpn::eval::executor::ExecutionContext {
        user_id: 1,
        contract_id: 2,
        caller_contract_id: 0,
        checkpoint_id: 1,
        nonce: 0,
        start_session_user_balance: 0,
        user_public_key_hash: [0; 4],
        session_proof_tree_root: [0; 4],
        transaction_log: vec![],
        transaction_stack_hash: [0; 4],
    };
    let state = psy_vm::dpn::eval::executor::InMemoryStateBackend::new();

    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state);
    assert!(vm.execute(find_fn("init_prefix"), &ctx, &[77]).unwrap().success);
    let state = vm.apply_writes_to_state();

    let entry1 = [11u64, 0x101, 0x202, 0x303, 0x404, 0x505, 0x606, 0x707, 0x808];
    let entry2 = [22u64, 0x909, 0xa0a, 0xb0b, 0xc0c, 0xd0d, 0xe0e, 0xf0f, 0x1111];

    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state);
    let mut args1 = vec![1u64];
    args1.extend_from_slice(&entry1);
    let write1 = vm.execute(find_fn("write_entry_at"), &ctx, &args1).unwrap();
    assert!(write1.success, "write_entry_at(1) failed: {:?}", write1.failure);
    let state = vm.apply_writes_to_state();

    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state);
    let mut args2 = vec![2u64];
    args2.extend_from_slice(&entry2);
    let write2 = vm.execute(find_fn("write_entry_at"), &ctx, &args2).unwrap();
    assert!(write2.success, "write_entry_at(2) failed: {:?}", write2.failure);
    let state = vm.apply_writes_to_state();

    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state.clone());
    let read1 = vm.execute(find_fn("read_entry_at"), &ctx, &[1]).unwrap();
    assert!(read1.success, "read_entry_at(1) failed: {:?}", read1.failure);
    assert_eq!(read1.outputs, entry1);

    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state.clone());
    let via_index1 = vm.execute(find_fn("read_entry_via_index"), &ctx, &[1]).unwrap();
    assert!(via_index1.success, "read_entry_via_index(1) failed: {:?}", via_index1.failure);
    assert_eq!(via_index1.outputs, entry1);

    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state.clone());
    let read2 = vm.execute(find_fn("read_entry_at"), &ctx, &[2]).unwrap();
    assert!(read2.success, "read_entry_at(2) failed: {:?}", read2.failure);
    assert_eq!(read2.outputs, entry2);

    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state);
    let prefix = vm.execute(find_fn("get_prefix"), &ctx, &[]).unwrap();
    assert!(prefix.success);
    assert_eq!(prefix.outputs, vec![77]);
}

#[test]
fn parenthesized_int_literals_defer_for_generic_calls_and_member_calls() {
    let src = r#"
        pub struct Picker {}

        impl Picker {
            pub fn first_assoc<T>(left: T, right: T) -> T {
                left
            }

            pub fn first_member<T>(self, left: T, right: T) -> T {
                left
            }
        }

        fn first_free<T>(left: T, right: T) -> T {
            left
        }

        fn main(wide: u64) -> u64 {
            let p = Picker {};
            let a: u64 = first_free((1), wide);
            let b: u64 = first_free(((18446744073709551615)), wide);
            let c: u64 = Picker::first_assoc((2), wide);
            let d: u64 = p.first_member(((3)), wide);
            let e: u64 = p.first_member((18446744073709551615), wide);
            assert_eq(b, e, "max literals match");
            assert_eq(b, 18446744073709551615u64, "max literal exact");
            a + c + d
        }
    "#;
    let outs = eval_main_vm(src, "paren_generic_literals", &[0, 0]);
    assert_eq!(outs, vec![6, 0]);
}

#[test]
fn wide_int_literals_propagate_into_tail_return_lambda_and_member_calls() {
    let src = r#"
        pub struct Holder {}

        impl Holder {
            pub fn take_u64(self, value: u64) -> u64 {
                value
            }

            pub fn take_u128(value: u128) -> u128 {
                value
            }

            pub fn take_u256(self, value: u256) -> u256 {
                value
            }
        }

        fn tail_u64() -> u64 {
            18446744073709551615
        }

        fn ret_u64() -> u64 {
            return 18446744073709551614;
        }

        fn tail_u128() -> u128 {
            18446744073709551613
        }

        fn ret_u256() -> u256 {
            return 18446744073709551612;
        }

        fn lambda_u64() -> u64 {
            let f = || -> u64 { 18446744073709551611 };
            f()
        }

        fn member_u64() -> u64 {
            let h = Holder {};
            h.take_u64(18446744073709551610)
        }

        fn assoc_u128() -> u128 {
            Holder::take_u128(18446744073709551609)
        }

        fn member_u256() -> u256 {
            let h = Holder {};
            h.take_u256(18446744073709551608)
        }

        fn main() {}
    "#;
    let methods = [
        "tail_u64",
        "ret_u64",
        "tail_u128",
        "ret_u256",
        "lambda_u64",
        "member_u64",
        "assoc_u128",
        "member_u256",
    ];
    let defs = match run_with(src, "wide_int_propagation", None, &methods, false) {
        Outcome::Executed(defs) => defs,
        other => panic!("wide-int literal propagation failed: {other:?}"),
    };
    let find = |name: &str| defs.iter().find(|d| d.name == name).unwrap().circuit_outputs.clone();
    assert_eq!(find("tail_u64"), vec![u32::MAX as u64, u32::MAX as u64]);
    assert_eq!(find("ret_u64"), vec![(u32::MAX - 1) as u64, u32::MAX as u64]);
    assert_eq!(find("tail_u128"), vec![(u32::MAX - 2) as u64, u32::MAX as u64, 0, 0]);
    assert_eq!(find("ret_u256"), vec![(u32::MAX - 3) as u64, u32::MAX as u64, 0, 0, 0, 0, 0, 0]);
    assert_eq!(find("lambda_u64"), vec![(u32::MAX - 4) as u64, u32::MAX as u64]);
    assert_eq!(find("member_u64"), vec![(u32::MAX - 5) as u64, u32::MAX as u64]);
    assert_eq!(find("assoc_u128"), vec![(u32::MAX - 6) as u64, u32::MAX as u64, 0, 0]);
    assert_eq!(find("member_u256"), vec![(u32::MAX - 7) as u64, u32::MAX as u64, 0, 0, 0, 0, 0, 0]);
}

#[test]
fn narrow_to_wide_uint_casts_zero_extend_without_split_bits() {
    let src = r#"
        fn from_u32_u64(x: u32) -> u64 {
            x as u64
        }

        fn from_u32_u128(x: u32) -> u128 {
            x as u128
        }

        fn from_bool_u256(b: bool) -> u256 {
            b as u256
        }

        fn main() {}
    "#;
    let defs = match run_with(
        src,
        "narrow_to_wide_zero_ext",
        None,
        &["from_u32_u64", "from_u32_u128", "from_bool_u256"],
        true,
    ) {
        Outcome::Executed(defs) => defs,
        other => panic!("expected compiled casts, got {other:?}"),
    };
    let state = psy_vm::dpn::eval::executor::InMemoryStateBackend::new();
    let ctx = psy_vm::dpn::eval::executor::ExecutionContext {
        user_id: 1,
        contract_id: 2,
        caller_contract_id: 0,
        checkpoint_id: 1,
        nonce: 0,
        start_session_user_balance: 0,
        user_public_key_hash: [0; 4],
        session_proof_tree_root: [0; 4],
        transaction_log: vec![],
        transaction_stack_hash: [0; 4],
    };
    for def in &defs {
        assert!(
            !def.definitions.iter().any(|op| matches!(op.op_type, DPNOpType::SplitBits | DPNOpType::SumBits)),
            "cast `{}` unexpectedly emitted bit splitting: {:?}",
            def.name,
            def.definitions
        );
    }
    let find_fn = |name: &str| defs.iter().find(|d| d.name == name).unwrap();
    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state.clone());
    assert_eq!(vm.execute(find_fn("from_u32_u64"), &ctx, &[42]).unwrap().outputs, vec![42, 0]);
    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state.clone());
    assert_eq!(vm.execute(find_fn("from_u32_u128"), &ctx, &[99]).unwrap().outputs, vec![99, 0, 0, 0]);
    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state);
    assert_eq!(vm.execute(find_fn("from_bool_u256"), &ctx, &[1]).unwrap().outputs, vec![1, 0, 0, 0, 0, 0, 0, 0]);
}

#[test]
fn wide_uint_compound_assign_folds_constants_and_checks_errors() {
    let ok_src = r#"
        fn add_const() -> u64 {
            let mut x: u64 = 10;
            x += 5;
            x
        }
        fn main() {}
    "#;
    let defs = match run_with(ok_src, "wide_compound_fold", None, &["add_const"], true) {
        Outcome::Executed(defs) => defs,
        other => panic!("expected folded compound assignment, got {other:?}"),
    };
    assert!(
        defs[0].definitions.iter().all(|op| op.op_type == DPNOpType::ConstantU32),
        "constant compound assign should fold to constants: {:?}",
        defs[0].definitions
    );
    let state = psy_vm::dpn::eval::executor::InMemoryStateBackend::new();
    let ctx = psy_vm::dpn::eval::executor::ExecutionContext {
        user_id: 1,
        contract_id: 2,
        caller_contract_id: 0,
        checkpoint_id: 1,
        nonce: 0,
        start_session_user_balance: 0,
        user_public_key_hash: [0; 4],
        session_proof_tree_root: [0; 4],
        transaction_log: vec![],
        transaction_stack_hash: [0; 4],
    };
    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(state);
    assert_eq!(vm.execute(&defs[0], &ctx, &[]).unwrap().outputs, vec![15, 0]);

    let overflow_src = r#"
        fn main() -> u64 {
            let mut x: u64 = 18446744073709551615;
            x += 1;
            x
        }
    "#;
    match run_with(overflow_src, "wide_compound_overflow", None, &["main"], false) {
        Outcome::Failed(msg) => assert!(msg.contains("ArithmeticOverflow"), "unexpected error: {msg}"),
        other => panic!("expected overflow diagnostic, got {other:?}"),
    }

    let div_zero_src = r#"
        fn main() -> u64 {
            let mut x: u64 = 10;
            x /= 0;
            x
        }
    "#;
    match run_with(div_zero_src, "wide_compound_div_zero", None, &["main"], false) {
        Outcome::Failed(msg) => assert!(msg.contains("DivisionByZero"), "unexpected error: {msg}"),
        other => panic!("expected division-by-zero diagnostic, got {other:?}"),
    }
}

#[test]
fn invalid_mem_and_secp256k1_intrinsic_types_return_diagnostics() {
    let cases = [
        (
            "size_of_trait",
            r#"
            use std::prelude::*;
            pub trait Marker {}
            fn main() -> Felt { size_of::<Marker>() }
            "#,
        ),
        (
            "transmute_to_trait",
            r#"
            use std::prelude::*;
            pub trait Marker {}
            fn main() -> Marker { transmute::<Marker, Felt>(1) }
            "#,
        ),
    ];
    for (label, src) in cases {
        match run_with(src, label, None, &["main"], false) {
            Outcome::Failed(msg) => assert!(
                msg.contains("InvalidGenericArguments") || msg.contains("sized type"),
                "unexpected diagnostic for `{label}`: {msg}"
            ),
            other => panic!("expected diagnostic for `{label}`, got {other:?}"),
        }
    }

    let context_path = crate::std_override_tests::std_context_path();
    let original_context = fs::read_to_string(&context_path).expect("read std context.psy");
    let bad_std_calls = [
        (
            "transmute_from_fn",
            "pub fn bad_helper() -> Felt { 1 }\npub fn bad_transmute() -> Felt { __mem_transmute::<Felt>(bad_helper) }",
        ),
        (
            "secp_bad_pk",
            "pub fn bad_secp_pk() -> bool { __secp256k1_verify([0u32; 8], [0, 0, 0, 0], [0u32; 16]) }",
        ),
        (
            "secp_bad_msg",
            "pub fn bad_secp_msg() -> bool { __secp256k1_verify([0u32; 16], 1, [0u32; 16]) }",
        ),
        (
            "secp_bad_sig",
            "pub fn bad_secp_sig() -> bool { __secp256k1_verify([0u32; 16], [0, 0, 0, 0], [0; 16]) }",
        ),
    ];
    for (label, probe) in bad_std_calls {
        let mut graph = psy_common::Graph::new();
        let entry = std::path::PathBuf::from(format!("/virtual/{label}.psy"));
        graph.add_node(entry.clone());
        let err = match interpret_virtual_files(
            None,
            vec!["main".to_string()],
            graph,
            vec![
                (entry, std::sync::Arc::from("fn main() {}")),
                (context_path.clone(), std::sync::Arc::from(format!("{original_context}\n{probe}\n"))),
            ],
        ) {
            Ok(_) => panic!("expected diagnostic for `{label}`"),
            Err(err) => err,
        };
        let msg = format!("{err:#}");
        assert!(
            msg.contains("TypeMismatch") || msg.contains("GenericParameterMismatch") || msg.contains("sized type"),
            "unexpected diagnostic for `{label}`: {msg}"
        );
    }
}

#[test]
fn trait_default_methods_compile_in_declaration_order() {
    let src = r#"
        pub trait OrderedDefaults {
            pub fn m_first() -> Felt { 1 }
            pub fn m_second() -> Felt { 2 }
            pub fn m_third() -> Felt { 3 }
            pub fn m_fourth() -> Felt { 4 }
        }

        pub struct Unit {}

        impl OrderedDefaults for Unit {}

        fn main() -> Felt {
            Unit::m_first() + Unit::m_second() + Unit::m_third() + Unit::m_fourth()
        }
    "#;
    let expected = vec!["m_first", "m_second", "m_third", "m_fourth"];
    for run_idx in 0..10 {
        let path = temp_psy_path(&format!("trait_default_order_{run_idx}"));
        fs::write(&path, src).unwrap();
        let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
        let (typechecker, ctx) = interpreter.typecheck_single(path.clone()).unwrap();
        let _ = fs::remove_file(&path);
        let impl_names: Vec<String> = typechecker
            .program
            .defs
            .iter()
            .filter_map(|def| def.as_trait_impl())
            .find(|ti| ctx.ident(ctx.symbols[ti.ty].name()).0 == "Unit")
            .unwrap()
            .body
            .iter()
            .map(|&def_id| {
                let name_id = typechecker.program[def_id].as_function().unwrap().name.id;
                ctx.ident(name_id).0.to_string()
            })
            .collect();
        assert_eq!(impl_names, expected, "run {run_idx} changed default method order");
    }
}

#[test]
fn language_feature_matrix_executes_end_to_end() {
    let source = r#"
        use std::prelude::*;

        pub struct Counter {
            pub count: Felt,
            pub tag: u32,
        }

        impl Counter {
            pub fn bump(mut self: Self, step: Felt) -> Self {
                self.count += step;
                self.tag += 1u32;
                return self;
            }
        }

        pub struct Pair<A, B> {
            pub left: A,
            pub right: B,
        }

        pub trait Combine<T> {
            pub type Out;
            pub fn combine(self: Self, other: T) -> Self::Out;
        }

        impl Combine<Felt> for Pair<Felt, u32> {
            pub type Out = (Felt, u32);
            pub fn combine(self: Self, other: Felt) -> Self::Out {
                return (self.left + other, self.right + 1u32);
            }
        }

        fn apply_twice(f: fn(Felt) -> Felt, x: Felt) -> Felt {
            return f(f(x));
        }

        fn add_three(x: Felt) -> Felt {
            return x + 3;
        }

        fn sum_array<N: Felt>(arr: [Felt; N]) -> Felt {
            let mut total: Felt = 0;
            for i in 0..N {
                total += arr[i];
            }
            return total;
        }

        fn dispatch_trait<T: Combine<Felt>>(value: T, rhs: Felt) -> T::Out {
            return <T as Combine<Felt>>::combine(value, rhs);
        }

        fn main(flag: bool) -> Felt {
            let mut c = Counter { count: 1, tag: 0u32 };
            c = c.bump(4).bump(5);
            assert_eq(c.count, 10, "mut self count");
            assert_eq(c.tag, 2u32, "mut self tag");

            let inc = |v: Felt| -> Felt { return v + 2; };
            let fn_res = apply_twice(add_three, 1) + inc(10);
            assert_eq(fn_res, 19, "first class and lambda");

            let nested: ((Felt, u32), bool) = ((3, 4u32), true);
            assert_eq(nested.0.0, 3, "nested tuple felt");
            assert_eq(nested.0.1, 4u32, "nested tuple u32");

            let mut arr: [Felt; 3] = [2; 3];
            arr[1] = 5;
            assert_eq(sum_array::<3>(arr), 9, "generic array sum");

            let pair = Pair { left: 20, right: 7u32 };
            let combined: (Felt, u32) = dispatch_trait::<Pair<Felt, u32>>(pair, 2);
            assert_eq(combined.0, 22, "assoc type felt");
            assert_eq(combined.1, 8u32, "assoc type u32");

            let mut tier: Felt = if flag {
                1
            } else if combined.0 > 20 {
                2
            } else {
                3
            };
            let matched: Felt = match combined.1 {
                0u32 => 10,
                8u32 => 20,
                _ => 30,
            };
            let mut spins: u32 = 0u32;
            while spins < 3u32 {
                tier += 1;
                spins += 1u32;
            }
            return fn_res + matched + tier;
        }
    "#;
    let defs = match run_with(source, "feature_matrix", None, &["main"], true) {
        Outcome::Executed(defs) => defs,
        other => panic!("feature matrix failed: {other:?}"),
    };
    let mut exec = psy_vm::dpn::vm::exec::SimpleDPNExecutor::<plonky2::field::goldilocks_field::GoldilocksField>::new();
    exec.inputs = vec![plonky2::field::types::Field::ZERO];
    for def in &defs[0].definitions { exec.process_var_def(def); }
    for assertion in &defs[0].assertions {
        assert_eq!(exec.resolve_target(assertion.left), exec.resolve_target(assertion.right), "assertion failed");
    }
    let out: Vec<u64> = exec.resolve_targets(&defs[0].circuit_outputs).into_iter().map(|v| plonky2::field::types::PrimeField64::to_canonical_u64(&v)).collect();
    assert_eq!(out, vec![19 + 20 + 5]);
}

#[test]
fn short_circuit_logical_rhs_gates_wide_uint_and_side_effects() {
    let source = r#"
        use std::prelude::*;

        #[derive(Event)]
        pub struct Flagged {
            pub amount: u64,
        }

        #[contract]
        #[derive(Storage)]
        pub struct GateVault {
            pub value: u64,
            pub list: [Felt; 3],
            pub ledger: Map<Hash, Hash, 4u32>,
        }

        fn record_and_check(c: GateVaultRef, amount: u64) -> bool {
            c.value = amount;
            c.list[1] = amount as Felt;
            c.ledger.insert([11, 0, 0, 0], [amount as Felt, 0, 0, 0]);
            Flagged { amount: amount }.emit();
            invoke_deferred::<Felt, [Felt; 1]>(9, 7, [amount as Felt]);
            return (amount / 2u64) > 0u64;
        }

        #[contract::write_method]
        pub fn run(gate: bool, amount: u64) -> (bool, bool, u64, Felt) {
            let c = GateVaultRef::new(ContractMetadata::current());
            c.value = 5u64;
            let and_res = gate && record_and_check(c, amount);
            let or_res = (!gate) || record_and_check(c, amount + 2u64);
            let read_sum = c.list[1] + c.ledger.get([11, 0, 0, 0])[0];
            return (and_res, or_res, c.value.get(), read_sum);
        }
    "#;
    let defs = match run_with(source, "short_circuit_side_effects", Some("GateVault"), &["run"], true) {
        Outcome::Executed(defs) => defs,
        other => panic!("short-circuit side-effect compile failed: {other:?}"),
    };
    let make_ctx = || psy_vm::dpn::eval::executor::ExecutionContext {
        user_id: 1, contract_id: 2, caller_contract_id: 0, checkpoint_id: 1, nonce: 0,
        start_session_user_balance: 0, user_public_key_hash: [0; 4], session_proof_tree_root: [0; 4],
        transaction_log: vec![], transaction_stack_hash: [0; 4],
    };
    let mut state = psy_vm::dpn::eval::executor::InMemoryStateBackend::new();
    let mut leaf = vec![0u64; 17];
    leaf[9] = 16;
    state.set_contract_leaf(2, leaf);

    let deferred_cmds = defs[0]
        .state_commands
        .iter()
        .filter(|cmd| matches!(cmd, psy_vm::dpn::ops::state_cmd::data::DPNStateCmd::InvokeExternalContractFunctionDeferred(_)))
        .count();
    assert_eq!(deferred_cmds, 2, "expected two gated deferred calls in compiled state commands");

    let mut vm_off = psy_vm::dpn::eval::executor::VmExecutor::new(state.clone());
    let off = vm_off.execute(&defs[0], &make_ctx(), &[0, 4, 0]).unwrap();
    assert!(off.success, "inactive short-circuit failed: {:?}", off.failure);
    assert_eq!(off.outputs, vec![0, 1, 5, 0, 0]);
    assert!(off.events.is_empty(), "short-circuited emit must not fire");
    assert_eq!(off.state_writes.iter().filter(|w| w.condition).count(), 1, "only unconditional c.value write should fire");

    let mut vm_on = psy_vm::dpn::eval::executor::VmExecutor::new(state);
    let on = vm_on.execute(&defs[0], &make_ctx(), &[1, 4, 0]).unwrap();
    assert!(on.success, "active short-circuit failed: {:?}", on.failure);
    assert_eq!(on.outputs, vec![1, 1, 6, 0, 12]);
    assert_eq!(on.events.len(), 2, "active path should emit twice");
    assert_eq!(on.state_writes.iter().filter(|w| w.condition).count(), 7, "active path must perform all gated writes");
}

#[test]
fn resolver_and_arithmetic_edge_paths_report_clean_diagnostics() {
    let valid_mod_paths = r#"
        pub mod inner {
            pub struct Boxed<T> {
                pub val: T,
            }
            pub fn unwrap_boxed(b: Boxed<Felt>) -> Felt {
                return b.val;
            }
            pub mod deep {
                use crate::inner::Boxed;
                pub fn pick(x: Felt) -> Felt {
                    return super::unwrap_boxed(Boxed { val: x });
                }
            }
        }
        fn main() -> Felt {
            return self::inner::deep::pick(42);
        }
    "#;
    expect_exec("resolver_valid_mod_paths", valid_mod_paths);

    let storage_arith = r#"
        #[contract]
        #[derive(Storage)]
        pub struct CounterBox {
            pub a: Felt,
            pub b: Felt,
        }
        #[contract::write_method]
        pub fn add_slots() -> Felt {
            let c = CounterBoxRef::new(ContractMetadata::current());
            c.a = 3;
            c.b = 4;
            return (c.a + 1) + (2 + c.b) + (c.a + c.b);
        }
    "#;
    match run_with(storage_arith, "storage_ref_arith", Some("CounterBox"), &["add_slots"], true) {
        Outcome::Executed(_) => {}
        other => panic!("StorageRef arithmetic failed: {other:?}"),
    }

    for (label, src, needle) in [
        ("super_at_root", "use super::foo; fn main() -> Felt { return 1; }", "NoParentModule"),
        ("missing_module", "use nope::foo; fn main() -> Felt { return 1; }", "ModuleNotFound"),
        ("private_module", "pub mod outer { mod hidden { pub fn f() -> Felt { 1 } } } fn main() -> Felt { outer::hidden::f() }", "ModuleNotPublic"),
        ("private_type", "pub mod inner { struct Secret {} pub fn f() -> Felt { 1 } } fn main() -> Felt { let x = inner::Secret {}; 1 }", "TypeNotPublic"),
        ("bool_add", "fn main() -> bool { return true + false; }", "TypeMismatch"),
        ("native_mismatch", "fn main() -> Felt { return 1 + 2u32; }", "TypeMismatch"),
        ("missing_add", "pub struct Tag {} fn main() -> Tag { return Tag {} + Tag {}; }", "UnresolvedMember"),
    ] {
        expect_failure(label, src, needle);
    }
}

#[test]
fn immutable_receiver_calling_mut_self_method_rejected() {
    let immutable_local = r#"
        struct Vault { pub bal: Felt }
        impl Vault {
            pub fn set_bal(mut self: Self, next: Felt) {
                assert(next > 0, "positive");
                self.bal = next;
            }
        }
        fn main() -> Felt {
            let v = Vault { bal: 1 };
            v.set_bal(9);
            return v.bal;
        }
    "#;
    expect_failure("immutable_local_mut_self", immutable_local, "ImmutableVariable");

    let immutable_field = r#"
        struct Vault { pub bal: Felt }
        impl Vault {
            pub fn set_bal(mut self: Self, next: Felt) {
                self.bal = next;
            }
        }
        struct Wrap { pub v: Vault }
        fn main() -> Felt {
            let w = Wrap { v: Vault { bal: 1 } };
            w.v.set_bal(9);
            return w.v.bal;
        }
    "#;
    expect_failure("immutable_field_mut_self", immutable_field, "ImmutableVariable");

    let immutable_param = r#"
        struct Vault { pub bal: Felt }
        impl Vault {
            pub fn set_bal(mut self: Self, next: Felt) {
                self.bal = next;
            }
        }
        fn bump(v: Vault) -> Felt {
            v.set_bal(9);
            return v.bal;
        }
        fn main() -> Felt {
            return bump(Vault { bal: 1 });
        }
    "#;
    expect_failure("immutable_param_mut_self", immutable_param, "ImmutableVariable");

    let mutable_local = r#"
        struct Vault { pub bal: Felt }
        impl Vault {
            pub fn set_bal(mut self: Self, next: Felt) {
                self.bal = next;
            }
        }
        fn main() -> Felt {
            let mut v = Vault { bal: 1 };
            v.set_bal(9);
            return v.bal;
        }
    "#;
    assert_eq!(eval_main_vm(mutable_local, "mutable_local_mut_self", &[]), vec![9]);
}

#[test]
fn generic_cast_eq_and_assert_eq_do_not_bind_type_variables() {
    let generic_cast = r#"
        struct Tag { pub x: Felt }
        fn bad_cast<T>(x: T) -> Felt {
            return x as Felt;
        }
        fn main() -> Felt {
            return bad_cast::<Tag>(Tag { x: 1 });
        }
    "#;
    expect_failure("generic_cast_rejected", generic_cast, "InvalidCast");

    let generic_eq = r#"
        struct Tag { pub x: Felt }
        fn bad_eq<T>(a: T, b: T) -> bool {
            return a == b;
        }
        fn main() -> bool {
            return bad_eq::<Tag>(Tag { x: 1 }, Tag { x: 2 });
        }
    "#;
    expect_failure("generic_eq_rejected", generic_eq, "UnresolvedMember");

    let generic_assert_eq = r#"
        struct Tag { pub x: Felt }
        fn bad_assert_eq<T>(a: T, b: T) {
            assert_eq(a, b, "same");
        }
        fn main() {
            bad_assert_eq::<Tag>(Tag { x: 1 }, Tag { x: 2 });
        }
    "#;
    expect_failure("generic_assert_eq_rejected", generic_assert_eq, "UnresolvedMember");

    let generic_trait_eq_and_const_cast = r#"
        trait CustomEq<Rhs> {
            pub fn eq(self: Self, rhs: Rhs) -> bool;
        }
        struct Boxed { pub v: Felt }
        impl CustomEq<Boxed> for Boxed {
            pub fn eq(self: Self, rhs: Boxed) -> bool {
                return self.v == rhs.v;
            }
        }
        fn check_eq<T: CustomEq<T>>(a: T, b: T) -> bool {
            assert_eq(a, b, "must match");
            return a == b;
        }
        fn widen_const<N: u32>() -> Felt {
            return N as Felt;
        }
        fn eq_does_not_bind_t_to_bool<T>(a: T, b: T) -> T {
            let same = a == b;
            assert(same, "same");
            return a;
        }
        fn main() -> Felt {
            let ok = check_eq::<Boxed>(Boxed { v: 5 }, Boxed { v: 5 });
            assert(ok, "eq true");
            let kept: u32 = eq_does_not_bind_t_to_bool::<u32>(3u32, 3u32);
            assert_eq(kept, 3u32, "u32 preserved");
            return widen_const::<7u32>();
        }
    "#;
    assert_eq!(eval_main_vm(generic_trait_eq_and_const_cast, "generic_trait_eq_const_cast", &[]), vec![7]);
}

#[test]
fn other_user_state_reads_guard_dynamic_and_aliased_user_id() {
    let source = r#"
        use std::prelude::*;

        #[contract]
        #[derive(Storage)]
        pub struct Vault {
            pub bal: Felt,
            pub balances: Map<Felt, Felt, 4u32>,
        }

        #[contract::view_method]
        pub fn read_dynamic(target_user: Felt) -> Felt {
            let other = VaultRef::new(ContractMetadata::new(get_contract_id(), target_user));
            return other.bal.get();
        }

        #[contract::view_method]
        pub fn read_aliased_branch(other_user: Felt, use_self: bool) -> Felt {
            let mut target = other_user;
            if use_self {
                target = get_user_id();
            };
            let h: Hash = imt_get_other_user(4, target, get_contract_id(), get_user_public_key_hash(), 4, 4);
            let exists: bool = imt_contains_other_user(4, target, get_contract_id(), get_user_public_key_hash(), 4, 4);
            let slot: Hash = get_other_user_contract_state_hash_at(4, target, get_contract_id(), 0);
            return h[0] + (exists as Felt) + slot[0];
        }

        #[contract::view_method]
        pub fn read_direct_self() -> Felt {
            let self_uid: Felt = get_user_id();
            let current = VaultRef::new(ContractMetadata::new(get_contract_id(), self_uid));
            return current.bal.get();
        }
    "#;

    let defs = match run_with(
        source,
        "other_user_alias_guard",
        Some("Vault"),
        &["read_dynamic", "read_aliased_branch", "read_direct_self"],
        true,
    ) {
        Outcome::Executed(defs) => defs,
        other => panic!("expected contract compilation to succeed, got: {other:?}"),
    };

    let dynamic = defs.iter().find(|d| d.name == "read_dynamic").expect("read_dynamic");
    assert!(
        dynamic
            .assertions
            .iter()
            .any(|a| a.message.contains("other-user state read must not alias current user_id")),
        "dynamic target_user storage read must emit non-self assertion: {:?}",
        dynamic.assertions
    );

    let aliased = defs.iter().find(|d| d.name == "read_aliased_branch").expect("read_aliased_branch");
    let alias_assert_count = aliased
        .assertions
        .iter()
        .filter(|a| a.message.contains("other-user state read must not alias current user_id"))
        .count();
    assert!(
        alias_assert_count >= 3,
        "aliased IMT/hash other-user reads must each emit non-self assertion, got {alias_assert_count}: {:?}",
        aliased.assertions
    );

    let direct_self = defs.iter().find(|d| d.name == "read_direct_self").expect("read_direct_self");
    assert!(
        !direct_self
            .assertions
            .iter()
            .any(|a| a.message.contains("other-user state read must not alias current user_id")),
        "direct get_user_id() read must route to live self-user state without other-user assertion: {:?}",
        direct_self.assertions
    );
}

#[test]
fn contract_rejects_second_map_and_admits_single_namespaced_map() {
    let two_maps_source = r#"
        #[contract]
        #[derive(Storage)]
        pub struct TwoMaps {
            pub first: Map<Hash, Hash, 64u32>,
            pub second: Map<Hash, Hash, 64u32>,
        }

        #[contract::method]
        pub fn write_both(k: Hash, v: Hash) {
            let state = TwoMapsRef::new(ContractMetadata::current());
            state.first.set(k, v);
            state.second.set(k, v);
        }
    "#;
    match run_with(two_maps_source, "two_maps_rejected", Some("TwoMaps"), &["write_both"], true) {
        Outcome::Failed(err) => {
            assert!(
                err.contains("Only one Map is currently supported per contract")
                    && err.contains("NamespacedMap"),
                "unexpected preprocess error: {err}"
            );
        }
        other => panic!("expected two-Map contract to fail preprocessing, got: {other:?}"),
    }

    let namespaced_source = r#"
        #[contract]
        #[derive(Storage)]
        pub struct SingleNamespacedMap {
            pub entries: NamespacedMap<Hash, Hash, 64u32>,
        }

        #[contract::method]
        pub fn write_two_namespaces(k: Hash, v1: Hash, v2: Hash) {
            let state = SingleNamespacedMapRef::new(ContractMetadata::current());
            state.entries.set(1, k, v1);
            state.entries.set(2, k, v2);
        }
    "#;
    match run_with(
        namespaced_source,
        "single_namespaced_map_ok",
        Some("SingleNamespacedMap"),
        &["write_two_namespaces"],
        true,
    ) {
        Outcome::Executed(defs) => {
            assert_eq!(defs.len(), 1);
            assert_eq!(defs[0].name, "write_two_namespaces");
        }
        other => panic!("expected single NamespacedMap contract to succeed, got: {other:?}"),
    }
}

#[test]
fn const_wide_uint_cast_to_bool_returns_invalid_cast_without_panic() {
    let bad_u64 = r#"
        const X: u64 = 1u64;
        fn main() -> bool {
            return X as bool;
        }
    "#;
    match run_with(bad_u64, "const_u64_as_bool", None, &["main"], false) {
        Outcome::Failed(err) => {
            assert!(
                err.contains("InvalidCast") && err.contains("u64 as bool"),
                "expected InvalidCast with 'u64 as bool', got: {err}"
            );
        }
        other => panic!("expected InvalidCast failure for const u64 as bool, got: {other:?}"),
    }

    let bad_u128 = r#"
        const X: u128 = 1u128;
        fn main() -> bool {
            return X as bool;
        }
    "#;
    match run_with(bad_u128, "const_u128_as_bool", None, &["main"], false) {
        Outcome::Failed(err) => {
            assert!(
                err.contains("InvalidCast") && err.contains("u128 as bool"),
                "expected InvalidCast with 'u128 as bool', got: {err}"
            );
        }
        other => panic!("expected InvalidCast failure for const u128 as bool, got: {other:?}"),
    }

    let valid_casts = r#"
        const X: u64 = 1u64;
        const Y: u32 = 1u32;
        fn main() -> Felt {
            let a: u32 = X as u32;
            let b: Felt = X as Felt;
            let c: u128 = X as u128;
            let d: bool = Y as bool;
            assert(a == 1u32);
            assert(c == 1u128);
            assert(d);
            return b;
        }
    "#;
    match run_with(valid_casts, "valid_const_int_casts", None, &["main"], false) {
        Outcome::Executed(defs) => assert_eq!(defs.len(), 1),
        other => panic!("expected valid const integer casts to succeed, got: {other:?}"),
    }
}

#[test]
fn cyclic_generic_bounds_in_cast_and_eq_do_not_stack_overflow() {
    let cyclic = r#"
        fn cmp<T: U, U: T>(a: T, b: U) -> bool {
            return a == b;
        }
        fn cast_cycle<T: U, U: T>(a: T) -> Felt {
            return a as Felt;
        }
        fn main() -> Felt {
            return 0;
        }
    "#;
    // Must terminate cleanly (either structured sema error or success) without stack overflow.
    let outcome = run_with(cyclic, "cyclic_generic_bounds", None, &["main"], false);
    assert!(
        matches!(outcome, Outcome::Failed(_) | Outcome::Executed(_)),
        "expected clean termination for cyclic generic bounds, got: {outcome:?}"
    );
}

#[test]
fn foreign_storage_ref_writes_and_compound_assignments_are_rejected() {
    let cases: &[(&str, &str)] = &[
        ("assign_felt", "other.alice = 1;"),
        ("add_assign_felt", "other.alice += 1;"),
        ("sub_assign_felt", "other.alice -= 1;"),
        ("set_felt", "other.alice.set(1);"),
        ("assign_from_local", "other.alice = local.bob;"),
        ("assign_same_contract_other_user", "let o = PairRef::new(ContractMetadata::new(get_contract_id(), other_uid)); o.alice = 1;"),
        ("assign_other_contract_same_user", "let o = PairRef::new(ContractMetadata::new(other_cid, get_user_id())); o.alice = 1;"),
        ("alias_assign", "let r = other.alice; r = 1;"),
        ("alias_compound", "let r = other.alice; r += 1;"),
        ("alias_set", "let r = other.alice; r.set(1);"),
        ("helper_call", "write_slot(other.alice);"),
        ("generic_copy_dest", "copy(other.alice, local.bob);"),
        ("if_merged_ref", "let r = if cond { local.alice } else { other.alice }; r = 1;"),
        ("ufcs_set", "<StorageRef<Felt>>::set(other.alice, 1);"),
        ("trait_ufcs_eq_assign", "<StorageRef<Felt> as EqAssign<Felt>>::eq_assign(other.alice, 1);"),
        ("struct_literal_meta", "let m = ContractMetadata { contract_state_tree_height: get_contract_state_tree_height(other_cid), contract_id: other_cid, user_id: other_uid }; let r = StorageRef::<Felt> { offset: 0, metadata: m }; r.set(1);"),
        ("array_of_refs_assign", "let refs: [StorageRef<Felt>; 2] = [local.alice, other.bob]; refs = [1, 2];"),
        ("mutated_metadata", "let mut r = local.alice; r.metadata = ContractMetadata::new(other_cid, other_uid); r.set(1);"),
        ("dead_branch_assign", "if false { other.alice = 1; };"),
        ("array_assign", "other.arr = [1, 2];"),
        ("array_set", "other.arr.set([1, 2]);"),
        ("array_index_assign", "other.arr[0] = 1;"),
        ("array_index_add_assign", "other.arr[0] += 1;"),
        ("array_index_set", "other.arr[0].set(1);"),
        ("array_dynamic_index_assign", "other.arr.index(idx) = 1;"),
        ("whole_struct_assign", "other = Pair { alice: 1, bob: 2, arr: [3, 4], inner: Inner { score: 5 } };"),
        ("whole_struct_set", "other.set(Pair { alice: 1, bob: 2, arr: [3, 4], inner: Inner { score: 5 } });"),
        ("nested_ref_field_assign", "other.inner.score = 1;"),
        ("nested_ref_assign", "other.inner = Inner { score: 1 };"),
    ];

    for (label, stmt) in cases {
        let source = format!(
            r#"
            #[derive(Storage)]
            pub struct Inner {{
                pub score: Felt,
            }}

            #[contract]
            #[derive(Storage)]
            pub struct Pair {{
                pub alice: Felt,
                pub bob: Felt,
                pub arr: [Felt; 2],
                #[ref]
                pub inner: Inner,
            }}

            fn write_slot(r: StorageRef<Felt>) {{
                r.set(7);
            }}

            fn copy<T: Storage>(dst: StorageRef<T>, src: StorageRef<T>) {{
                dst = src;
            }}

            #[contract::contract_method]
            pub fn run(other_cid: Felt, other_uid: Felt, idx: Felt, cond: bool) {{
                let local = PairRef::new(ContractMetadata::current());
                let other = PairRef::new(ContractMetadata::new(other_cid, other_uid));
                {stmt}
            }}
            "#
        );
        expect_failure_with(label, &source, Some("Pair"), &["run"], "ForeignStorageWrite");
    }

    let map_cases: &[(&str, &str)] = &[
        ("map_insert", "other.map.insert(key, val);"),
        ("map_set", "other.map.set(key, val);"),
        ("map_insert_ns", "other.map.insert_ns(1, key, val);"),
        ("map_set_ns", "other.map.set_ns(1, key, val);"),
        ("map_u64_set_value", "other_u64.values.set_value(key, 5u64);"),
        ("map_u128_set_value", "other_u128.values.set_value(key, 5u128);"),
        ("map_u256_set_value", "other_u256.values.set_value(key, 5u256);"),
        ("ns_map_insert", "other_ns.ns.insert(1, key, val);"),
        ("ns_map_set", "other_ns.ns.set(1, key, val);"),
        ("ns_map_u64_set_value", "other_ns_u64.ns.set_value(1, key, 5u64);"),
    ];

    for (label, stmt) in map_cases {
        let source = format!(
            r#"
            #[contract]
            #[derive(Storage)]
            pub struct MapStore {{
                pub map: Map<Hash, Hash, 4u32>,
            }}

            #[contract]
            #[derive(Storage)]
            pub struct U64MapStore {{
                pub values: Map<Hash, u64, 4u32>,
            }}

            #[contract]
            #[derive(Storage)]
            pub struct U128MapStore {{
                pub values: Map<Hash, u128, 4u32>,
            }}

            #[contract]
            #[derive(Storage)]
            pub struct U256MapStore {{
                pub values: Map<Hash, u256, 4u32>,
            }}

            #[contract]
            #[derive(Storage)]
            pub struct NsMapStore {{
                pub ns: NamespacedMap<Hash, Hash, 4u32>,
            }}

            #[contract]
            #[derive(Storage)]
            pub struct NsU64MapStore {{
                pub ns: NamespacedMap<Hash, u64, 4u32>,
            }}

            #[contract::contract_method]
            pub fn run(other_cid: Felt, other_uid: Felt, key: Hash, val: Hash) {{
                let other = MapStoreRef::new(ContractMetadata::new(other_cid, other_uid));
                let other_u64 = U64MapStoreRef::new(ContractMetadata::new(other_cid, other_uid));
                let other_u128 = U128MapStoreRef::new(ContractMetadata::new(other_cid, other_uid));
                let other_u256 = U256MapStoreRef::new(ContractMetadata::new(other_cid, other_uid));
                let other_ns = NsMapStoreRef::new(ContractMetadata::new(other_cid, other_uid));
                let other_ns_u64 = NsU64MapStoreRef::new(ContractMetadata::new(other_cid, other_uid));
                {stmt}
            }}
            "#
        );
        expect_failure_with(label, &source, Some("MapStore"), &["run"], "ForeignStorageWrite");
    }

    let remove_source = r#"
        #[contract]
        #[derive(Storage)]
        pub struct MapStore {
            pub map: Map<Hash, Hash, 4u32>,
        }

        #[contract::contract_method]
        pub fn run(other_cid: Felt, other_uid: Felt, key: Hash) {
            let other = MapStoreRef::new(ContractMetadata::new(other_cid, other_uid));
            other.map.remove(key);
        }
    "#;
    expect_failure_with("map_remove", remove_source, Some("MapStore"), &["run"], "unresolved member");

    let raw_ns_source = r#"
        #[contract]
        #[derive(Storage)]
        pub struct MapStore {
            pub map: Map<Hash, Hash, 4u32>,
        }

        #[contract::contract_method]
        pub fn run(other_cid: Felt, other_uid: Felt, key: Hash, val: Hash) {
            let raw: StorageRef<NamespacedMap<Hash, Hash, 4u32>> =
                StorageRef::new(0, ContractMetadata::new(other_cid, other_uid));
            raw.insert(1, key, val);
        }
    "#;
    expect_failure_with("storage_ref_ns_map_insert", raw_ns_source, Some("MapStore"), &["run"], "unresolved member");
}

#[test]
fn self_storage_writes_and_foreign_storage_reads_succeed() {
    let source = r#"
        #[derive(Storage)]
        pub struct Inner {
            pub score: Felt,
        }

        #[contract]
        #[derive(Storage)]
        pub struct Pair {
            pub alice: Felt,
            pub bob: Felt,
            pub arr: [Felt; 2],
            #[ref]
            pub inner: Inner,
        }

        #[contract]
        #[derive(Storage)]
        pub struct MapStore {
            pub map: Map<Hash, Hash, 4u32>,
        }

        #[contract]
        #[derive(Storage)]
        pub struct NsMapStore {
            pub ns: NamespacedMap<Hash, Hash, 4u32>,
        }

        fn copy<T: Storage>(dst: StorageRef<T>, src: StorageRef<T>) {
            dst = src;
        }

        #[contract::contract_method]
        pub fn run(other_cid: Felt, other_uid: Felt, key: Hash, val: Hash) -> Felt {
            let local = PairRef::new(ContractMetadata::current());
            let other = PairRef::new(ContractMetadata::new(other_cid, other_uid));
            let self_via_new = PairRef::new(ContractMetadata::new(get_contract_id(), get_user_id()));

            local.alice = 1;
            local.alice += 2;
            local.alice.set(3);
            local.arr = [1, 2];
            local.arr[0] = 4;
            local.arr[0] += 5;
            local.inner.score = 6;
            local.inner = Inner { score: 7 };
            local = Pair { alice: 8, bob: 9, arr: [10, 11], inner: Inner { score: 12 } };
            self_via_new.alice = 13;

            local.alice = other.bob;
            local.alice += other.bob;
            copy(local.bob, other.alice);

            let local_map = MapStoreRef::new(ContractMetadata::current());
            let other_map = MapStoreRef::new(ContractMetadata::new(other_cid, other_uid));
            local_map.map.insert(key, val);
            local_map.map.set_ns(1, key, val);

            let local_ns = NsMapStoreRef::new(ContractMetadata::current());
            let other_ns = NsMapStoreRef::new(ContractMetadata::new(other_cid, other_uid));
            local_ns.ns.insert(1, key, val);

            let a = other.alice.get();
            let b = other.arr[0].get();
            let c = other.arr.get()[1];
            let d = other.inner.score.get();
            let e = other_map.map.get(key)[0];
            let f = other_map.map.contains(key) as Felt;
            let g = other_map.map.get_ns(1, key)[0];
            let h = other_ns.ns.get(1, key)[0];
            a + b + c + d + e + f + g + h
        }
    "#;
    match run_with(source, "self_writes_and_foreign_reads", Some("Pair"), &["run"], true) {
        Outcome::Executed(defs) => assert_eq!(defs.len(), 1),
        other => panic!("expected self writes and foreign reads to compile cleanly, got: {other:?}"),
    }
}

#[test]
fn mut_self_preserves_arg_mutations_across_variable_field_array_and_tuple_paths() {
    let source = r#"
        pub struct Account {
            pub count: Felt,
            pub val: Felt,
        }

        impl Account {
            pub fn bump(mut self) -> Felt {
                self.count = self.count + 1;
                self.count * 10
            }

            pub fn set(mut self, next: Felt) -> Felt {
                self.val = next;
                self.count * 100 + self.val
            }
        }

        pub struct Outer {
            pub account: Account,
            pub tag: Felt,
        }

        impl Outer {
            pub fn bump_account(mut self) -> Felt {
                self.tag = self.tag + 1;
                self.account.bump()
            }
        }

        pub struct Holder {
            pub entries: [(Felt, Account); 2],
        }

        fn main() -> (Felt, Felt, Felt, Felt, Felt, Felt, Felt, Felt) {
            // 1. Direct variable place (empty path)
            let mut account = Account { count: 0, val: 0 };
            let r_var = account.set(account.bump());
            let s_var = account.count * 100 + account.val;

            // 2. Struct field path (same field and parent-mutating arg)
            let mut outer = Outer { account: Account { count: 0, val: 0 }, tag: 0 };
            outer.account.set(outer.account.bump());
            let r_field = outer.account.set(outer.bump_account());
            let s_field = outer.tag * 1000 + outer.account.count * 100 + outer.account.val;

            // 3. Array element path (constant index + index mutated inside arg)
            let mut accounts = [Account { count: 0, val: 0 }, Account { count: 2, val: 0 }];
            accounts[1].set(accounts[1].bump());
            let mut idx: Felt = 0;
            accounts[idx].set({
                idx = 1;
                accounts[0].bump()
            });
            let s_arr = accounts[0].count * 10000 + accounts[0].val * 100 + accounts[1].count * 10 + accounts[1].val;

            // 4. Tuple element path
            let mut pair = (Account { count: 1, val: 0 }, Account { count: 5, val: 0 });
            pair.0.set(pair.0.bump());
            let s_tuple = pair.0.count * 100 + pair.0.val + pair.1.count * 1000;

            // 5. Combined field -> array -> tuple path
            let mut holder = Holder {
                entries: [(7, Account { count: 0, val: 0 }), (9, Account { count: 3, val: 0 })],
            };
            holder.entries[1].1.set(holder.entries[1].1.bump());
            let s_nested = holder.entries[1].0 * 1000 + holder.entries[1].1.count * 100 + holder.entries[1].1.val;

            // 6. By-value isolation preserved (mut self is not a reference)
            let mut copy = account;
            copy.bump();
            let s_by_val = account.count * 10 + copy.count;

            (r_var, s_var, r_field, s_field, s_arr, s_tuple, s_nested, s_by_val)
        }
    "#;
    let defs = match run(source, "mut_self_arg_mutation_paths") {
        Outcome::Executed(defs) => defs,
        other => panic!("expected execution, got: {other:?}"),
    };
    assert_eq!(defs.len(), 1);
    assert_eq!(
        defs[0].circuit_outputs,
        vec![
            110,   // r_var: count=1, val=10
            110,   // s_var: count=1, val=10
            220,   // r_field: count=2, val=20
            1220,  // s_field: tag=1, count=2, val=20
            11060, // s_arr: accounts[0]=(1,10)->11000, accounts[1]=(3,30)->30+30=60
            5220,  // s_tuple: pair.1.count=5->5000, pair.0=(2,20)->220
            9440,  // s_nested: entry[1].0=9->9000, entry[1].1=(4,40)->440
            12,    // s_by_val: account.count=1, copy.count=2
        ]
    );
}

#[test]
fn mut_self_preserves_arg_mutations_on_dynamic_array_index() {
    let source = r#"
        pub struct Account {
            pub count: Felt,
            pub val: Felt,
        }

        impl Account {
            pub fn bump(mut self) -> Felt {
                self.count = self.count + 1;
                self.count * 10
            }

            pub fn set(mut self, next: Felt) -> Felt {
                self.val = next;
                self.count * 100 + self.val
            }
        }

        #[contract]
        #[derive(Storage)]
        pub struct Dummy {
            pub x: Felt,
        }

        #[contract::contract_method]
        pub fn run(idx: Felt) -> (Felt, Felt, Felt) {
            let mut accounts = [Account { count: 0, val: 0 }, Account { count: 2, val: 0 }];
            let ret = accounts[idx].set(accounts[idx].bump());
            let s0 = accounts[0].count * 100 + accounts[0].val;
            let s1 = accounts[1].count * 100 + accounts[1].val;
            (ret, s0, s1)
        }
    "#;
    let defs = match run_with(source, "mut_self_dynamic_array_index", Some("Dummy"), &["run"], true) {
        Outcome::Executed(defs) => defs,
        other => panic!("expected compiled circuit, got: {other:?}"),
    };
    let def = defs.iter().find(|d| d.name == "run").expect("missing run");
    let ctx = psy_vm::dpn::eval::executor::ExecutionContext {
        user_id: 1,
        contract_id: 9,
        caller_contract_id: 0,
        checkpoint_id: 0,
        nonce: 0,
        start_session_user_balance: 0,
        user_public_key_hash: [0; 4],
        session_proof_tree_root: [0; 4],
        transaction_log: vec![],
        transaction_stack_hash: [0; 4],
    };
    let mut vm = psy_vm::dpn::eval::executor::VmExecutor::new(psy_vm::dpn::eval::executor::InMemoryStateBackend::new());
    let res0 = vm.execute(def, &ctx, &[0]).expect("vm execute idx=0");
    assert!(res0.success, "idx=0 failed: {:?}", res0.failure);
    assert_eq!(res0.outputs, vec![110, 110, 200]);

    let res1 = vm.execute(def, &ctx, &[1]).expect("vm execute idx=1");
    assert!(res1.success, "idx=1 failed: {:?}", res1.failure);
    assert_eq!(res1.outputs, vec![330, 0, 330]);
}
