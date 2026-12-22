use std::{path::PathBuf, sync::Arc};
use plonky2::{
    field::{goldilocks_field::GoldilocksField as F, types::{Field, PrimeField64}},
    hash::hash_types::HashOutTarget,
    iop::witness::{PartialWitness, WitnessWrite},
    plonk::{circuit_builder::CircuitBuilder, circuit_data::CircuitConfig, config::PoseidonGoldilocksConfig},
};
use psy_common::Graph;
use psy_dpn_circuit::vm::ops::SimpleDPNBuilder;
use psy_interpreter::interpret_virtual_files;
use psy_vm::dpn::vm::{def::DPNFunctionCircuitDefinition, exec::SimpleDPNExecutor};

fn compile_result(source: &str) -> anyhow::Result<DPNFunctionCircuitDefinition> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/uint_contract.psy");
    let mut graph = Graph::new();
    graph.add_node(path.clone());
    let compilation = interpret_virtual_files(None, vec!["main".into()], graph, vec![(path, Arc::from(source))])?;
    assert_eq!(compilation.compile_results.len(), 1);
    Ok(compilation.compile_results.into_iter().next().unwrap())
}

fn compile(source: &str) -> DPNFunctionCircuitDefinition {
    compile_result(source).unwrap()
}

fn prove(function: &DPNFunctionCircuitDefinition, inputs: &[u64], expected: Option<&[u64]>) {
    assert!(function.state_commands.is_empty());
    let mut builder = CircuitBuilder::<F, 2>::new(CircuitConfig::standard_recursion_config());
    let targets = builder.add_virtual_targets(inputs.len());
    let zero = builder.zero();
    let hash = HashOutTarget { elements: [zero; 4] };
    let mut circuit = SimpleDPNBuilder::new_with_contract_ctx(targets.clone(), zero, zero, zero, zero, zero, zero, hash, hash);
    for definition in &function.definitions { circuit.process_var_def(&mut builder, definition); }
    for assertion in &function.assertions {
        builder.connect(circuit.resolve_target(assertion.left), circuit.resolve_target(assertion.right));
    }
    for output in &function.circuit_outputs { builder.register_public_input(circuit.resolve_target(*output)); }
    let gates = builder.num_gates();
    let data = builder.build::<PoseidonGoldilocksConfig>();
    let mut witness = PartialWitness::new();
    for (target, input) in targets.iter().zip(inputs) { witness.set_target(*target, F::from_canonical_u64(*input)).unwrap(); }
    let proof = data.prove(witness);
    let Some(expected) = expected else { assert!(proof.is_err(), "invalid integer input produced a proof"); return; };
    let proof = proof.unwrap();
    assert_eq!(proof.public_inputs.iter().map(|v| v.to_canonical_u64()).collect::<Vec<_>>(), expected);
    data.verify(proof).unwrap();
    let mut native = SimpleDPNExecutor::<F>::new();
    native.inputs = inputs.iter().map(|v| F::from_canonical_u64(*v)).collect();
    for definition in &function.definitions { native.process_var_def(definition); }
    for assertion in &function.assertions { assert_eq!(native.resolve_target(assertion.left), native.resolve_target(assertion.right)); }
    assert_eq!(native.resolve_targets(&function.circuit_outputs).iter().map(|v| v.to_canonical_u64()).collect::<Vec<_>>(), expected);
    println!("uint verified: gates={gates}, degree_bits={}", data.common.degree_bits());
}

#[test]
fn compiled_u256_add_proves_and_rejects_overflow_and_invalid_limb() {
    let function = compile("fn main(a: u256, b: u256) -> u256 { a + b }");
    let mut inputs = [0u64; 16];
    inputs[0] = u32::MAX as u64;
    inputs[8] = 1;
    prove(&function, &inputs, Some(&[0, 1, 0, 0, 0, 0, 0, 0]));
    inputs[..8].fill(u32::MAX as u64);
    prove(&function, &inputs, None);
    inputs[..8].fill(0);
    inputs[7] = 1u64 << 32;
    prove(&function, &inputs, None);
}

#[test]
fn u256_contextual_literals_and_constants_keep_all_limbs() {
    for source in [
        "fn main() -> u256 { 1 }",
        "fn id(value: u256) -> u256 { value } fn main() -> u256 { id(1) }",
        "fn main() -> u256 { let x: u256 = 111111; x }",
        "fn main() -> u256 { let value: u256 = 1 + 2; value }",
        "const VALUE: u256 = 1u256 + 2u256; fn main() -> u256 { VALUE }",
    ] {
        let function = compile(source);
        let expected = if source.contains("111111") { 111111 } else if source.contains("+ 2") { 3 } else { 1 };
        prove(&function, &[], Some(&[expected, 0, 0, 0, 0, 0, 0, 0]));
    }
    let overflow = compile_result("const VALUE: u256 = 0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffu256 + 1u256; fn main() -> u256 { VALUE }");
    let error = overflow.err().expect("overflowing u256 constant compiled successfully");
    assert!(format!("{error:?}").to_lowercase().contains("overflow"), "unexpected constant error: {error:?}");
}

#[test]
fn compiled_u256_multiply_checks_full_product() {
    let function = compile("fn main(a: u256, b: u256) -> u256 { a * b }");
    let mut inputs = [0u64; 16];
    inputs[0] = u32::MAX as u64;
    inputs[8] = u32::MAX as u64;
    prove(&function, &inputs, Some(&[1, u32::MAX as u64 - 1, 0, 0, 0, 0, 0, 0]));
    inputs[..8].fill(u32::MAX as u64);
    inputs[8] = 2;
    prove(&function, &inputs, None);
}

