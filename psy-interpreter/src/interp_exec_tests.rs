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
// Formatter grammar coverage: enums, traits, impls, type aliases, consts.
//
// `typecheck_*` pipelines format only the user module, so definition kinds
// that appear nowhere else in test fixtures (enum struct/tuple variants,
// trait associated types with constraints, impl blocks) never reach
// psy-fmt. This suite parses and formats such a program directly.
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
fn formatter_renders_enums_traits_impls_and_aliases() {
    let output = format_source(
        r#"
        pub enum Shape {
            Point,
            Rect(Felt, u32),
            Circle {
                pub radius: Felt,
            },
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

    // Enum with all three variant kinds.
    assert!(output.contains("enum Shape"), "missing enum:\n{output}");
    assert!(output.contains("Point,"), "missing basic variant:\n{output}");
    assert!(output.contains("Rect(Felt, u32)"), "missing tuple variant:\n{output}");
    assert!(output.contains("Circle {"), "missing struct variant:\n{output}");
    assert!(output.contains("radius: Felt"), "missing struct variant field:\n{output}");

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
    assert!(output.contains("const MAX:Felt = 10"), "missing const:\n{output}");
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