#[test]
fn compiled_u256_division_proves_full_width() {
    std::thread::Builder::new().stack_size(64 * 1024 * 1024).spawn(|| {
        let function = compile("fn main(a: u256, b: u256) -> (u256, u256) { (a / b, a % b) }");
        let mut inputs = [u32::MAX as u64; 16];
        inputs[8..].fill(0);
        inputs[15] = 1u64 << 31;
        let mut expected = [0u64; 16];
        expected[0] = 1;
        expected[8..15].fill(u32::MAX as u64);
        expected[15] = (1u64 << 31) - 1;
        prove(&function, &inputs, Some(&expected));
        inputs[8..].fill(0);
        prove(&function, &inputs, None);
    }).unwrap().join().unwrap();
}

#[test]
fn compiled_u256_shift_and_cast_preserve_high_bits() {
    let function = compile("fn main(a: u256, n: u32) -> u256 { (a << n) >> n }");
    let mut inputs = [0u64; 9];
    inputs[0] = 1;
    inputs[8] = 255;
    prove(&function, &inputs, Some(&[1, 0, 0, 0, 0, 0, 0, 0]));
    inputs[8] = 256;
    prove(&function, &inputs, Some(&[0; 8]));
    let function = compile("fn main(a: Felt) -> u256 { a as u256 }");
    prove(&function, &[0xffff_ffff_0000_0000], Some(&[0, u32::MAX as u64, 0, 0, 0, 0, 0, 0]));
}

#[test]
fn random_u64_graphs_match_independent_oracle() {
    random_uint_graphs_match_independent_oracle::<64, 1>("u64", "PSY_U64_GRAPH_SEED");
}

#[test]
fn random_u128_graphs_match_independent_oracle() {
    random_uint_graphs_match_independent_oracle::<128, 2>("u128", "PSY_U128_GRAPH_SEED");
}

#[test]
fn random_u256_graphs_match_independent_oracle() {
    random_uint_graphs_match_independent_oracle::<256, 4>("u256", "PSY_U256_GRAPH_SEED");
}

fn random_uint_graphs_match_independent_oracle<const BITS: usize, const LIMBS: usize>(ty: &str, seed_var: &str) {
    let ty = ty.to_string();
    let seed_var = seed_var.to_string();
    std::thread::Builder::new().stack_size(64 * 1024 * 1024).spawn(move || {
        random_uint_graphs_match_independent_oracle_inner::<BITS, LIMBS>(&ty, &seed_var)
    }).unwrap().join().unwrap();
}

fn random_uint_graphs_match_independent_oracle_inner<const BITS: usize, const LIMBS: usize>(ty: &str, seed_var: &str) {
    use ruint::Uint as Oracle;

    fn next(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }
    fn words<const BITS: usize, const LIMBS: usize>(value: Oracle<BITS, LIMBS>) -> Vec<u32> {
        (0..BITS / 32).map(|i| (value.as_limbs()[i / 2] >> (32 * (i % 2))) as u32).collect()
    }

    let seeds: Vec<u64> = match std::env::var(seed_var) {
        Ok(value) => vec![value.parse().expect("uint graph seed must be a u64")],
        Err(_) => (0..24).map(|i| 0x7532_3536_2026u64 ^ i).collect(),
    };
    for seed in seeds {
        let mut state = seed.max(1);
        let inputs: [Oracle<BITS, LIMBS>; 3] = std::array::from_fn(|_| match seed % 3 {
            0 => Oracle::<BITS, LIMBS>::from(next(&mut state) & 0xffff_ffff),
            1 => Oracle::<BITS, LIMBS>::from(1u64) << [BITS / 8, BITS * 3 / 8 - 1, BITS * 5 / 8 - 1, BITS * 7 / 8 - 1][(next(&mut state) % 4) as usize],
            _ => Oracle::<BITS, LIMBS>::from_limbs(std::array::from_fn(|_| next(&mut state))),
        });
        let distance = [0u32, 1, 31, 32, 63, (BITS / 2 - 1) as u32, (BITS - 1) as u32, BITS as u32, (BITS + 1) as u32][(seed as usize) % 9];
        let mut values = inputs.to_vec();
        let mut source = format!("fn main(a: {ty}, b: {ty}, c: {ty}, n: u32) -> {ty} {{ let v0 = a; let v1 = b; let v2 = c;");
        for step in 0..4 {
            let left = (next(&mut state) as usize) % values.len();
            let right = (next(&mut state) as usize) % values.len();
            let a = values[left];
            let b = values[right];
            let (value, expression) = match ((seed as usize) + step) % 8 {
                0 => { let (value, overflow) = a.overflowing_add(b); if overflow { (a ^ b, format!("v{left} ^ v{right}")) } else { (value, format!("v{left} + v{right}")) } },
                1 => { let (value, underflow) = a.overflowing_sub(b); if underflow { (a ^ b, format!("v{left} ^ v{right}")) } else { (value, format!("v{left} - v{right}")) } },
                2 => { let (value, overflow) = a.overflowing_mul(b); if overflow { (a ^ b, format!("v{left} ^ v{right}")) } else { (value, format!("v{left} * v{right}")) } },
                3 => (a & b, format!("v{left} & v{right}")),
                4 => (a | b, format!("v{left} | v{right}")),
                5 => (a ^ b, format!("v{left} ^ v{right}")),
                6 => (a.wrapping_shl(distance as usize), format!("v{left} << n")),
                _ => (a.wrapping_shr(distance as usize), format!("v{left} >> n")),
            };
            source.push_str(&format!(" let v{}: {ty} = {expression};", values.len()));
            values.push(value);
        }
        source.push_str(&format!(" v{} }}", values.len() - 1));
        let function = compile(&source);
        let mut input = inputs.into_iter().flat_map(|value| words(value).into_iter().map(u64::from)).collect::<Vec<_>>();
        input.push(distance as u64);
        let mut native = SimpleDPNExecutor::<F>::new();
        native.inputs = input.into_iter().map(F::from_canonical_u64).collect();
        for definition in &function.definitions { native.process_var_def(definition); }
        for assertion in &function.assertions {
            assert_eq!(native.resolve_target(assertion.left), native.resolve_target(assertion.right), "{ty} seed {seed}: {source}");
        }
        let got = native.resolve_targets(&function.circuit_outputs).iter().map(|v| v.to_canonical_u64()).collect::<Vec<_>>();
        let expected = words(*values.last().unwrap()).into_iter().map(u64::from).collect::<Vec<_>>();
        assert_eq!(got, expected, "{ty} seed {seed}: {source}");
        if seed == 0x7532_3536_2026u64 {
            let inputs = native.inputs.iter().map(|value| value.to_canonical_u64()).collect::<Vec<_>>();
            prove(&function, &inputs, Some(&expected));
        }
    }

    let division = compile(&format!("fn main(a: {ty}, b: {ty}) -> ({ty}, {ty}) {{ (a / b, a % b) }}"));
    for seed in 1..=8u64 {
        let mut state = seed ^ 0x6469_7672_656du64;
        let a = Oracle::<BITS, LIMBS>::from_limbs(std::array::from_fn(|_| next(&mut state)));
        let mut b = Oracle::<BITS, LIMBS>::from_limbs(std::array::from_fn(|_| next(&mut state)));
        if b == Oracle::<BITS, LIMBS>::ZERO { b = Oracle::<BITS, LIMBS>::from(1u64); }
        let input = words(a).into_iter().chain(words(b)).map(u64::from).collect::<Vec<_>>();
        let mut native = SimpleDPNExecutor::<F>::new();
        native.inputs = input.into_iter().map(F::from_canonical_u64).collect();
        for definition in &division.definitions { native.process_var_def(definition); }
        for assertion in &division.assertions {
            assert_eq!(native.resolve_target(assertion.left), native.resolve_target(assertion.right), "{ty} division seed {seed}");
        }
        let expected = words(a / b).into_iter().chain(words(a % b)).map(u64::from).collect::<Vec<_>>();
        let got = native.resolve_targets(&division.circuit_outputs).iter().map(|v| v.to_canonical_u64()).collect::<Vec<_>>();
        assert_eq!(got, expected, "{ty} division seed {seed}");
    }
}

// ---------------------------------------------------------------------------
// Width sweep: the same guarantees u256 has, at u64 and u128.
// ---------------------------------------------------------------------------

#[test]
fn compiled_u64_and_u128_add_prove_and_reject_overflow() {
    for (ty, limbs) in [("u64", 2usize), ("u128", 4)] {
        let function = compile(&format!("fn main(a: {ty}, b: {ty}) -> {ty} {{ a + b }}"));
        // a = 2^bits - 2, b = 1 → 2^bits - 1 (all-MAX limbs).
        let mut inputs = vec![u32::MAX as u64; limbs * 2];
        inputs[0] -= 1;
        inputs[limbs..].fill(0);
        inputs[limbs] = 1;
        let mut expected = vec![u32::MAX as u64; limbs];
        prove(&function, &inputs, Some(&expected));
        // a = 2^bits - 1, b = 1 → overflow.
        inputs[0] += 1;
        prove(&function, &inputs, None);
        // An out-of-range limb (2^32) must be rejected.
        inputs[..limbs].fill(0);
        inputs[0] = 1u64 << 32;
        prove(&function, &inputs, None);
    }
}

#[test]
fn compiled_u64_and_u128_literals_and_casts_keep_limbs() {
    for (ty, limbs) in [("u64", 2usize), ("u128", 4)] {
        let mut expected = vec![0u64; limbs];
        expected[0] = 1;
        let function = compile(&format!("fn main() -> {ty} {{ 1 }}"));
        prove(&function, &[], Some(&expected));
        let function = compile(&format!("fn main(a: Felt) -> {ty} {{ a as {ty} }}"));
        prove(&function, &[0xffff_ffff_0000_0000], Some(&[0, u32::MAX as u64].into_iter().chain(std::iter::repeat(0).take(limbs - 2)).collect::<Vec<_>>()));
    }
    let overflow = compile_result("const VALUE: u64 = 0xffffffffffffffffu64 + 1u64; fn main() -> u64 { VALUE }");
    assert!(overflow.err().map(|error| format!("{error:?}").to_lowercase().contains("overflow")).unwrap_or(false));
}

#[test]
fn compiled_u64_and_u128_shifts_drop_bits_past_the_width() {
    for (ty, limbs, edge) in [("u64", 2usize, 63u32), ("u128", 4, 127)] {
        let function = compile(&format!("fn main(a: {ty}, n: u32) -> {ty} {{ (a << n) >> n }}"));
        let mut inputs = vec![0u64; limbs + 1];
        inputs[0] = 1;
        *inputs.last_mut().unwrap() = edge as u64;
        let mut expected = vec![0u64; limbs];
        expected[0] = 1;
        prove(&function, &inputs, Some(&expected));
        *inputs.last_mut().unwrap() = (edge + 1) as u64;
        prove(&function, &inputs, Some(&vec![0u64; limbs]));
    }
}

#[test]
fn compiled_u128_division_proves_full_width() {
    std::thread::Builder::new().stack_size(64 * 1024 * 1024).spawn(|| {
        let function = compile("fn main(a: u128, b: u128) -> (u128, u128) { (a / b, a % b) }");
        // Mirror of the u256 full-width case: max dividend, divisor 2^127.
        let mut inputs = vec![u32::MAX as u64; 8];
        inputs[4..].fill(0);
        inputs[7] = 1u64 << 31;
        let mut expected = vec![0u64; 8];
        expected[0] = 1;
        expected[4..7].fill(u32::MAX as u64);
        expected[7] = (1u64 << 31) - 1;
        prove(&function, &inputs, Some(&expected));
        inputs[4..].fill(0);
        prove(&function, &inputs, None);
    }).unwrap().join().unwrap();
}

#[test]
fn u64_and_u128_division_matches_ruint_oracle() {
    std::thread::Builder::new().stack_size(64 * 1024 * 1024).spawn(|| {
        u64_and_u128_division_matches_ruint_oracle_inner()
    }).unwrap().join().unwrap();
}

fn u64_and_u128_division_matches_ruint_oracle_inner() {
    use ruint::aliases::{U128 as Oracle128, U64 as Oracle64};

    fn next(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    for seed in 1..=6u64 {
        let mut state = seed ^ 0x7562_3536_7532u64;
        let a64 = Oracle64::from(next(&mut state) | 1);
        let b64 = Oracle64::from(next(&mut state) | 1);
        let function = compile("fn main(a: u64, b: u64) -> (u64, u64) { (a / b, a % b) }");
        // Native u32 inputs are consumed per limb and must each fit 32 bits.
        let word64 = |value: ruint::aliases::U64| [value.as_limbs()[0] as u32, (value.as_limbs()[0] >> 32) as u32].map(u64::from);
        let input = word64(a64).into_iter().chain(word64(b64)).collect::<Vec<_>>();
        let mut native = SimpleDPNExecutor::<F>::new();
        native.inputs = input.iter().map(|value| F::from_canonical_u64(*value)).collect();
        for definition in &function.definitions { native.process_var_def(definition); }
        let expected = word64(a64 / b64).into_iter().chain(word64(a64 % b64)).collect::<Vec<_>>();
        let got = native.resolve_targets(&function.circuit_outputs).iter().map(|v| v.to_canonical_u64()).collect::<Vec<_>>();
        assert_eq!(got, expected, "u64 division seed {seed}");

        let a128 = Oracle128::from_limbs([next(&mut state), next(&mut state) | 1]);
        let b128 = Oracle128::from_limbs([next(&mut state) | 1, next(&mut state)]);
        let b128 = if b128 == Oracle128::ZERO { Oracle128::from(1u64) } else { b128 };
        let function = compile("fn main(a: u128, b: u128) -> (u128, u128) { (a / b, a % b) }");
        let words = |value: Oracle128| [value.as_limbs()[0], value.as_limbs()[1]].iter().flat_map(|limb| [*limb as u32, (*limb >> 32) as u32]).map(u64::from).collect::<Vec<u64>>();
        let input = words(a128).into_iter().chain(words(b128)).collect::<Vec<_>>();
        let mut native = SimpleDPNExecutor::<F>::new();
        native.inputs = input.iter().map(|value| F::from_canonical_u64(*value)).collect();
        for definition in &function.definitions { native.process_var_def(definition); }
        let expected = words(a128 / b128).into_iter().chain(words(a128 % b128)).collect::<Vec<_>>();
        let got = native.resolve_targets(&function.circuit_outputs).iter().map(|v| v.to_canonical_u64()).collect::<Vec<_>>();
        assert_eq!(got, expected, "u128 division seed {seed}");
    }
}

#[test]
fn u32_division_respects_the_active_branch() {
    let function = compile("fn main(enabled: bool, denom: u32) -> u32 { if enabled { if denom != 0u32 { 10u32 / denom } else { 0u32 } } else { 7u32 } }");
    prove(&function, &[1, 0], Some(&[0]));
    prove(&function, &[1, 2], Some(&[5]));
    prove(&function, &[0, 0], Some(&[7]));

    let compound = compile("fn main(outer: bool, inner: bool) -> u32 { let mut n = 10u32; if outer { if inner { n /= 0u32; }; }; return n; }");
    prove(&compound, &[0, 1], Some(&[10]));
    let mut native = SimpleDPNExecutor::<F>::new();
    native.inputs = vec![F::ONE, F::ONE];
    let error = compound.definitions.iter().try_for_each(|op| native.process_var_def(op)).unwrap_err();
    assert!(error.contains("zero"), "unexpected division error: {error}");
}

#[test]
fn unsuffixed_u64_max_and_goldilocks_prime_prove_exact_wide_uint_limbs() {
    let f64 = compile("fn main() -> u64 { let mask: u64 = 0xffffffffffffffff; mask }");
    prove(&f64, &[], Some(&[u32::MAX as u64, u32::MAX as u64]));

    let f_prime = compile("fn main() -> u64 { let p: u64 = 18446744069414584321; p }");
    prove(&f_prime, &[], Some(&[1, u32::MAX as u64]));

    let f256 = compile("fn main() -> u256 { let mask: u256 = 0xffffffffffffffff; mask }");
    prove(&f256, &[], Some(&[u32::MAX as u64, u32::MAX as u64, 0, 0, 0, 0, 0, 0]));

    let bad_felt = compile_result("fn main() -> Felt { 18446744069414584321 }");
    assert!(bad_felt.is_err(), "Felt literal >= Goldilocks prime must fail compilation");
}

fn eval_vm_and_circuit(
    function: &DPNFunctionCircuitDefinition,
    inputs: &[u64],
) -> (Result<Vec<u64>, String>, Result<Vec<u64>, String>) {
    let vm_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut native = SimpleDPNExecutor::<F>::new();
        native.inputs = inputs.iter().map(|v| F::from_canonical_u64(*v)).collect();
        function
            .definitions
            .iter()
            .try_for_each(|def| native.process_var_def(def))
            .and_then(|()| {
                for assertion in &function.assertions {
                    let left = native.resolve_target(assertion.left);
                    let right = native.resolve_target(assertion.right);
                    if left != right {
                        return Err(format!("assertion failed: left={left} != right={right}"));
                    }
                }
                Ok(native
                    .resolve_targets(&function.circuit_outputs)
                    .iter()
                    .map(|v| v.to_canonical_u64())
                    .collect())
            })
    }))
    .unwrap_or_else(|panic_payload| {
        let msg = if let Some(s) = panic_payload.downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = panic_payload.downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic>".to_string()
        };
        Err(format!("PANIC in SimpleDPNExecutor: {msg}"))
    });

    let mut builder = CircuitBuilder::<F, 2>::new(CircuitConfig::standard_recursion_config());
    let targets = builder.add_virtual_targets(inputs.len());
    let zero = builder.zero();
    let hash = HashOutTarget { elements: [zero; 4] };
    let mut circuit =
        SimpleDPNBuilder::new_with_contract_ctx(targets.clone(), zero, zero, zero, zero, zero, zero, hash, hash);
    for definition in &function.definitions {
        circuit.process_var_def(&mut builder, definition);
    }
    for assertion in &function.assertions {
        builder.connect(circuit.resolve_target(assertion.left), circuit.resolve_target(assertion.right));
    }
    for output in &function.circuit_outputs {
        builder.register_public_input(circuit.resolve_target(*output));
    }
    let data = builder.build::<PoseidonGoldilocksConfig>();
    let mut witness = PartialWitness::new();
    for (target, input) in targets.iter().zip(inputs) {
        witness.set_target(*target, F::from_canonical_u64(*input)).unwrap();
    }
    let circuit_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        data.prove(witness).map_err(|err| format!("{err:#}")).and_then(|proof| {
            let outputs = proof.public_inputs.iter().map(|v| v.to_canonical_u64()).collect::<Vec<_>>();
            data.verify(proof).map_err(|err| format!("verify failed: {err:#}"))?;
            Ok(outputs)
        })
    }))
    .unwrap_or_else(|panic_payload| {
        let msg = if let Some(s) = panic_payload.downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = panic_payload.downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic>".to_string()
        };
        Err(format!("PANIC in prove(): {msg}"))
    });

    (vm_result, circuit_result)
}

#[test]
fn repro_533_non_canonical_bool_from_mem_transmute_splits_control_flow() {
    // Without `else`, `if b { ... }` lowers to `Select(b, ...)` (truthy check `b != 0`),
    // while `match` initializes to the first arm and only tests `op_eq(b, pattern)`,
    // and `b == true` / `b == false` test `op_eq(b, 1)` / `op_eq(b, 0)`.
    // None of them enforces `b ∈ {0, 1}`, so `transmute::<bool, Felt>(2)` proves & verifies!
    let function = compile(
        "use std::prelude::*;
        fn main(raw: Felt) -> (Felt, Felt, Felt, bool, bool) {
            let b: bool = transmute::<bool, Felt>(raw);
            let mut if_res: Felt = 20;
            if b {
                if_res = 10;
            };
            let match_tf: Felt = match b {
                true => 10,
                false => 20,
            };
            let match_ft: Felt = match b {
                false => 20,
                true => 10,
            };
            let eq_true: bool = b == true;
            let eq_false: bool = b == false;
            (if_res, match_tf, match_ft, eq_true, eq_false)
        }",
    );

    // Canonical inputs agree across if, both match arm orders, and == true / == false.
    prove(&function, &[1], Some(&[10, 10, 10, 1, 0]));
    prove(&function, &[0], Some(&[20, 20, 20, 0, 1]));

    // Non-canonical raw=2 transmuted into `bool` should be rejected; instead both VM and Plonky2
    // circuit accept it and produce mutually contradictory results across if / match / ==.
    let (vm_raw_2, circuit_raw_2) = eval_vm_and_circuit(&function, &[2]);

    assert!(
        vm_raw_2.is_err() && circuit_raw_2.is_err(),
        "#533 repro: transmute::<bool, Felt>(2) was accepted by BOTH VM and Plonky2 circuit with split semantics:\n  outputs (if_b, match_true_first, match_false_first, b==true, b==false):\n    vm={vm_raw_2:?}\n    circuit={circuit_raw_2:?}"
    );
}

#[test]
fn regression_533_bool_canonicality_constant_conditional_and_composite() {
    // 1) Constant non-canonical bool transmute returns a structured compile error (no panic).
    let const_err = compile_result("use std::prelude::*; fn main() -> bool { transmute::<bool, Felt>(2) }");
    assert!(const_err.is_err(), "constant transmute::<bool, Felt>(2) must fail compilation");

    // 2) Conditional branch: untaken branch with raw=2 still proves; active branch with raw=2 fails.
    let guarded = compile(
        "use std::prelude::*;
        fn main(enabled: bool, raw: Felt) -> bool {
            if enabled {
                transmute::<bool, Felt>(raw)
            } else {
                false
            }
        }",
    );
    prove(&guarded, &[0, 2], Some(&[0]));
    prove(&guarded, &[1, 1], Some(&[1]));
    let (vm_bad, circuit_bad) = eval_vm_and_circuit(&guarded, &[1, 2]);
    assert!(vm_bad.is_err() && circuit_bad.is_err(), "active branch raw=2 must fail: vm={vm_bad:?}, circuit={circuit_bad:?}");

    // 3) Composite struct/array/tuple containing bool must constrain every bool element to {0, 1}.
    let composite = compile(
        "use std::prelude::*;
        struct Flagged {
            pub tag: Felt,
            pub flags: [bool; 2],
        }
        fn main(tag: Felt, f0: Felt, f1: Felt) -> (Felt, bool, bool) {
            let s: Flagged = transmute::<Flagged, [Felt; 3]>([tag, f0, f1]);
            (s.tag, s.flags[0], s.flags[1])
        }",
    );
    prove(&composite, &[7, 0, 1], Some(&[7, 0, 1]));
    let (vm_comp_bad, circuit_comp_bad) = eval_vm_and_circuit(&composite, &[7, 0, 2]);
    assert!(
        vm_comp_bad.is_err() && circuit_comp_bad.is_err(),
        "composite bool=2 must fail: vm={vm_comp_bad:?}, circuit={circuit_comp_bad:?}"
    );
}

#[test]
fn inactive_branch_div_mod_and_overflow_succeed_while_active_fail() {
    std::thread::Builder::new().stack_size(64 * 1024 * 1024).spawn(|| {
        for (source, expected) in [
            ("fn main() -> Felt { if false { 1 / 0 } else { 9 } }", vec![9u64]),
            ("fn main() -> Felt { if false { 1 % 0 } else { 9 } }", vec![9]),
            ("fn main() -> Felt { let mut x: Felt = 8; if false { x /= 0; }; x }", vec![8]),
            ("fn main() -> Felt { let mut x: Felt = 8; if false { x %= 0; }; x }", vec![8]),
            ("fn main() -> u32 { if false { 5u32 / 0u32 } else { 7u32 } }", vec![7]),
            ("fn main() -> u32 { if false { 5u32 % 0u32 } else { 7u32 } }", vec![7]),
            ("fn main() -> u32 { let mut x: u32 = 8u32; if false { x %= 0u32; }; x }", vec![8]),
            ("fn main() -> u32 { if false { 4294967295u32 + 1u32 } else { 7u32 } }", vec![7]),
            ("fn main() -> u32 { if false { 0u32 - 1u32 } else { 7u32 } }", vec![7]),
            ("fn main() -> u32 { if false { 4294967295u32 * 2u32 } else { 7u32 } }", vec![7]),
            ("fn main() -> u32 { if false { 2u32 ** 32u32 } else { 7u32 } }", vec![7]),
            ("fn main() -> u64 { if false { 18446744073709551615u64 + 1u64 } else { 9u64 } }", vec![9, 0]),
            ("fn main() -> u64 { if false { 0u64 - 1u64 } else { 9u64 } }", vec![9, 0]),
            ("fn main() -> u64 { if false { 18446744073709551615u64 * 2u64 } else { 9u64 } }", vec![9, 0]),
            ("fn main() -> u64 { if false { 1u64 / 0u64 } else { 9u64 } }", vec![9, 0]),
            ("fn main() -> u64 { if false { 1u64 % 0u64 } else { 9u64 } }", vec![9, 0]),
            ("fn main() -> u128 { if false { 0xffffffffffffffffffffffffffffffffu128 + 1u128 } else { 9u128 } }", vec![9, 0, 0, 0]),
            ("fn main() -> u128 { if false { 0u128 - 1u128 } else { 9u128 } }", vec![9, 0, 0, 0]),
            ("fn main() -> u128 { if false { 1u128 / 0u128 } else { 9u128 } }", vec![9, 0, 0, 0]),
            ("fn main() -> u128 { if false { 1u128 % 0u128 } else { 9u128 } }", vec![9, 0, 0, 0]),
            ("fn main() -> u256 { if false { 0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffu256 + 1u256 } else { 9u256 } }", vec![9, 0, 0, 0, 0, 0, 0, 0]),
            ("fn main() -> u256 { if false { 0u256 - 1u256 } else { 9u256 } }", vec![9, 0, 0, 0, 0, 0, 0, 0]),
            ("fn main() -> u256 { if false { 1u256 / 0u256 } else { 9u256 } }", vec![9, 0, 0, 0, 0, 0, 0, 0]),
            ("fn main() -> u256 { if false { 1u256 % 0u256 } else { 9u256 } }", vec![9, 0, 0, 0, 0, 0, 0, 0]),
            ("fn main() -> Felt { match 0 { 0 => 9, _ => 1 / 0 } }", vec![9]),
            ("fn main() -> bool { false && (1 / 0 == 0) }", vec![0]),
            ("fn main() -> bool { false && (5u32 % 0u32 == 0u32) }", vec![0]),
        ] {
            let function = compile(source);
            prove(&function, &[], Some(&expected));
        }

        for (source, expected_err) in [
            ("fn main() -> Felt { if true { 1 / 0 } else { 9 } }", "DivisionByZero"),
            ("fn main() -> Felt { if true { 1 % 0 } else { 9 } }", "DivisionByZero"),
            ("fn main() -> Felt { let mut x: Felt = 8; if true { x %= 0; }; x }", "DivisionByZero"),
            ("fn main() -> u32 { if true { 5u32 % 0u32 } else { 7u32 } }", "DivisionByZero"),
            ("fn main() -> u32 { if true { 4294967295u32 + 1u32 } else { 7u32 } }", "ArithmeticOverflow"),
            ("fn main() -> u32 { if true { 2u32 ** 32u32 } else { 7u32 } }", "ArithmeticOverflow"),
            ("fn main() -> u64 { if true { 18446744073709551615u64 + 1u64 } else { 9u64 } }", "ArithmeticOverflow"),
            ("fn main() -> u64 { if true { 0u64 - 1u64 } else { 9u64 } }", "ArithmeticOverflow"),
            ("fn main() -> u64 { if true { 18446744073709551615u64 * 2u64 } else { 9u64 } }", "ArithmeticOverflow"),
            ("fn main() -> u64 { if true { 1u64 / 0u64 } else { 9u64 } }", "DivisionByZero"),
            ("fn main() -> u64 { if true { 1u64 % 0u64 } else { 9u64 } }", "DivisionByZero"),
            ("fn main() -> u128 { if true { 1u128 % 0u128 } else { 9u128 } }", "DivisionByZero"),
            ("fn main() -> u256 { if true { 1u256 / 0u256 } else { 9u256 } }", "DivisionByZero"),
            ("fn main() -> u256 { if true { 1u256 % 0u256 } else { 9u256 } }", "DivisionByZero"),
            ("fn main() -> u256 { if true { 0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffu256 + 1u256 } else { 9u256 } }", "ArithmeticOverflow"),
        ] {
            let err = compile_result(source).expect_err(&format!("expected error for {source}"));
            assert!(format!("{err:?}").contains(expected_err), "expected {expected_err} for {source}, got {err:?}");
        }
    }).unwrap().join().unwrap();
}

#[test]
fn symbolic_inactive_branch_div_mod_and_overflow_gate_in_vm_and_proof() {
    std::thread::Builder::new().stack_size(64 * 1024 * 1024).spawn(|| {
        let u32_max = u32::MAX as u64;
        for (source, ok_inactive, ok_active, bad_active) in [
            ("fn main(cond: bool, a: Felt, b: Felt) -> Felt { if cond { a / b } else { 9 } }", (vec![0, 10, 0], vec![9]), Some((vec![1, 10, 2], vec![5])), vec![1, 10, 0]),
            ("fn main(cond: bool, a: Felt, b: Felt) -> Felt { if cond { a % b } else { 9 } }", (vec![0, 10, 0], vec![9]), Some((vec![1, 10, 3], vec![1])), vec![1, 10, 0]),
            ("fn main(cond: bool, a: Felt, b: Felt) -> Felt { let mut x: Felt = a; if cond { x /= b; }; x }", (vec![0, 10, 0], vec![10]), Some((vec![1, 10, 2], vec![5])), vec![1, 10, 0]),
            ("fn main(cond: bool, a: Felt, b: Felt) -> Felt { let mut x: Felt = a; if cond { x %= b; }; x }", (vec![0, 10, 0], vec![10]), Some((vec![1, 10, 3], vec![1])), vec![1, 10, 0]),
            ("fn main(cond: bool, a: u32, b: u32) -> u32 { if cond { a % b } else { 7u32 } }", (vec![0, 10, 0], vec![7]), Some((vec![1, 10, 3], vec![1])), vec![1, 10, 0]),
            ("fn main(cond: bool, a: u32, b: u32) -> u32 { if cond { a / b } else { 7u32 } }", (vec![0, 10, 0], vec![7]), Some((vec![1, 10, 3], vec![3])), vec![1, 10, 0]),
            ("fn main(cond: bool, a: u32, b: u32) -> u32 { if cond { a + b } else { 7u32 } }", (vec![0, u32_max, 1], vec![7]), Some((vec![1, 10, 5], vec![15])), vec![1, u32_max, 1]),
            ("fn main(cond: bool, a: u32, b: u32) -> u32 { if cond { a - b } else { 7u32 } }", (vec![0, 0, 1], vec![7]), Some((vec![1, 10, 5], vec![5])), vec![1, 0, 1]),
            ("fn main(cond: bool, a: u32, b: u32) -> u32 { if cond { a * b } else { 7u32 } }", (vec![0, u32_max, 2], vec![7]), Some((vec![1, 6, 7], vec![42])), vec![1, u32_max, 2]),
            ("fn main(cond: bool, a: u32, b: u32) -> u32 { if cond { a ** b } else { 7u32 } }", (vec![0, 2, 32], vec![7]), Some((vec![1, 2, 5], vec![32])), vec![1, 2, 32]),
            ("fn main(cond: bool, a: u32, b: u32) -> u32 { let mut x: u32 = a; if cond { x += b; }; x }", (vec![0, u32_max, 1], vec![u32_max]), Some((vec![1, 10, 5], vec![15])), vec![1, u32_max, 1]),
            ("fn main(cond: bool, a: u32, b: u32) -> u32 { let mut x: u32 = a; if cond { x -= b; }; x }", (vec![0, 0, 1], vec![0]), Some((vec![1, 10, 5], vec![5])), vec![1, 0, 1]),
            ("fn main(cond: bool, a: u32, b: u32) -> u32 { let mut x: u32 = a; if cond { x *= b; }; x }", (vec![0, u32_max, 2], vec![u32_max]), Some((vec![1, 6, 7], vec![42])), vec![1, u32_max, 2]),
            ("fn main(cond: bool, a: u32, b: u32) -> u32 { let mut x: u32 = a; if cond { x /= b; }; x }", (vec![0, 10, 0], vec![10]), Some((vec![1, 10, 2], vec![5])), vec![1, 10, 0]),
            ("fn main(cond: bool, a: u32, b: u32) -> u32 { let mut x: u32 = a; if cond { x %= b; }; x }", (vec![0, 10, 0], vec![10]), Some((vec![1, 10, 3], vec![1])), vec![1, 10, 0]),
            ("fn main(cond: bool, a: u64, b: u64) -> u64 { let mut x: u64 = a; if cond { x += b; }; x }", (vec![0, u32_max, u32_max, 1, 0], vec![u32_max, u32_max]), Some((vec![1, 10, 0, 5, 0], vec![15, 0])), vec![1, u32_max, u32_max, 1, 0]),
            ("fn main(cond: bool, a: u64, b: u64) -> u64 { let mut x: u64 = a; if cond { x -= b; }; x }", (vec![0, 0, 0, 1, 0], vec![0, 0]), Some((vec![1, 10, 0, 5, 0], vec![5, 0])), vec![1, 0, 0, 1, 0]),
            ("fn main(cond: bool, a: u64, b: u64) -> u64 { let mut x: u64 = a; if cond { x *= b; }; x }", (vec![0, u32_max, u32_max, 2, 0], vec![u32_max, u32_max]), Some((vec![1, 6, 0, 7, 0], vec![42, 0])), vec![1, u32_max, u32_max, 2, 0]),
            ("fn main(cond: bool, a: u64, b: u64) -> u64 { let mut x: u64 = a; if cond { x /= b; }; x }", (vec![0, 10, 0, 0, 0], vec![10, 0]), Some((vec![1, 10, 0, 2, 0], vec![5, 0])), vec![1, 10, 0, 0, 0]),
            ("fn main(cond: bool, a: u64, b: u64) -> u64 { let mut x: u64 = a; if cond { x %= b; }; x }", (vec![0, 10, 0, 0, 0], vec![10, 0]), Some((vec![1, 10, 0, 3, 0], vec![1, 0])), vec![1, 10, 0, 0, 0]),
            ("fn main(cond: bool) -> Felt { if cond { 1 / 0 } else { 9 } }", (vec![0], vec![9]), None, vec![1]),
            ("fn main(cond: bool) -> Felt { if cond { 1 % 0 } else { 9 } }", (vec![0], vec![9]), None, vec![1]),
            ("fn main(cond: bool) -> u32 { if cond { 5u32 % 0u32 } else { 7u32 } }", (vec![0], vec![7]), None, vec![1]),
            ("fn main(cond: bool) -> u32 { if cond { 4294967295u32 + 1u32 } else { 7u32 } }", (vec![0], vec![7]), None, vec![1]),
            ("fn main(cond: bool) -> u32 { if cond { 2u32 ** 32u32 } else { 7u32 } }", (vec![0], vec![7]), None, vec![1]),
            ("fn main(cond: bool) -> u64 { if cond { 18446744073709551615u64 + 1u64 } else { 9u64 } }", (vec![0], vec![9, 0]), None, vec![1]),
            ("fn main(cond: bool) -> u64 { if cond { 0u64 - 1u64 } else { 9u64 } }", (vec![0], vec![9, 0]), None, vec![1]),
            ("fn main(cond: bool) -> u64 { if cond { 1u64 / 0u64 } else { 9u64 } }", (vec![0], vec![9, 0]), None, vec![1]),
            ("fn main(cond: bool) -> u64 { if cond { 1u64 % 0u64 } else { 9u64 } }", (vec![0], vec![9, 0]), None, vec![1]),
            ("fn main(cond: bool) -> u128 { if cond { 1u128 % 0u128 } else { 9u128 } }", (vec![0], vec![9, 0, 0, 0]), None, vec![1]),
            ("fn main(cond: bool) -> u256 { if cond { 1u256 / 0u256 } else { 9u256 } }", (vec![0], vec![9, 0, 0, 0, 0, 0, 0, 0]), None, vec![1]),
            ("fn main(cond: bool) -> bool { cond && (1u64 / 0u64 == 0u64) }", (vec![0], vec![0]), None, vec![1]),
        ] {
            let function = compile(source);
            let (vm_off, circ_off) = eval_vm_and_circuit(&function, &ok_inactive.0);
            assert_eq!(vm_off.as_deref(), Ok(ok_inactive.1.as_slice()), "vm inactive failed for {source}");
            assert_eq!(circ_off.as_deref(), Ok(ok_inactive.1.as_slice()), "circuit inactive failed for {source}");
            if let Some((active_in, active_out)) = ok_active {
                let (vm_on, circ_on) = eval_vm_and_circuit(&function, &active_in);
                assert_eq!(vm_on.as_deref(), Ok(active_out.as_slice()), "vm active failed for {source}");
                assert_eq!(circ_on.as_deref(), Ok(active_out.as_slice()), "circuit active failed for {source}");
            }
            let (vm_bad, circ_bad) = eval_vm_and_circuit(&function, &bad_active);
            assert!(vm_bad.is_err() && circ_bad.is_err(), "active bad case must fail for {source}: vm={vm_bad:?} circ={circ_bad:?}");
        }
    }).unwrap().join().unwrap();
}
