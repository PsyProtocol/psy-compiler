#![feature(try_trait_v2)]

mod abi_types;
mod control;
pub mod error;
mod preprocess;
mod uint;

use std::{
    collections::{HashMap, HashSet},
    fs,
    iter::once,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use error::{Error, Result};
use indexmap::IndexMap;
pub use preprocess::StorageProcessor;
use psy_ast::*;
use psy_common::Graph;
use psy_config::network_constants::VM_TYPE_STANRDARD_DAPEN_V1;
use psy_crypto::hash::utils::gen_dapen_contract_function_method_id;
use psy_data::qdata::contract::{ContractCodeDefinition, ContractFunctionCodeDefinition};
use psy_fmt::Formatter;
use psy_parser::Parser;
use psy_sema::{Error as SemaError, *};
use psy_vm::dpn::{
    ops::{
        context_trait::{ContextFelt, DPNContext, ToFelts},
        exec_context::QExecContext,
        op_types::DPNOpType,
        semantics::u32_exp,
        state_cmd::types::MAX_STATE_RANGE_FELTS,
        sym_felt::SymFeltRef,
    },
    vm::{compile::PsyCompileResult, def::DPNFunctionCircuitDefinition},
};
use serde::{Deserialize, Serialize};
use tracing::instrument;

use crate::{
    uint::UintExt,
    control::ControlState,
    error::{lowering_parse_error, lowering_sema_error, parse_error_to_diagnostic, typecheck_error_to_diagnostic},
};

const MAX_MATERIALIZED_ARRAY_ELEMENTS: usize = 1 << 20;
const MAX_TOTAL_MATERIALIZED_ELEMENTS: u64 = 1 << 22;
const MAX_LOOP_ITERATIONS: u64 = 1 << 16;
const MAX_INTERNED_ASSERT_MESSAGES: usize = 4096;

fn intern_assert_message(message: Option<&str>) -> &'static str {
    let Some(message) = message.filter(|msg| !msg.is_empty()) else {
        return "";
    };
    static ASSERT_MESSAGES: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let pool = ASSERT_MESSAGES.get_or_init(|| Mutex::new(HashSet::new()));
    let mut guard = pool.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(&existing) = guard.get(message) {
        return existing;
    }
    if guard.len() >= MAX_INTERNED_ASSERT_MESSAGES {
        return "assertion failed";
    }
    let leaked: &'static str = Box::leak(message.to_owned().into_boxed_str());
    guard.insert(leaked);
    leaked
}

/// Compiler output consumed by deployment, update, and simulation tooling.
///
/// `contract_code` carries the deployable function bytes, `circuit_definitions`
/// are the per-method circuits, and `abi` includes the canonical state layout.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContractOutput {
    pub contract_code: ContractCodeDefinition,
    pub circuit_definitions: Vec<DPNFunctionCircuitDefinition>,
    pub abi: psy_abi::Abi,
}

/// Unified JSON artifact written by the compiler and read by deploy tooling.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompilationArtifact {
    pub state_tree_height: u16,
    pub circuit_definitions: Vec<DPNFunctionCircuitDefinition>,
    pub abi: psy_abi::Abi,
}

impl ContractOutput {
    pub fn to_bytes(&self) -> anyhow::Result<Vec<u8>> {
        bincode::serialize(&self.contract_code).map_err(|error| anyhow::anyhow!(error))
    }

    pub fn abi_to_json(&self) -> anyhow::Result<String> {
        self.abi.to_json().map_err(|error| anyhow::anyhow!(error))
    }

    pub fn to_compilation_artifact(&self) -> CompilationArtifact {
        CompilationArtifact {
            state_tree_height: self.contract_code.state_tree_height,
            circuit_definitions: self.circuit_definitions.clone(),
            abi: self.abi.clone(),
        }
    }

    pub fn to_compilation_artifact_json(&self) -> anyhow::Result<String> {
        serde_json::to_string(&self.to_compilation_artifact()).map_err(|error| anyhow::anyhow!(error))
    }

    pub fn method_count(&self) -> usize {
        self.contract_code.functions.len()
    }

    pub fn state_tree_height(&self) -> u16 {
        self.contract_code.state_tree_height
    }
}

/// Compile one contract source string into deployable artifacts.
///
/// The source is compiled as the crate root. Every contract method is
/// interpreted; the ABI state layout is extracted from the same program.
pub fn compile(source: &str) -> anyhow::Result<ContractOutput> {
    // `main.psy` names the module from its grandparent directory, which a
    // virtual entry does not have. An ordinary filename is a valid module.
    let entry = PathBuf::from("/psy-virtual/contract.psy");
    compile_loaded(&[(entry.clone(), source.to_string())], &entry, None)
}

/// Compile a multi-file contract crate from its root file.
///
/// Sibling `.psy` / `.psy.rs` files declared with `mod` are loaded relative to
/// the root, using the root file's extension.
pub fn compile_crate(root_file: &Path) -> anyhow::Result<ContractOutput> {
    let root = root_file
        .canonicalize()
        .map_err(|error| anyhow::anyhow!("failed to resolve contract root {}: {error}", root_file.display()))?;
    let sources = load_crate_sources(&root)?;
    compile_loaded(&sources, &root, None)
}

fn compile_loaded(sources: &[(PathBuf, String)], entry: &Path, contract_name: Option<String>) -> anyhow::Result<ContractOutput> {
    let mut graph = Graph::new();
    graph.add_node(entry.to_path_buf());
    let files = sources
        .iter()
        .map(|(path, source)| (path.clone(), Arc::<str>::from(source.as_str())))
        .collect();
    let mut result = interpret_virtual_files(contract_name, Vec::new(), graph, files)?;
    contract_output_from_interpret(&mut result)
}

fn contract_output_from_interpret(result: &mut InterpretResult) -> anyhow::Result<ContractOutput> {
    let extractor = psy_abi::AbiExtractor::new("contract".to_string());
    let state_tree_height = extractor
        .compute_state_tree_height(&mut result.ctx.program)
        .map_err(|error| anyhow::anyhow!(error))?;
    let method_metadata = result
        .compile_results
        .iter()
        .map(|function| (function.name.clone(), (function.method_id, function.is_view_function())))
        .collect::<HashMap<_, _>>();
    let abi = extractor
        .extract_abi(&mut result.ctx.program, state_tree_height, &method_metadata)
        .map_err(|error| anyhow::anyhow!(error))?;
    let functions = result
        .compile_results
        .iter()
        .map(|circuit| {
            Ok(ContractFunctionCodeDefinition {
                method_id: circuit.method_id,
                num_inputs: u32::try_from(circuit.circuit_inputs.len()).map_err(|_| anyhow::anyhow!("method input count does not fit in u32"))?,
                num_outputs: u32::try_from(circuit.circuit_outputs.len()).map_err(|_| anyhow::anyhow!("method output count does not fit in u32"))?,
                vm_type: VM_TYPE_STANRDARD_DAPEN_V1,
                code: serde_cbor::to_vec(circuit)?,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(ContractOutput {
        contract_code: ContractCodeDefinition { state_tree_height, functions, map_layout_opening: None },
        circuit_definitions: std::mem::take(&mut result.compile_results),
        abi,
    })
}

fn load_crate_sources(root: &Path) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let mut pending = vec![root.to_path_buf()];
    let mut seen = HashSet::new();
    let mut sources = Vec::new();
    while let Some(path) = pending.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        let source = fs::read_to_string(&path).map_err(|error| anyhow::anyhow!("failed to read {}: {error}", path.display()))?;
        let extension = module_file_suffix(&path);
        let parent = path.parent().unwrap_or(Path::new("."));
        for module_name in declared_modules(&source) {
            pending.push(parent.join(format!("{module_name}.{extension}")));
        }
        sources.push((path, source));
    }
    Ok(sources)
}

fn module_file_suffix(path: &Path) -> String {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return "psy".to_string();
    };
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return "psy".to_string();
    };
    name.strip_prefix(stem)
        .map(|suffix| suffix.trim_start_matches('.'))
        .filter(|suffix| !suffix.is_empty())
        .unwrap_or("psy")
        .to_string()
}

/// Module names declared as `mod name;` outside comments and string literals.
fn declared_modules(source: &str) -> Vec<String> {
    let bytes = source.as_bytes();
    let mut modules = Vec::new();
    let mut index = 0;
    let mut line_start = true;
    while index < bytes.len() {
        match bytes[index] {
            b' ' | b'\t' | b'\r' => index += 1,
            b'\n' => {
                line_start = true;
                index += 1;
            }
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                index = source[index..].find('\n').map(|offset| index + offset + 1).unwrap_or(bytes.len());
                line_start = true;
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index = source[index + 2..]
                    .find("*/")
                    .map(|offset| index + 2 + offset + 2)
                    .unwrap_or(bytes.len());
            }
            b'"' => {
                index += 1;
                while index < bytes.len() && bytes[index] != b'"' {
                    index += if bytes[index] == b'\\' { 2 } else { 1 };
                }
                index = (index + 1).min(bytes.len());
                line_start = false;
            }
            _ if line_start && source[index..].starts_with("pub ") => {
                index += 4;
            }
            _ if line_start && source[index..].starts_with("mod ") => {
                index += 4;
                while matches!(bytes.get(index), Some(b' ' | b'\t')) {
                    index += 1;
                }
                let start = index;
                while matches!(bytes.get(index), Some(byte) if byte.is_ascii_alphanumeric() || *byte == b'_') {
                    index += 1;
                }
                while matches!(bytes.get(index), Some(b' ' | b'\t')) {
                    index += 1;
                }
                if bytes.get(index) == Some(&b';') && start < index {
                    modules.push(source[start..index].trim().to_string());
                    // the name span excludes trailing spaces, so the next scan
                    // starts at the semicolon rather than past it
                }
                line_start = false;
            }
            _ => {
                line_start = false;
                index += 1;
            }
        }
    }
    modules
}

/// The single width-dispatch point: Rust cannot abstract over `[F; N]`, so
/// each const-generic helper is instantiated per width here and nowhere else.
macro_rules! dispatch_uint_width {
    ($self:ident, $width:expr, $method:ident($($arg:expr),*)) => {
        match $width {
            UintWidth::U32 => $self.$method::<1>($($arg),*, $width),
            UintWidth::U64 => $self.$method::<2>($($arg),*, $width),
            UintWidth::U128 => $self.$method::<4>($($arg),*, $width),
            UintWidth::U256 => $self.$method::<8>($($arg),*, $width),
        }
    };
}

pub struct InterpretResult {
    pub compile_results: Vec<DPNFunctionCircuitDefinition>,
    pub typechecker: TypeChecker<SymFeltRef, QExecContext>,
    pub ctx: TypeCheckerVisitorContext<SymFeltRef, QExecContext>,
}

pub fn interpret(contract_name: Option<String>, method_names: Vec<String>, crate_path_graph: Graph<PathBuf>) -> anyhow::Result<InterpretResult> {
    let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
    interpret_with_program(&mut interpreter, crate_path_graph, Program::new(), contract_name, method_names)
}

pub fn interpret_virtual_files(
    contract_name: Option<String>,
    method_names: Vec<String>,
    crate_path_graph: Graph<PathBuf>,
    files: Vec<(PathBuf, Arc<str>)>,
) -> anyhow::Result<InterpretResult> {
    let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
    let mut program = Program::new();
    for (path, content) in files {
        program.file_resolver.add_file(path, content);
    }
    interpret_with_program(&mut interpreter, crate_path_graph, program, contract_name, method_names)
}

pub fn interpret_vfs_files(
    contract_name: Option<String>,
    method_names: Vec<String>,
    crate_path_graph: Graph<PathBuf>,
    files: Vec<(PathBuf, Arc<str>)>,
) -> anyhow::Result<InterpretResult> {
    interpret_virtual_files(contract_name, method_names, crate_path_graph, files)
}

#[cfg(test)]
fn with_primitive_scope_reset<T>(f: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
    f()
}

fn interpret_with_program(
    interpreter: &mut Interpreter<SymFeltRef, QExecContext>,
    crate_path_graph: Graph<PathBuf>,
    program: Program<SymFeltRef>,
    contract_name: Option<String>,
    method_names: Vec<String>,
) -> anyhow::Result<InterpretResult> {
    let (mut typechecker, mut ctx) = interpreter.typecheck_with_program(crate_path_graph, program)?;
    let compile_results = compile_interpret_result(interpreter, &mut typechecker, &mut ctx, contract_name, method_names)?;

    abi_types::prepare(&typechecker, &mut ctx)?;
    ctx.program.compiled_method_widths = compile_results.iter().map(|method| {
        (method.name.clone(), (method.circuit_inputs.len(), method.circuit_outputs.len()))
    }).collect();
    Ok(InterpretResult {
        compile_results,
        typechecker,
        ctx,
    })
}

fn compile_interpret_result(
    interpreter: &mut Interpreter<SymFeltRef, QExecContext>,
    typechecker: &mut TypeChecker<SymFeltRef, QExecContext>,
    ctx: &mut TypeCheckerVisitorContext<SymFeltRef, QExecContext>,
    contract_name: Option<String>,
    method_names: Vec<String>,
) -> anyhow::Result<Vec<DPNFunctionCircuitDefinition>> {
    let functions = interpreter.interpret(
        typechecker,
        ctx,
        contract_name,
        method_names,
        |context, (method_name, method_id, outputs)| PsyCompileResult::compile_exec(method_name, method_id, &context.store, context, &outputs),
    )?;
    let mut ids = std::collections::HashSet::new();
    for function in &functions {
        anyhow::ensure!(ids.insert(function.method_id), "duplicate contract method id {} for {}", function.method_id, function.name);
    }
    Ok(functions)
}

#[derive(Clone, Debug)]
pub struct Interpreter<F: Clone + From<u32>, C> {
    pub context: C,
    /// Total array elements materialized during this compilation. A global
    /// budget (not just per-node caps) bounds nested repeats and input
    /// materialization: `[[0; 1024]; 2048]` passes every per-node check but
    /// allocates 2^21 elements (M4/L2).
    pub materialized_elements: u64,
    pub total_loop_iterations: u64,
    /// Functions currently being interpreted. The symbolic interpreter
    /// evaluates every branch, so recursive calls cannot use a runtime base
    /// case and must be rejected before the Rust stack overflows (M3).
    active_functions: HashSet<TypeId>,
    in_logical_rhs: bool,
    positional_state_ranges: Vec<std::ops::Range<u64>>,
    _marker: std::marker::PhantomData<F>,
}

impl<F: ContextFelt + From<u32>, C: DPNContext<F> + 'static> Evaluator<F, C> for Interpreter<F, C> {
    fn evaluate_expr(
        &mut self,
        program: &CheckedProgram<F>,
        expr: &CheckedExprNode<F>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> anyhow::Result<CheckedValueRef<F>> {
        self.__interpret_expr__(program, expr, ctx).map_err(anyhow::Error::from)
    }

    fn to_constant(&mut self, value: F) -> u64 {
        self.context.get_constant_value(value)
    }

    fn from_constant(&mut self, value: ConstValue) -> F {
        match value {
            ConstValue::Felt(value) => self.context.op_const(value),
            ConstValue::U32(value) => self.context.op_const_u32(value),
            ConstValue::Bool(value) => {
                if value {
                    self.context.op_true()
                } else {
                    self.context.op_false()
                }
            }
        }
    }
}

impl<F: ContextFelt + From<u32>, C: DPNContext<F> + 'static> Interpreter<F, C> {
    pub fn new(context: C) -> Self {
        Self {
            context,
            materialized_elements: 0,
            total_loop_iterations: 0,
            active_functions: HashSet::new(),
            in_logical_rhs: false,
            positional_state_ranges: vec![0..64],
            _marker: std::marker::PhantomData,
        }
    }

    /// Number of decoded/materialized value nodes and limbs a type produces.
    fn value_node_footprint(ty: TypeId, symbols: &SymbolTable<F>) -> u64 {
        fn visit<F: ContextFelt + From<u32>>(ty: TypeId, symbols: &SymbolTable<F>, active: &mut HashSet<TypeId>) -> u64 {
            if !active.insert(ty) {
                return u64::MAX;
            }
            let footprint = match &symbols[ty] {
                Type::Uint(width) => width.limb_count() as u64,
                Type::Array(arr) => {
                    let size = match &symbols[arr.size_ty] {
                        Type::Const(const_node) => match &*symbols[const_node.value].borrow() {
                            CheckedValue::Felt(f) => ContextFelt::get_u64(f),
                            CheckedValue::Uint(f, UintWidth::U32) => ContextFelt::get_u64(&f[0]),
                            _ => u64::MAX,
                        },
                        _ => u64::MAX,
                    };
                    1u64.saturating_add(size.saturating_mul(visit(arr.inner_ty, symbols, active)))
                }
                Type::Tuple(elements) => 1u64.saturating_add(
                    elements.iter().map(|&e| visit(e, symbols, active)).fold(0, u64::saturating_add),
                ),
                Type::Struct(s) => 1u64.saturating_add(
                    s.fields.values().map(|field| visit(field.ty, symbols, active)).fold(0, u64::saturating_add),
                ),
                _ => 1,
            };
            active.remove(&ty);
            footprint
        }

        visit(ty, symbols, &mut HashSet::new())
    }

    /// Charge `count` elements against the materialization budget.
    fn charge_materialized(&mut self, count: u64, location: Option<Location>) -> Result<()> {
        self.materialized_elements = self.materialized_elements.saturating_add(count);
        if self.materialized_elements > MAX_TOTAL_MATERIALIZED_ELEMENTS {
            return Err(Error::ArrayTooLarge {
                length: self.materialized_elements,
                limit: MAX_TOTAL_MATERIALIZED_ELEMENTS,
                location,
            });
        }
        Ok(())
    }

    fn charge_loop_iterations(&mut self, count: u64, location: Location) -> Result<()> {
        self.total_loop_iterations = self.total_loop_iterations.saturating_add(count);
        if self.total_loop_iterations > MAX_LOOP_ITERATIONS {
            return Err(Error::LoopIterationLimitExceeded {
                iterations: self.total_loop_iterations,
                limit: MAX_LOOP_ITERATIONS,
                location,
            });
        }
        Ok(())
    }

    /// Create a fresh entry-point input after charging its complete type
    /// footprint. Internal function calls pass existing CheckedValueRefs and
    /// must not use this path.
    fn materialize_input(&mut self, ty: TypeId, symbols: &SymbolTable<F>, location: Location) -> Result<CheckedValueRef<F>> {
        self.charge_materialized(Self::value_node_footprint(ty, symbols), Some(location))?;
        Ok(CheckedValueRef::new_rc(self.to_input(ty, symbols, location)?))
    }

    fn eval_invoke_args(
        &mut self,
        program: &CheckedProgram<F>,
        contract_id_expr: ExprId,
        method_id_expr: ExprId,
        inputs_expr: ExprId,
        location: Location,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<(F, F, Vec<F>)> {
        let extract_felt = |value: CheckedValueRef<F>, loc: Location| -> Result<F> {
            match &*value.borrow() {
                CheckedValue::Felt(f) => Ok(f.clone()),
                _ => Err(Error::SemaError(psy_sema::Error::TypeMismatch {
                    location: loc,
                    expected: vec![FELT_TYPE],
                    found: value.type_id(),
                })),
            }
        };
        let contract_id = extract_felt(
            self.interpret_expr(program, contract_id_expr, ctx)?,
            program[contract_id_expr].location(),
        )?;
        let method_id = extract_felt(
            self.interpret_expr(program, method_id_expr, ctx)?,
            program[method_id_expr].location(),
        )?;
        let inputs_val = self.interpret_expr(program, inputs_expr, ctx)?;
        let inputs_loc = program[inputs_expr].location();
        let inputs = match &*inputs_val.borrow() {
            CheckedValue::Array(_, elements) => {
                let mut felts = Vec::with_capacity(elements.len());
                for elem in elements {
                    felts.push(extract_felt(elem.clone(), inputs_loc)?);
                }
                felts
            }
            _ => {
                return Err(Error::SemaError(psy_sema::Error::InvalidGenericArguments {
                    location,
                    expected: "[Felt; N]".to_string(),
                    found: ctx.debug_type(inputs_val.type_id()),
                }));
            }
        };
        Ok((contract_id, method_id, inputs))
    }

    pub fn calculate_type_size(&mut self, type_id: TypeId, ctx: &TypeCheckerVisitorContext<F, C>) -> usize {
        self.checked_type_size(type_id, ctx, &mut HashSet::new())
            .unwrap_or_else(|| panic!("Unsupported type for size calculation: {:?}", ctx.symbols[type_id]))
    }

    fn checked_type_size(&self, ty: TypeId, ctx: &TypeCheckerVisitorContext<F, C>, active: &mut HashSet<TypeId>) -> Option<usize> {
        if !active.insert(ty) {
            return None;
        }
        let size = match &ctx.symbols[ty] {
            Type::VOID => Some(0),
            Type::Felt | Type::Bool => Some(1),
            Type::Uint(width) => Some(width.limb_count()),
            Type::Struct(s) => s.fields.values().try_fold(0usize, |sum, field| {
                sum.checked_add(self.checked_type_size(field.ty, ctx, active)?)
            }),
            Type::Tuple(items) => items.iter().try_fold(0usize, |sum, item| {
                sum.checked_add(self.checked_type_size(*item, ctx, active)?)
            }),
            Type::Array(array) => {
                let Type::Const(length) = &ctx.symbols[array.size_ty] else { return None };
                let value = ctx.symbols[length.value].borrow();
                let count = match &*value {
                    CheckedValue::Felt(f) => self.context.get_constant_value(f.clone()),
                    CheckedValue::Uint(f, UintWidth::U32) => self.context.get_constant_value(f[0].clone()),
                    _ => return None,
                };
                self.checked_type_size(array.inner_ty, ctx, active)?.checked_mul(usize::try_from(count).ok()?)
            }
            _ => None,
        };
        active.remove(&ty);
        size
    }

    pub fn to_input(&mut self, ty: TypeId, symbols: &SymbolTable<F>, location: Location) -> Result<CheckedValue<F>> {
        match symbols[ty].clone() {
            Type::Felt => Ok(CheckedValue::Felt(self.context.add_input())),
            Type::Bool => Ok(CheckedValue::Bool(self.context.add_bool_input())),
            Type::Uint(width) => {
                let limbs = width.limb_count();
                Ok(CheckedValue::Uint(
                    std::array::from_fn(|i| if i < limbs { self.context.add_u32_input() } else { self.context.op_const_u32(0) }),
                    width,
                ))
            }
            Type::Tuple(elements) => {
                let mut result = Vec::new();
                for element_type in elements {
                    let value = CheckedValueRef::new_rc(self.to_input(element_type, symbols, location)?);

                    result.push((element_type, value));
                }
                // Tuples live in the primitive scope; read it from the symbol
                // table (the process-global fallback is never set in production).
                let type_id = symbols.get_type_id(Some(symbols.type_scope_id(ty)), symbols[ty].key()).unwrap();

                Ok(CheckedValue::Tuple { type_id, elements: result })
            }
            Type::Struct(s) => {
                let mut result = IndexMap::new();
                for (field_name, field) in &s.fields {
                    result.insert(
                        field_name.clone(),
                        CheckedValueRef::new_rc(self.to_input(field.ty.clone(), symbols, location)?),
                    );
                }
                let type_id = symbols.get_type_id(Some(s.scope_id), symbols[ty].key()).unwrap();
                Ok(CheckedValue::Struct(type_id, result))
            }
            Type::Array(arr) => {
                let size = match &symbols[arr.size_ty] {
                    Type::Const(const_node) => {
                        let const_value_ref = &symbols[const_node.value];
                        match &*const_value_ref.borrow() {
                            CheckedValue::Felt(f) => self.context.get_constant_value(f.clone()) as usize,
                            CheckedValue::Uint(f, UintWidth::U32) => self.context.get_constant_value(f[0].clone()) as usize,
                            _ => {
                                return Err(Error::UnsupportedEntryPointInput {
                                    ty: format!("{:?}", symbols[ty]),
                                    reason: "array size must be a numeric constant",
                                    location,
                                })
                            }
                        }
                    }
                    _ => {
                        return Err(Error::UnsupportedEntryPointInput {
                            ty: format!("{:?}", symbols[ty]),
                            reason: "array size must be a constant expression",
                            location,
                        })
                    }
                };

                let mut elements = Vec::new();
                for _ in 0..size {
                    elements.push(CheckedValueRef::new_rc(self.to_input(arr.inner_ty.clone(), symbols, location)?));
                }

                let type_id = symbols.get_type_id(Some(arr.scope_id), symbols[ty].key()).unwrap();

                Ok(CheckedValue::Array(type_id, elements))
            }
            other => Err(Error::UnsupportedEntryPointInput {
                ty: format!("{:?}", other),
                reason: "this type cannot be passed as an entry-point input",
                location,
            }),
        }
    }

    #[instrument(level = "debug", skip_all)]
    pub fn interpret<I: Into<Ident>>(
        &mut self,
        typechecker: &mut TypeChecker<F, C>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
        contract_name: Option<I>,
        method_names: Vec<I>,
        compile_fn: impl Fn(&C, (String, u32, Vec<F>)) -> DPNFunctionCircuitDefinition,
    ) -> anyhow::Result<Vec<DPNFunctionCircuitDefinition>>
    where
        F: 'static,
    {
        let scope_id = ctx.symbols[ModuleId::root()].scope_id;
        let explicit_contract_name = contract_name.map(|name| ctx.intern(name.into()));
        let contract_definition = self.find_contract_definition(ctx, explicit_contract_name)?;
        self.positional_state_ranges = match contract_definition {
            Some(id) => psy_abi::AbiExtractor::new("contract".into())
                .positional_state_ranges(&mut ctx.program, id).map_err(|err| anyhow::anyhow!("{err}"))?,
            None => vec![0..64],
        };
        let resolved_contract_name = contract_definition.and_then(|id| {
            let node = ctx.definition(id).as_struct()?;
            (explicit_contract_name.is_some() || (method_names.is_empty() && node.attrs.iter().any(|attr| ctx.ident(attr.name).0 == "contract")))
                .then_some(node.name.id)
        });

        let type_ids = if let Some(contract_name) = resolved_contract_name {
            let contract_type_id = ctx.symbols[scope_id]
                .types
                .get::<TypeKey>(&contract_name.into())
                .ok_or(Error::UndefinedFunction)?
                .clone();
            let contract_ref_name = ctx.intern(format!("{}Ref", ctx.ident(contract_name)));
            let contract_ref_type_id = ctx.program[ModuleId::root()].data().definitions.iter()
                .filter_map(|&id| ctx.definition(id).as_struct())
                .find(|node| node.is_generated && node.name.id == contract_ref_name)
                .and_then(|_| ctx.symbols[scope_id].types.get::<TypeKey>(&contract_ref_name.into()).copied());
            let method_names = if method_names.is_empty() {
                self.collect_contract_method_names(ctx, typechecker, contract_type_id, contract_ref_type_id)?
            } else {
                method_names.into_iter().map(|method_name| ctx.intern(method_name.into())).collect()
            };

            method_names
                .into_iter()
                .map(
                    |method_name| match typechecker.find_member(contract_type_id, None, None, method_name, None, ctx) {
                        Ok(type_id) => Ok(type_id),
                        Err(_) => {
                            if let Some(contract_ref_type_id) = contract_ref_type_id {
                                if let Ok(type_id) = typechecker.find_member(contract_ref_type_id, None, None, method_name, None, ctx) {
                                    Ok(type_id)
                                } else {
                                    ctx.symbols[scope_id]
                                        .types
                                        .get::<TypeKey>(&method_name.into())
                                        .ok_or(Error::UndefinedFunction)
                                        .cloned()
                                }
                            } else {
                                ctx.symbols[scope_id]
                                    .types
                                    .get::<TypeKey>(&method_name.into())
                                    .ok_or(Error::UndefinedFunction)
                                    .cloned()
                            }
                        }
                    },
                )
                .collect::<Result<Vec<TypeId>>>()?
        } else {
            let method_names = if method_names.is_empty() {
                vec![ctx.intern("main")]
            } else {
                method_names.into_iter().map(|method_name| ctx.intern(method_name.into())).collect()
            };
            method_names
                .into_iter()
                .map(|method_name| {
                    ctx.symbols[scope_id]
                        .types
                        .get::<TypeKey>(&method_name.into())
                        .ok_or(Error::UndefinedFunction)
                        .cloned()
                })
                .collect::<Result<Vec<TypeId>>>()?
        };
        for &type_id in &type_ids {
            if ctx.symbols[type_id].as_function().is_none() {
                anyhow::bail!("method name resolved to a non-function type (TypeId {type_id:?}); contract methods must be functions");
            }
        }

        let function_definitions: HashMap<_, _> = typechecker.unchecked_checked.iter().filter_map(|(source, checked)| {
            let (NodeId::Def(source), NodeId::Def(checked)) = (source, checked) else { return None };
            let function = typechecker.program[*checked].as_function()?;
            Some((function.type_id, *source))
        }).collect();
        let mut compiled_definitions = Vec::with_capacity(type_ids.len());
        let mut outputs = Vec::new();
        // backup context
        let context = self.context.clone();

        for type_id in type_ids {
            // A method name may resolve to a non-function (struct, const,
            // trait) — e.g. `dargo compile -m Foo` where Foo is a struct.
            // Report instead of unwrapping.
            let Some(node) = ctx.symbols[type_id].as_function() else {
                anyhow::bail!("`-m` target does not name a function (TypeId {type_id:?})");
            };
            let node: &CheckedFunctionNode = node;
            let method_name = ctx.ident(node.name).to_string();
            let is_declared_view = node.attrs.iter().any(|attr| attr.is_contract_view_method());
            let mut parameters = vec![];
            for parameter in node.parameters.iter() {
                // Bound input materialization by the type's element
                // footprint BEFORE building it: `main(a: [Felt; 4_000_000])`
                // previously allocated millions of inputs unchallenged (M4).
                parameters.push(self.materialize_input(parameter.ty, &ctx.symbols, node.location)?);
            }
            let res = self.__interpret__(&typechecker.program, type_id, parameters, ctx)?;
            let compiled = compile_fn(&self.context, res);
            if is_declared_view && !compiled.is_view_function() {
                anyhow::bail!(
                    "method `{}` is marked #[contract::view_method] but writes state or invokes a mutating contract call",
                    method_name
                );
            }
            let definition = function_definitions.get(&type_id)
                .or_else(|| typechecker.poly_of(type_id, ctx).and_then(|source| function_definitions.get(&source)))
                .ok_or_else(|| anyhow::anyhow!("missing declaration for compiled method {method_name}"))?;
            compiled_definitions.push(*definition);
            outputs.push(compiled);
            // restore context
            self.context = context.clone();
            self.total_loop_iterations = 0;
        }

        ctx.program.compiled_contract_definition = contract_definition;
        ctx.program.compiled_method_definitions = compiled_definitions;
        Ok(outputs)
    }

    fn find_contract_definition(&self, ctx: &TypeCheckerVisitorContext<F, C>, name: Option<IdentId>) -> anyhow::Result<Option<DefId>> {
        let definitions = &ctx.program[ModuleId::root()].data().definitions;
        let name = name.map(|id| {
            let requested = ctx.ident(id).0.as_str();
            let generated = definitions.iter().filter_map(|&def| ctx.definition(def).as_struct())
                .any(|node| node.name.id == id && node.is_generated);
            if generated { requested.strip_suffix("Ref").unwrap_or(requested) } else { requested }
        });
        // Prefer the entry module's contract over auxiliary storage for implicit selection.
        for marker in ["contract", "storage"] {
            let mut candidates = definitions.iter().copied().filter(|&id| {
                let Some(node) = ctx.definition(id).as_struct() else { return false };
                !node.is_generated && name.is_none_or(|name| name == ctx.ident(node.name).0.as_str())
                    && node.attrs.iter().any(|attr| ctx.ident(attr.name).0 == marker)
            });
            if let Some(id) = candidates.next() {
                anyhow::ensure!(candidates.next().is_none(), "ambiguous contract storage declaration; select a unique contract name");
                return Ok(Some(id));
            }
        }
        if let Some(name) = name {
            anyhow::bail!("undefined function or missing contract storage declaration for {name}");
        }
        Ok(None)
    }

    fn collect_contract_method_names(
        &self,
        ctx: &TypeCheckerVisitorContext<F, C>,
        typechecker: &TypeChecker<F, C>,
        contract: TypeId,
        contract_ref: Option<TypeId>,
    ) -> anyhow::Result<Vec<IdentId>> {
        let mut names = Vec::new();
        for &id in &ctx.program[ModuleId::root()].data().definitions {
            if let Some(function) = ctx.definition(id).as_function() {
                if function.visibility == Visibility::Public && function.attrs.iter().any(|attr| attr.is_contract_api_method()) {
                    names.push(function.name.id);
                }
            }
        }
        // The checked owner distinguishes same-named types in different modules.
        for implementation in typechecker.program.defs.iter().filter_map(|definition| definition.as_impl()) {
            if implementation.ty != contract && Some(implementation.ty) != contract_ref {
                continue;
            }
            for &id in &implementation.body {
                if let Some(function) = typechecker.program[id].as_function() {
                    if function.visibility == Visibility::Public && function.attrs.iter().any(|attr| attr.is_contract_api_method()) {
                        names.push(function.name.id);
                    }
                }
            }
        }

        names.sort();
        if let Some(duplicate) = names.windows(2).find_map(|pair| (pair[0] == pair[1]).then_some(pair[0])) {
            anyhow::bail!(
                "overloaded contract method `{}` is unsupported; contract entry points must have unique names",
                ctx.ident(duplicate)
            );
        }
        Ok(names)
    }

    #[instrument(level = "debug", skip_all)]
    pub fn test(
        &mut self,
        typechecker: &mut TypeChecker<F, C>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
        compile_fn: impl Fn(&C, (String, u32, Vec<F>)) -> DPNFunctionCircuitDefinition,
    ) -> anyhow::Result<Vec<DPNFunctionCircuitDefinition>>
    where
        F: 'static,
    {
        let mut type_ids = Vec::new();
        ctx.program.dependency_graph.clone().ts::<SemaError>(&mut |&crate_id| {
            // Visit the entry module and all its children for this crate
            let entry_module_id = ModuleId::from(crate_id);
            self.collect_test_functions_from_module_tree(entry_module_id, ctx, &mut type_ids)
                .map_err(|e| match e {
                    Error::SemaError(se) => se,
                    _ => panic!("Unexpected error type in collect_test_functions_from_module_tree"),
                })?;
            Ok(())
        })?;

        let mut outputs = Vec::new();
        // backup context
        let context = self.context.clone();
        for (_, type_ids) in type_ids {
            for type_id in type_ids {
                assert!(ctx.symbols[type_id].as_function().unwrap().parameters.is_empty());

                // Check if the function has a should_panic attribute
                let func = ctx.symbols[type_id].as_function().unwrap();
                let should_panic = func.attrs.iter().find(|attr| attr.is_should_panic()).is_some();
                let func_name = ctx.ident(func.name).to_string();

                // Run the test function
                let result = self.__interpret__(&typechecker.program, type_id, vec![], ctx);

                match (result, should_panic) {
                    // Successful test when not expecting panic
                    (Ok(res), false) => {
                        outputs.push(compile_fn(&self.context, res));
                    }
                    // Failed test when not expecting panic - this is an error
                    (Err(err), false) => {
                        panic!("Test {func_name} failed with error: {err:?}",);
                    }
                    // Successful test when expecting panic - this is an error
                    (Ok(_), true) => {
                        panic!("Test {func_name} passed: Expected panic but test completed successfully");
                    }
                    // Failed test when expecting panic - this is success!
                    (Err(_), true) => {
                        println!("Test {func_name} passed: Panicked as expected")
                    }
                }

                // restore context
                self.context = context.clone();
                self.total_loop_iterations = 0;
            }
        }

        Ok(outputs)
    }

    fn collect_test_functions_from_module_tree(
        &self,
        module_id: ModuleId,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
        type_ids: &mut Vec<(ModuleId, Vec<TypeId>)>,
    ) -> Result<()> {
        // Collect test functions from current module
        let scope_id = ctx.symbols[module_id].scope_id;
        let functions = ctx.symbols[scope_id]
            .types
            .iter()
            .filter(|(_, &v)| {
                ctx.symbols[v.clone()].is_function()
                    && ctx.symbols[v.clone()]
                        .as_function()
                        .map(|x| x.attrs.iter().any(|y| y.is_test()))
                        .unwrap_or(false)
            })
            .map(|(_, v)| v.clone())
            .collect::<Vec<_>>();
        type_ids.push((module_id, functions));

        // Visit all child modules recursively
        let children = ctx.module_children(module_id).to_vec();
        for child_id in children {
            self.collect_test_functions_from_module_tree(child_id, ctx, type_ids)?;
        }

        Ok(())
    }

    fn __interpret__(
        &mut self,
        program: &CheckedProgram<F>,
        type_id: TypeId,
        parameters: Vec<CheckedValueRef<F>>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<(String, u32, Vec<F>)>
    where
        F: 'static,
    {
        let node: &CheckedFunctionNode = ctx.symbols[type_id.clone()].as_function().unwrap();
        let method_name = ctx.program[node.name.id].to_string();
        let mut method_args = Vec::with_capacity(node.parameters.len());

        for parameter in node.parameters.iter() {
            method_args.push((
                ctx.program[parameter.name.id].to_string(),
                self.calculate_type_size(parameter.ty.clone(), ctx),
            ));
        }

        let outputs = self.interpret_function(&program, type_id, parameters, ctx)?.unwrap();

        let method_id = gen_dapen_contract_function_method_id(method_name.clone(), &method_args);

        Ok((method_name, method_id, outputs.to_felts()))
    }

    pub fn typecheck_single(&mut self, file: PathBuf) -> anyhow::Result<(TypeChecker<F, C>, TypeCheckerVisitorContext<F, C>)>
    where
        F: 'static,
    {
        let mut crate_path_graph = Graph::new();
        crate_path_graph.add_node(file);
        self.typecheck(crate_path_graph)
    }

    pub fn typecheck(&mut self, crate_path_graph: Graph<PathBuf>) -> anyhow::Result<(TypeChecker<F, C>, TypeCheckerVisitorContext<F, C>)>
    where
        F: 'static,
    {
        self.typecheck_with_program(crate_path_graph, Program::new())
    }

    pub fn typecheck_with_program(
        &mut self,
        crate_path_graph: Graph<PathBuf>,
        mut program: Program<F>,
    ) -> anyhow::Result<(TypeChecker<F, C>, TypeCheckerVisitorContext<F, C>)>
    where
        F: 'static,
    {
        let mut parser = Parser::new(&mut program, &mut self.context, crate_path_graph);
        parser.parse().map_err(|err| {
            let context = lowering_parse_error(&err, &program);
            anyhow::Error::from(err).context(context)
        })?;

        let mut typechecker = TypeChecker::new(CheckedProgram::new(), Box::new(self.clone()));
        let mut storage_preprocessor: StorageProcessor = StorageProcessor::new();
        let mut default_visitor_context: DefaultVisitorContext<'_, F, C> = DefaultVisitorContext::new(&mut program);
        if let Err(err) = storage_preprocessor.visit_program(&mut default_visitor_context) {
            if let SemaError::CommonError(err) = err {
                return Err(err.into());
            }
            let context = lowering_sema_error(&err, &mut TypeCheckerVisitorContext::<F, C>::new(program));
            return Err(anyhow::Error::from(err).context(context));
        }

        let mut formatter = Formatter::new();
        formatter.visit_program(&mut default_visitor_context)?;
        tracing::debug!("formatted:\n{}", formatter.get_output());

        let mut typechecker_context = TypeCheckerVisitorContext::new(program);
        typechecker.visit_program(&mut typechecker_context).map_err(|err| {
            let context = lowering_sema_error(&err, &mut typechecker_context);
            anyhow::Error::from(err).context(context)
        })?;
        Ok((typechecker, typechecker_context))
    }

    pub fn typecheck_lsp(
        &mut self,
        crate_path_graph: Graph<PathBuf>,
    ) -> std::result::Result<(TypeChecker<F, C>, TypeCheckerVisitorContext<F, C>), TypeCheckError>
    where
        F: 'static,
    {
        let mut program = Program::new();

        let mut parser = Parser::new(&mut program, &mut self.context, crate_path_graph);
        parser.parse().map_err(|err| {
            let err_desc = parse_error_to_diagnostic(&err, &program);
            TypeCheckError::Parse(err_desc)
        })?;

        let mut typechecker = TypeChecker::new(CheckedProgram::new(), Box::new(self.clone()));
        let mut storage_preprocessor: StorageProcessor = StorageProcessor::new();
        let mut default_visitor_context: DefaultVisitorContext<'_, F, C> = DefaultVisitorContext::new(&mut program);
        match storage_preprocessor.visit_program(&mut default_visitor_context) {
            Ok(_) => {}
            Err(err @ SemaError::InvalidGenericArguments { .. }) => {
                let ctx = TypeCheckerVisitorContext::<F, C>::new(program);
                return Err(TypeCheckError::TypeCheck(typecheck_error_to_diagnostic(&err, &ctx)));
            }
            Err(SemaError::CommonError(e)) => {
                return Err(TypeCheckError::StoragePreprocess(format!("Storage analysis error: {}", e)));
            }
            Err(e) => {
                let message = format!("Storage analysis error: {}", e);
                return Err(TypeCheckError::StoragePreprocess(message));
            }
        }

        let mut typechecker_context = TypeCheckerVisitorContext::new(program);
        typechecker.visit_program(&mut typechecker_context).map_err(|err| {
            let err_desc = typecheck_error_to_diagnostic(&err, &mut typechecker_context);
            TypeCheckError::TypeCheck(err_desc)
        })?;
        Ok((typechecker, typechecker_context))
    }

    #[instrument(level = "debug", skip_all)]
    pub fn interpret_function(
        &mut self,
        program: &CheckedProgram<F>,
        type_id: TypeId,
        parameters: Vec<CheckedValueRef<F>>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<ControlState<CheckedValueRef<F>>> {
        Ok(self.interpret_function_with_self_out(program, type_id, parameters, None, ctx)?.0)
    }

    fn interpret_function_with_self_out(
        &mut self,
        program: &CheckedProgram<F>,
        type_id: TypeId,
        parameters: Vec<CheckedValueRef<F>>,
        call_location: Option<Location>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<(ControlState<CheckedValueRef<F>>, Option<CheckedValueRef<F>>)> {
        self.validate_storage_ref_write(type_id, &parameters, call_location, ctx)?;
        let location = ctx.symbols[type_id].as_function().map(|function| function.location);
        if !self.active_functions.insert(type_id) {
            return Err(Error::UnsupportedRecursion { location });
        }
        let scope_id = ctx.symbols[type_id].scope_id();
        ctx.symbols.enter_function(scope_id);
        let res = self.__interpret_function__(program, type_id, parameters, ctx);
        let self_out = match &res {
            Ok(_) => ctx.symbols[type_id]
                .parameters()
                .first()
                .filter(|param| param.qualifier.is_mutable && ctx.ident(param.name.id).0 == "self")
                .and_then(|param| ctx.symbols.get_variable(Some(scope_id), param.name))
                .and_then(|var_id| ctx.symbols.get_value(var_id)),
            Err(_) => None,
        };
        ctx.symbols.exit_function(scope_id);
        self.active_functions.remove(&type_id);
        Ok((res?, self_out))
    }

    fn __interpret_function__(
        &mut self,
        program: &CheckedProgram<F>,
        type_id: TypeId,
        args: Vec<CheckedValueRef<F>>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<ControlState<CheckedValueRef<F>>> {
        let parameters = ctx.symbols[type_id].parameters();

        assert_eq!(
            args.len(),
            parameters.len(),
            "expected {} parameters for main function, got {}",
            parameters.len(),
            args.len()
        );

        for (parameter, arg) in parameters.iter().zip(args.into_iter()) {
            // Bind a copy: callee-side field mutation of a composite
            // parameter must not alias the caller's value (by-value semantics).
            ctx.symbols.set_variable(ctx.symbols[type_id].scope_id(), parameter.name.id, arg.clone())?
        }
        Ok(ControlState::Return(self.interpret_expr(
            program,
            ctx.symbols[type_id].body().ok_or(Error::UndefinedFunction)?,
            ctx,
        )?))
    }

    #[instrument(level = "debug", skip_all)]
    pub fn interpret_while(&mut self, program: &CheckedProgram<F>, stmt_id: StmtId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<()> {
        let node = program[stmt_id].as_while().unwrap();
        loop {
            let predicate = self.interpret_expr(program, node.predicate, ctx)?.to_bool();

            if !self.is_constant(predicate) {
                return Err(Error::UncertainLoopCondition {
                    loop_location: node.location,
                });
            }

            if self.context.get_constant_value(predicate) == 1 {
                self.charge_loop_iterations(1, node.location)?;
                self.interpret_expr(program, node.body, ctx)?;
            } else {
                break Ok(());
            }
        }
    }

    #[instrument(level = "debug", skip_all)]
    pub fn interpret_for(&mut self, program: &CheckedProgram<F>, stmt_id: StmtId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<()> {
        let node = program[stmt_id].as_for().unwrap();
        let start = self.interpret_expr(program, node.start, ctx)?;
        let end_f = self.interpret_expr(program, node.end, ctx)?.to_value();

        if !self.is_constant(start.to_value()) || !self.is_constant(end_f) {
            return Err(Error::UncertainLoopCondition {
                loop_location: node.location,
            });
        }

        let is_u32 = match &*start.borrow() {
            CheckedValue::Uint(_, UintWidth::U32) => true,
            CheckedValue::Felt(_) => false,
            _ => {
                return Err(Error::UncertainLoopCondition {
                    loop_location: node.location,
                });
            }
        };

        let start_val = self.context.get_constant_value(start.to_value());
        let end_val = self.context.get_constant_value(end_f);
        self.charge_loop_iterations(end_val.saturating_sub(start_val), node.location)?;

        ctx.symbols.enter_block(node.scope_id);
        let result = (|| -> Result<()> {
            for current in start_val..end_val {
                let value = if is_u32 {
                    let current_u32 = u32::try_from(current).map_err(|_| Error::ArithmeticOverflow {
                        location: Some(node.location),
                    })?;
                    CheckedValueRef::from_u32(self.context.op_const_u32(current_u32))
                } else {
                    CheckedValueRef::from_felt(self.context.op_const(current))
                };
                ctx.symbols.set_variable(node.scope_id, node.variable, value)?;
                self.interpret_expr(program, node.body, ctx)?;
            }
            Ok(())
        })();
        ctx.symbols.exit_block();
        result
    }

    #[instrument(level = "debug", skip_all)]
    pub fn interpret_statement(
        &mut self,
        program: &CheckedProgram<F>,
        stmt_id: StmtId,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<ControlState<CheckedValueRef<F>>> {
        let node = &program[stmt_id];
        match node {
            CheckedStmtNode::For(r#_for) => self.interpret_for(program, stmt_id, ctx)?,
            CheckedStmtNode::Assignment(r#_assignment) => self.interpret_assignment(program, stmt_id, ctx)?,
            CheckedStmtNode::Variable(_variable) => self.interpret_variable(program, stmt_id, ctx)?,
            CheckedStmtNode::While(r#_while) => self.interpret_while(program, stmt_id, ctx)?,
            CheckedStmtNode::Definition(_definition) => {}
            CheckedStmtNode::Expression(expr_id) => {
                self.interpret_expr(program, *expr_id, ctx)?;
            }
            CheckedStmtNode::Return(_return_node) => {
                return self.interpret_ret(program, stmt_id, ctx);
            }
            CheckedStmtNode::Intrinsic(intrinsic_node) => match intrinsic_node {
                CheckedIntrinsicStmtNode::Assert {
                    left,
                    message,
                    comments: _,
                    location,
                } => {
                    let lhs_value = self.interpret_expr(program, left.clone(), ctx)?;
                    let condition = lhs_value.to_bool();
                    let condition_type = self.context.get_op_type(condition.clone());
                    let condition_is_constant_false = condition_type == DPNOpType::ConstantFalse
                        || (condition_type == DPNOpType::Constant && self.context.get_constant_value(condition.clone()) == 0);
                    if condition_is_constant_false && self.current_branch_activity() == Some(true) {
                        return Err(Error::AssertionFailure {
                            message: message.clone().unwrap_or_default(),
                            location: Some(*location),
                        });
                    }
                    self.context
                        .assert_true(condition, intern_assert_message(message.as_deref()));
                }
                CheckedIntrinsicStmtNode::AssertEq {
                    left,
                    right,
                    message,
                    comments: _,
                    location,
                } => {
                    let lhs_value = self.interpret_expr(program, left.clone(), ctx)?;
                    let rhs_value = self.interpret_expr(program, right.clone(), ctx)?;
                    let lhs = lhs_value.to_value();
                    let rhs = rhs_value.to_value();

                    let both_constant = self.is_constant(lhs.clone()) && self.is_constant(rhs.clone());
                    let constants_differ =
                        both_constant && self.context.get_constant_value(lhs.clone()) != self.context.get_constant_value(rhs.clone());
                    if constants_differ && self.current_branch_activity() == Some(true) {
                        return Err(Error::AssertionFailure {
                            message: message.clone().unwrap_or_default(),
                            location: Some(*location),
                        });
                    }

                    self.context
                        .assert_eq(lhs, rhs, intern_assert_message(message.as_deref()));
                }
                CheckedIntrinsicStmtNode::ClearEntireTree { .. } => {
                    let _result = self.context.clear_entire_tree();
                }
            },
        }
        Ok(ControlState::Normal(CheckedValueRef::new_rc(CheckedValue::Type(VOID_TYPE))))
    }

    #[instrument(level = "debug", skip_all)]
    fn interpret_ret(
        &mut self,
        program: &CheckedProgram<F>,
        stmt_id: StmtId,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<ControlState<CheckedValueRef<F>>> {
        let return_node = program[stmt_id].as_return().unwrap();
        if let Some(expr) = &return_node.ret {
            let value = self.interpret_expr(program, *expr, ctx)?;
            return Ok(ControlState::Return(value));
        }
        Ok(ControlState::Normal(CheckedValueRef::new_rc(CheckedValue::Type(VOID_TYPE))))
    }

    /// Wrap width-active limbs back into the zero-padded 8-limb representation.
    fn checked_from_active<const N: usize>(&mut self, limbs: [F; N], width: UintWidth) -> CheckedValue<F> {
        let zero = self.context.op_const_u32(0);
        CheckedValue::Uint(std::array::from_fn(|i| if i < N { limbs[i].clone() } else { zero.clone() }), width)
    }

    /// A constant uint from host limbs, zero-padding beyond the width.
    fn uint_constant<const N: usize>(&mut self, limbs: &[u32; N], width: UintWidth) -> CheckedValue<F> {
        CheckedValue::Uint(std::array::from_fn(|i| self.context.op_const_u32(if i < N { limbs[i] } else { 0 })), width)
    }

    fn uint_eq<const N: usize>(&mut self, lhs: &[F; 8], rhs: &[F; 8], _width: UintWidth) -> F {
        self.context.op_uint_eq::<N>(std::array::from_fn(|i| lhs[i].clone()), std::array::from_fn(|i| rhs[i].clone()))
    }

    fn interpret_uint_not<const N: usize>(&mut self, limbs: &[F; 8], width: UintWidth) -> CheckedValue<F> {
        let active = width.limb_count();
        if limbs[..active].iter().all(|limb| self.is_constant(*limb)) {
            let inverted: [u32; N] = std::array::from_fn(|i| !(self.context.get_constant_value(limbs[i]) as u32));
            self.uint_constant(&inverted, width)
        } else {
            let value = self.context.op_uint_not::<N>(std::array::from_fn(|i| limbs[i].clone()));
            self.checked_from_active(value, width)
        }
    }

    fn uint_to_felt<const N: usize>(&mut self, limbs: &[F; 8], width: UintWidth) -> CheckedValue<F> {
        let _ = width;
        CheckedValue::Felt(self.context.op_uint_to_felt::<N>(std::array::from_fn(|i| limbs[i].clone())))
    }

    fn uint_from_felt<const N: usize>(&mut self, value: &F, width: UintWidth) -> CheckedValue<F> {
        let converted = self.context.op_uint_from_felt::<N>(value.clone());
        self.checked_from_active(converted, width)
    }

    /// Narrowing uint cast: re-range the active limbs, then assert every
    /// discarded limb is zero.
    fn uint_narrow<const N: usize>(&mut self, limbs: &[F; 8], target: UintWidth, width: UintWidth) -> CheckedValue<F> {
        let _ = width;
        let revalidated = self.context.op_uint_from_limbs::<N>(std::array::from_fn(|i| limbs[i].clone()));
        let zero = self.context.op_const_u32(0);
        for limb in &revalidated[target.limb_count()..] {
            self.context.assert_eq(limb.clone(), zero.clone(), "uint narrowing overflow");
        }
        let live = target.limb_count();
        CheckedValue::Uint(std::array::from_fn(|i| if i < live { revalidated[i].clone() } else { zero.clone() }), target)
    }

    /// Re-range a loaded uint's limbs under the current branch condition, the
    /// same way the u256 loads always have.
    fn uint_revalidate<const N: usize>(&mut self, limbs: &mut [F; 8], width: UintWidth) {
        let _ = width;
        let condition = self.context.get_current_condition();
        let zero = self.context.op_const_u32(0);
        let guarded: [F; N] = std::array::from_fn(|i| self.context.op_select(condition.clone(), limbs[i].clone(), zero.clone()));
        let revalidated = self.context.op_uint_from_limbs(guarded);
        *limbs = std::array::from_fn(|i| if i < N { revalidated[i].clone() } else { zero.clone() });
    }

    // A skipped command still needs a valid Merkle path. Keep the original
    // identity, width and write condition. Hash indices count four-felt leaves.
    fn guard_state_index(&mut self, index: F, current_contract: bool, hash: bool, width: u64) -> Result<F> {
        // A dynamic external target has no locally known Map opening. Even
        // leaf zero may be reserved, so leave its authenticated read intact.
        if !current_contract || self.current_branch_activity() == Some(true) {
            return Ok(index);
        }
        let unit = if hash { 4 } else { 1 };
        if self.is_constant(index) {
            let start = self.context.get_constant_value(index).checked_mul(unit);
            if start.is_some_and(|n| self.positional_state_ranges.iter().any(|r| {
                r.start <= n && n.checked_add(width).is_some_and(|end| end <= r.end)
            })) {
                return Ok(index);
            }
        }
        let range = self.positional_state_ranges.iter().find(|r| r.end - r.start >= width)
            .ok_or_else(|| Error::SemaError(SemaError::CommonError(psy_common::Error::Message(
                format!("no positional state range fits an inactive proof of {width} felts"),
            ))))?;
        let condition = self.context.get_current_condition();
        let fallback = self.context.op_const(range.start / unit);
        Ok(self.context.op_select(condition, index, fallback))
    }

    fn guard_divisor(&mut self, l: F, r: F, is_u32: bool, location: Option<Location>) -> Result<F> {
        let divisor = if self.is_constant(r) && self.context.get_constant_value(r) != 0 {
            r
        } else {
            let condition = self.context.get_current_condition();
            let one = if is_u32 { self.context.op_const_u32(1) } else { self.context.op_const(1) };
            self.context.op_select(condition, r, one)
        };
        if self.is_constant(l) && self.is_constant(divisor) && self.context.get_constant_value(divisor) == 0 {
            return Err(Error::DivisionByZero { location });
        }
        Ok(divisor)
    }

    /// The u32 lane lowers to the native single-limb opcodes directly: the VM
    /// folds its own constants, and inserting the wide-uint expansion here
    /// would change the op graph the u32 paths have always produced.
    fn u32_binop(&mut self, l: &F, r: &F, operator: BinaryOperator, location: Option<Location>) -> Result<F> {
        use BinaryOperator::*;
        if matches!(operator, Add | Sub | Mul | Pow) {
            let is_both_const = self.is_constant(*l) && self.is_constant(*r);
            let is_const_overflow = is_both_const && {
                let a = self.context.get_constant_value(*l);
                let b = self.context.get_constant_value(*r);
                match operator {
                    Add => a + b > u32::MAX as u64,
                    Sub => a < b,
                    Mul => a * b > u32::MAX as u64,
                    // Use the same checked integer power as the VM.
                    Pow => u32_exp("u32 exp", a, b).is_err(),
                    _ => false,
                }
            };
            let branch = self.current_branch_activity();
            if is_const_overflow && branch == Some(true) {
                return Err(Error::ArithmeticOverflow { location });
            }
            if is_const_overflow || (!is_both_const && branch != Some(true)) {
                let condition = self.context.get_current_condition();
                let zero = self.context.op_const_u32(0);
                let l = self.context.op_select(condition, *l, zero);
                let r = self.context.op_select(condition, *r, zero);
                let l = self.context.op_cast_u32(l);
                let r = self.context.op_cast_u32(r);
                return Ok(match operator {
                    Add => self.context.op_u32_add(l, r),
                    Sub => self.context.op_u32_sub(l, r),
                    Mul => self.context.op_u32_mul(l, r),
                    Pow => self.context.op_u32_exp(l, r),
                    _ => unreachable!(),
                });
            }
        }
        // State reads and selects can represent a source u32 as a felt.
        // Apply branch guards before narrowing, including the divisor below.
        let (left, right) = match operator {
            Add | Sub | Mul | Pow => (self.context.op_cast_u32(*l), self.context.op_cast_u32(*r)),
            _ => (*l, *r),
        };
        let (l, r) = (&left, &right);
        Ok(match operator {
            Add => self.context.op_u32_add(l.clone(), r.clone()),
            Sub => self.context.op_u32_sub(l.clone(), r.clone()),
            Mul => self.context.op_u32_mul(l.clone(), r.clone()),
            Div | Mod => {
                // Both branches are evaluated before their results are selected.
                let divisor = self.guard_divisor(*l, *r, true, location)?;
                let condition = self.context.get_current_condition();
                let zero = self.context.op_const_u32(0);
                let dividend = self.context.op_select(condition, *l, zero);
                let dividend = self.context.op_cast_u32(dividend);
                let divisor = self.context.op_cast_u32(divisor);
                if operator == Div {
                    self.context.op_u32_div(dividend, divisor)
                } else {
                    self.context.op_u32_mod(dividend, divisor)
                }
            },
            Pow => self.context.op_u32_exp(l.clone(), r.clone()),
            BitAnd => self.context.op_u32_and(l.clone(), r.clone()),
            BitOr => self.context.op_u32_or(l.clone(), r.clone()),
            BitXor => self.context.op_u32_xor(l.clone(), r.clone()),
            BitShl => self.context.op_u32_shl(l.clone(), r.clone()),
            BitShr => self.context.op_u32_shr(l.clone(), r.clone()),
            Eq => self.context.op_eq(l.clone(), r.clone()),
            Neq => self.context.op_neq(l.clone(), r.clone()),
            Lt => self.context.op_lt(l.clone(), r.clone()),
            Lte => self.context.op_lte(l.clone(), r.clone()),
            Gt => self.context.op_gt(l.clone(), r.clone()),
            Gte => self.context.op_gte(l.clone(), r.clone()),
            _ => unreachable!("type checker admitted a non-u32 operator on u32 operands"),
        })
    }

    // Felt bitwise operations use the canonical unsigned representative.
    // Reuse the checked u64 conversion in both directions so the VM and the
    // circuit reject results outside the field instead of silently reducing them.
    fn felt_bitwise(&mut self, left: F, right: F, operator: BinaryOperator, location: Option<Location>) -> Result<F> {
        use BinaryOperator::*;
        if self.is_constant(left) && self.is_constant(right) {
            let l = self.context.get_constant_value(left);
            let r = self.context.get_constant_value(right);
            let bits = match operator {
                BitAnd => l & r,
                BitOr => l | r,
                BitXor => l ^ r,
                BitShl | BitShr if r >= 64 => 0,
                BitShl => l << r,
                BitShr => l >> r,
                _ => unreachable!("expected a bitwise operator"),
            };
            if psy_vm::dpn::ops::semantics::felt_add(bits, 0) == bits {
                return Ok(self.context.op_const(bits));
            }
            if self.current_branch_activity() == Some(true) {
                return Err(Error::ArithmeticOverflow { location });
            }
        }
        let a = self.context.op_uint_from_felt::<2>(left);
        let b = self.context.op_uint_from_felt::<2>(right);
        let result = match operator {
            BitAnd => self.context.op_uint_and(a, b),
            BitOr => self.context.op_uint_or(a, b),
            BitXor => self.context.op_uint_xor(a, b),
            BitShl | BitShr => {
                let zero = self.context.op_const_u32(0);
                let width = self.context.op_const_u32(64);
                let fits_u32 = self.context.op_eq(b[1], zero);
                let distance = self.context.op_select(fits_u32, b[0], width);
                if operator == BitShl { self.context.op_uint_shl(a, distance) } else { self.context.op_uint_shr(a, distance) }
            }
            _ => unreachable!("expected a bitwise operator"),
        };
        Ok(self.context.op_uint_to_felt(result))
    }

    /// Map a compound assignment operator to the binary operator that folds
    /// to the identical native u32 opcodes.
    fn compound_to_binary(operator: AssignmentOperator) -> BinaryOperator {
        use AssignmentOperator::*;
        match operator {
            AddAssign => BinaryOperator::Add,
            SubAssign => BinaryOperator::Sub,
            MulAssign => BinaryOperator::Mul,
            DivAssign => BinaryOperator::Div,
            ModAssign => BinaryOperator::Mod,
            BitAndAssign => BinaryOperator::BitAnd,
            BitOrAssign => BinaryOperator::BitOr,
            BitXorAssign => BinaryOperator::BitXor,
            BitShlAssign => BinaryOperator::BitShl,
            BitShrAssign => BinaryOperator::BitShr,
            _ => unreachable!("type checker admitted an unsupported compound assignment"),
        }
    }

    /// Wide-uint binary ops (every width except the native u32 lane): host
    /// folding when all active limbs are constant, the limb-generic expansion
    /// otherwise. Ported from the u256 path with the width parameterized.
    fn interpret_wide_uint_binary<const N: usize>(
        &mut self,
        lhs: &[F; 8],
        rhs: &CheckedValueRef<F>,
        operator: BinaryOperator,
        location: Option<Location>,
        width: UintWidth,
    ) -> Result<CheckedValue<F>> {
        use BinaryOperator::*;
        let active = width.limb_count();
        let left: [F; N] = std::array::from_fn(|i| lhs[i].clone());
        let right = rhs.borrow();
        if lhs[..active].iter().all(|limb| self.is_constant(*limb)) {
            if let CheckedValue::Uint(distance, UintWidth::U32) = &*right {
                if self.is_constant(distance[0].clone()) && matches!(operator, BitShl | BitShr) {
                    let shift = self.context.get_constant_value(distance[0].clone()) as usize;
                    let source: [u32; N] = std::array::from_fn(|i| self.context.get_constant_value(lhs[i].clone()) as u32);
                    let mut result = [0u32; N];
                    if shift < 32 * N {
                        let whole = shift / 32;
                        let bits = shift % 32;
                        for i in 0usize..N {
                            let origin = if operator == BitShl { i.checked_sub(whole) } else { i.checked_add(whole).filter(|origin| *origin < N) };
                            if let Some(origin) = origin {
                                result[i] |= if operator == BitShl { source[origin] << bits } else { source[origin] >> bits };
                                if bits != 0 {
                                    let adjacent = if operator == BitShl { origin.checked_sub(1) } else { origin.checked_add(1).filter(|origin| *origin < N) };
                                    if let Some(adjacent) = adjacent {
                                        result[i] |= if operator == BitShl { source[adjacent] >> (32 - bits) } else { source[adjacent] << (32 - bits) };
                                    }
                                }
                            }
                        }
                    }
                    return Ok(self.uint_constant(&result, width));
                }
            }
            if let CheckedValue::Uint(other, other_width) = &*right {
                if *other_width == width && other[..active].iter().all(|limb| self.is_constant(*limb)) {
                    let a: [u32; N] = std::array::from_fn(|i| self.context.get_constant_value(lhs[i].clone()) as u32);
                    let b: [u32; N] = std::array::from_fn(|i| self.context.get_constant_value(other[i].clone()) as u32);
                    let branch = self.current_branch_activity();
                    let folded = match operator {
                        Add => {
                            let mut carry = 0u64;
                            let limbs = std::array::from_fn(|i| {
                                let sum = a[i] as u64 + b[i] as u64 + carry;
                                carry = sum >> 32;
                                sum as u32
                            });
                            if carry != 0 {
                                if branch == Some(true) { return Err(Error::ArithmeticOverflow { location }); }
                                None
                            } else {
                                Some(limbs)
                            }
                        }
                        Sub => {
                            let mut borrow = 0i64;
                            let limbs = std::array::from_fn(|i| {
                                let difference = a[i] as i64 - b[i] as i64 - borrow;
                                borrow = (difference < 0) as i64;
                                difference as u32
                            });
                            if borrow != 0 {
                                if branch == Some(true) { return Err(Error::ArithmeticOverflow { location }); }
                                None
                            } else {
                                Some(limbs)
                            }
                        }
                        Mul => {
                            let mut product = vec![0u32; 2 * N];
                            for i in 0..N {
                                let mut carry = 0u64;
                                for j in 0..N {
                                    let sum = product[i + j] as u64 + a[i] as u64 * b[j] as u64 + carry;
                                    product[i + j] = sum as u32;
                                    carry = sum >> 32;
                                }
                                product[i + N] = carry as u32;
                            }
                            if product[N..].iter().any(|limb| *limb != 0) {
                                if branch == Some(true) { return Err(Error::ArithmeticOverflow { location }); }
                                None
                            } else {
                                Some(std::array::from_fn(|i| product[i]))
                            }
                        }
                        BitAnd => Some(std::array::from_fn(|i| a[i] & b[i])),
                        BitOr => Some(std::array::from_fn(|i| a[i] | b[i])),
                        BitXor => Some(std::array::from_fn(|i| a[i] ^ b[i])),
                        Div | Mod => {
                            if b.iter().all(|limb| *limb == 0) {
                                if branch == Some(true) { return Err(Error::DivisionByZero { location }); }
                                None
                            } else {
                                let mut quotient = [0u32; N];
                                let mut remainder = vec![0u32; N + 1];
                                for bit in (0..32 * N).rev() {
                                    let mut carry = (a[bit / 32] >> (bit % 32)) & 1;
                                    for limb in remainder.iter_mut() {
                                        let next = *limb >> 31;
                                        *limb = (*limb << 1) | carry;
                                        carry = next;
                                    }
                                    if remainder[N] != 0 || remainder[..N].iter().rev().cmp(b.iter().rev()).is_ge() {
                                        let mut borrow = 0i64;
                                        for i in 0..N {
                                            let difference = remainder[i] as i64 - b[i] as i64 - borrow;
                                            remainder[i] = difference as u32;
                                            borrow = (difference < 0) as i64;
                                        }
                                        remainder[N] = remainder[N].wrapping_sub(borrow as u32);
                                        quotient[bit / 32] |= 1 << (bit % 32);
                                    }
                                }
                                Some(if operator == Div { quotient } else { std::array::from_fn(|i| remainder[i]) })
                            }
                        }
                        Eq | Neq | Lt | Lte | Gt | Gte => {
                            let order = a.iter().rev().cmp(b.iter().rev());
                            let value = match operator {
                                Eq => order.is_eq(), Neq => order.is_ne(), Lt => order.is_lt(),
                                Lte => order.is_le(), Gt => order.is_gt(), Gte => order.is_ge(), _ => unreachable!(),
                            };
                            return Ok(CheckedValue::Bool(if value { self.context.op_true() } else { self.context.op_false() }));
                        }
                        _ => None,
                    };
                    if let Some(limbs) = folded {
                        return Ok(self.uint_constant(&limbs, width));
                    }
                    if branch == Some(false) && matches!(operator, Add | Sub | Mul | Div | Mod) {
                        return Ok(self.uint_constant(&[0; N], width));
                    }
                }
            }
        }
        let other_width = match &*right {
            CheckedValue::Uint(_, width) => Some(*width),
            _ => None,
        };
        // Bind the rhs limbs once; padded limbs must never reach the expansion.
        let (r, r_width) = match &*right {
            CheckedValue::Uint(r, w) => (r, *w),
            _ => unreachable!("type checker admitted a non-uint rhs for a uint binary op"),
        };
        let same_width = r_width == width;
        let other = || std::array::from_fn(|i| r[i].clone());
        let limbs = match (operator, same_width) {
            (Add, true) => Some(self.context.op_uint_add(left, other())),
            (Sub, true) => Some(self.context.op_uint_sub(left, other())),
            (Mul, true) => Some(self.context.op_uint_mul(left, other())),
            (BitAnd, true) => Some(self.context.op_uint_and(left, other())),
            (BitOr, true) => Some(self.context.op_uint_or(left, other())),
            (BitXor, true) => Some(self.context.op_uint_xor(left, other())),
            (Div, true) => Some(self.context.op_uint_div_rem(left, other()).0),
            (Mod, true) => Some(self.context.op_uint_div_rem(left, other()).1),
            (BitShl, _) if r_width == UintWidth::U32 => Some(self.context.op_uint_shl(left, r[0].clone())),
            (BitShr, _) if r_width == UintWidth::U32 => Some(self.context.op_uint_shr(left, r[0].clone())),
            _ => None,
        };
        if let Some(limbs) = limbs {
            return Ok(self.checked_from_active::<N>(limbs, width));
        }
        let boolean = match (operator, same_width) {
            (Eq, true) => self.context.op_uint_eq(left, other()),
            (Neq, true) => {
                let equal = self.context.op_uint_eq(left, other());
                self.context.op_bool_not(equal)
            }
            (Lt, true) => self.context.op_uint_lt(left, other()),
            (Gt, true) => self.context.op_uint_lt(other(), left),
            (Lte, true) => {
                let greater = self.context.op_uint_lt(other(), left);
                self.context.op_bool_not(greater)
            }
            (Gte, true) => {
                let less = self.context.op_uint_lt(left, other());
                self.context.op_bool_not(less)
            }
            _ => unreachable!("type checker admitted an unsupported {:?} operator on {:?} operands", operator, other_width),
        };
        Ok(CheckedValue::Bool(boolean))
    }

    #[instrument(level = "debug", skip_all)]
    pub fn interpret_value(
        &mut self,
        program: &CheckedProgram<F>,
        node: &CheckedValueNode<F>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedValue<F>> {
        Ok(match node {
            CheckedValueNode::Felt(value, _location) => CheckedValue::Felt(*value),
            CheckedValueNode::Bool(value, _location) => CheckedValue::Bool(*value),
            CheckedValueNode::Uint(value, width, _location) => {
                let limbs = width.limb_count();
                CheckedValue::Uint(std::array::from_fn(|i| self.context.op_const_u32(if i < limbs { value[i] } else { 0 })), *width)
            }
            CheckedValueNode::Array(type_id, elements, _location) => {
                self.charge_materialized(elements.len() as u64, None)?;
                let mut values = Vec::new();
                for element in elements {
                    values.push(self.interpret_expr(program, *element, ctx)?);
                }
                CheckedValue::Array(*type_id, values)
            }
            CheckedValueNode::ArrayRepeat(type_id, element, size, location) => {
                let raw_count = size.as_u64().expect("array repeat length must be an integer");
                if raw_count > MAX_MATERIALIZED_ARRAY_ELEMENTS as u64 {
                    return Err(Error::ArrayTooLarge {
                        length: raw_count,
                        limit: MAX_MATERIALIZED_ARRAY_ELEMENTS as u64,
                        location: Some(*location),
                    });
                }
                let count = usize::try_from(raw_count).map_err(|_| Error::ArrayTooLarge {
                    length: raw_count,
                    limit: MAX_MATERIALIZED_ARRAY_ELEMENTS as u64,
                    location: Some(*location),
                })?;
                let elem_footprint = Self::value_node_footprint(program[*element].ty(), &ctx.symbols);
                self.charge_materialized((count as u64).saturating_mul(elem_footprint), Some(*location))?;
                let mut values = Vec::new();
                values.try_reserve_exact(count).map_err(|_| Error::ArrayAllocationFailed {
                    length: count,
                    location: Some(*location),
                })?;
                let value = self.interpret_expr(program, *element, ctx)?;
                for _ in 0..count {
                    values.push(value.clone());
                }
                CheckedValue::Array(*type_id, values)
            }
            CheckedValueNode::Struct(type_id, field_values, _location) => {
                let mut values = IndexMap::new();
                for (field_name, field_value) in field_values {
                    values.insert(field_name.clone(), self.interpret_expr(program, *field_value, ctx)?);
                }
                CheckedValue::Struct(*type_id, values)
            }
            CheckedValueNode::Type(type_id) => CheckedValue::Type(*type_id),
            CheckedValueNode::Tuple(type_id, elements, _location) => {
                let mut values = Vec::new();
                for (elem_type, expr_id) in elements {
                    let value = self.interpret_expr(program, *expr_id, ctx)?;

                    values.push((*elem_type, value));
                }
                CheckedValue::Tuple {
                    type_id: *type_id,
                    elements: values,
                }
            }
        })
    }

    #[instrument(level = "debug", skip_all)]
    pub fn interpret_unary(
        &mut self,
        program: &CheckedProgram<F>,
        unary_node: &CheckedUnaryNode,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedValue<F>> {
        let rhs_value = self.interpret_expr(program, unary_node.rhs, ctx)?;
        let rhs_borrow = rhs_value.borrow();

        Ok(match (&*rhs_borrow, unary_node.operator) {
            (CheckedValue::Felt(b), UnaryOperator::Neg) => CheckedValue::Felt(self.context.op_neg(*b)),
            (CheckedValue::Bool(b), UnaryOperator::Neg) => CheckedValue::Bool(self.context.op_bool_not(*b)),
            (CheckedValue::Uint(v, width), UnaryOperator::Not) => dispatch_uint_width!(self, *width, interpret_uint_not(v)),
            (CheckedValue::Bool(v), UnaryOperator::Not) => CheckedValue::Bool(self.context.op_bool_not(*v)),
            _ => unreachable!("type checker admitted an unsupported unary operand"),
        })
    }

    // A flattened branch or short-circuit RHS still evaluates its gates.
    // Give checked operations harmless operands on that path only.
    fn guard_branch_operand(&mut self, value: &CheckedValueRef<F>, fallback: u32) -> CheckedValueRef<F> {
        let gate = self.context.get_current_condition();
        match &*value.borrow() {
            CheckedValue::Felt(n) => CheckedValueRef::from_felt(self.context.op_select(gate, *n, F::from(fallback))),
            CheckedValue::Uint(limbs, width) => CheckedValueRef::new_rc(CheckedValue::Uint(
                std::array::from_fn(|i| self.context.op_select(gate, limbs[i], F::from(if i == 0 { fallback } else { 0 }))),
                *width,
            )),
            _ => value.clone(),
        }
    }

    #[instrument(level = "debug", skip_all)]
    pub fn interpret_binary(
        &mut self,
        program: &CheckedProgram<F>,
        binary_node: &CheckedBinaryNode,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedValue<F>> {
        use BinaryOperator::*;
        let lhs_value = self.interpret_expr(program, binary_node.lhs, ctx)?;
        if matches!(binary_node.operator, And | Or) {
            let lhs = lhs_value.to_bool();
            let is_and = binary_node.operator == And;
            if self.is_constant(lhs) {
                if (self.context.get_constant_value(lhs) != 0) != is_and {
                    return Ok(CheckedValue::Bool(lhs));
                }
                return Ok(CheckedValue::Bool(self.interpret_expr(program, binary_node.rhs, ctx)?.to_bool()));
            }

            let gate = if is_and { lhs } else { self.context.op_bool_not(lhs) };
            self.context.start_if_block(gate);
            let outer_rhs = std::mem::replace(&mut self.in_logical_rhs, true);
            let rhs = self.interpret_expr(program, binary_node.rhs, ctx);
            self.in_logical_rhs = outer_rhs;
            self.context.end_if_block();
            let rhs = rhs?.to_bool();
            return Ok(CheckedValue::Bool(if is_and { self.context.op_bool_and(lhs, rhs) } else { self.context.op_bool_or(lhs, rhs) }));
        }
        let rhs_value = self.interpret_expr(program, binary_node.rhs, ctx)?;
        if self.in_logical_rhs && matches!(binary_node.operator, Div | Mod | Add | Sub | Mul | Pow | BitAnd | BitOr | BitXor | BitShl | BitShr) {
            let constants = lhs_value.to_felts().into_iter().chain(rhs_value.to_felts()).all(|f| self.is_constant(f));
            if constants {
                // Preserve constant folding for loop bounds and other static expressions.
                match self.lower_binary_values(binary_node, &lhs_value, &rhs_value) {
                    Err(Error::DivisionByZero { .. } | Error::ArithmeticOverflow { .. }) => {}
                    result => return result,
                }
            }
            let lhs = self.guard_branch_operand(&lhs_value, 0);
            let rhs = self.guard_branch_operand(&rhs_value, u32::from(matches!(binary_node.operator, Div | Mod)));
            return self.lower_binary_values(binary_node, &lhs, &rhs);
        }
        self.lower_binary_values(binary_node, &lhs_value, &rhs_value)
    }

    fn lower_binary_values(
        &mut self,
        binary_node: &CheckedBinaryNode,
        lhs_value: &CheckedValueRef<F>,
        rhs_value: &CheckedValueRef<F>,
    ) -> Result<CheckedValue<F>> {
        use BinaryOperator::*;
        // Wide-uint lane (every width except u32): one width-generic path —
        // host folding on constant limbs, the limb-generic expansion otherwise.
        // The native u32 lane stays in the scalar match below so its op graph
        // (folded inside the VM) is unchanged.
        if let CheckedValue::Uint(limbs, width) = &*lhs_value.borrow() {
            if *width != UintWidth::U32 {
                let operator = binary_node.operator;
                let location = binary_node.location;
                let rhs = rhs_value;
                return dispatch_uint_width!(self, *width, interpret_wide_uint_binary(limbs, rhs, operator, Some(location)));
            }
        }

        let value = match (&*lhs_value.borrow(), &*rhs_value.borrow(), binary_node.operator) {
            (CheckedValue::Felt(l), CheckedValue::Felt(r), Add) => self.context.op_add(*l, *r),
            (CheckedValue::Felt(l), CheckedValue::Felt(r), Sub) => self.context.op_sub(*l, *r),
            (CheckedValue::Felt(l), CheckedValue::Felt(r), Mul) => self.context.op_mul(*l, *r),
            (CheckedValue::Felt(l), CheckedValue::Felt(r), Div) => {
                let d = self.guard_divisor(*l, *r, false, Some(binary_node.location))?;
                self.context.op_div(*l, d)
            }
            (CheckedValue::Felt(l), CheckedValue::Felt(r), Pow) => self.context.op_exp(*l, *r),
            (CheckedValue::Felt(l), CheckedValue::Felt(r), Mod) => {
                let d = self.guard_divisor(*l, *r, false, Some(binary_node.location))?;
                self.context.op_mod(*l, d)
            }
            (CheckedValue::Felt(l), CheckedValue::Felt(r), op @ (BitAnd | BitOr | BitXor | BitShl | BitShr)) => self.felt_bitwise(*l, *r, op, Some(binary_node.location))?,
            (CheckedValue::Felt(l), CheckedValue::Felt(r), Eq) => self.context.op_eq(*l, *r),
            (CheckedValue::Felt(l), CheckedValue::Felt(r), Neq) => self.context.op_neq(*l, *r),
            (CheckedValue::Felt(l), CheckedValue::Felt(r), Lt) => self.context.op_lt(*l, *r),
            (CheckedValue::Felt(l), CheckedValue::Felt(r), Lte) => self.context.op_lte(*l, *r),
            (CheckedValue::Felt(l), CheckedValue::Felt(r), Gt) => self.context.op_gt(*l, *r),
            (CheckedValue::Felt(l), CheckedValue::Felt(r), Gte) => self.context.op_gte(*l, *r),

            (CheckedValue::Uint(l, UintWidth::U32), CheckedValue::Uint(r, UintWidth::U32), op) => self.u32_binop(&l[0], &r[0], op, Some(binary_node.location))?,

            (CheckedValue::Bool(l), CheckedValue::Bool(r), Eq) => self.context.op_eq(*l, *r),
            (CheckedValue::Bool(l), CheckedValue::Bool(r), Neq) => self.context.op_neq(*l, *r),
            (CheckedValue::Bool(l), CheckedValue::Bool(r), Lt) => self.context.op_lt(*l, *r),
            (CheckedValue::Bool(l), CheckedValue::Bool(r), Lte) => self.context.op_lte(*l, *r),
            (CheckedValue::Bool(l), CheckedValue::Bool(r), Gt) => self.context.op_gt(*l, *r),
            (CheckedValue::Bool(l), CheckedValue::Bool(r), Gte) => self.context.op_gte(*l, *r),
            (CheckedValue::Bool(l), CheckedValue::Bool(r), BitXor) => self.context.op_bool_xor(*l, *r),

            (l, r, op) => unreachable!("interpret_binary: unsupported operands ({l:?}) ({op:?}) ({r:?})"),
        };

        match binary_node.type_id {
            id if id == BOOL_TYPE => Ok(CheckedValue::Bool(value)),
            id if id == U32_TYPE => Ok(CheckedValue::Uint(
                std::array::from_fn(|i| if i == 0 { value.clone() } else { F::from(0u32) }),
                UintWidth::U32,
            )),
            _ => Ok(CheckedValue::Felt(value)),
        }
    }

    #[instrument(level = "debug", skip_all)]
    pub fn interpret_assignment_value(
        &mut self,
        _program: &CheckedProgram<F>,
        old_value: &CheckedValueRef<F>,
        operator: AssignmentOperator,
        value: CheckedValueRef<F>,
        _ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedValueRef<F>> {
        use AssignmentOperator::*;

        let original = old_value;
        let guarded;
        let (old_value, value) = if self.in_logical_rhs && operator != Eq {
            guarded = self.guard_branch_operand(old_value, 0);
            (&guarded, self.guard_branch_operand(&value, u32::from(matches!(operator, DivAssign | ModAssign))))
        } else {
            (old_value, value)
        };
        let wide_lhs = match (&*old_value.borrow(), &*value.borrow()) {
            (CheckedValue::Uint(l, width), CheckedValue::Uint(_, _)) if *width != UintWidth::U32 && operator != Eq => Some((l.clone(), *width)),
            _ => None,
        };
        if let Some((l, width)) = wide_lhs {
            let new_value = CheckedValueRef::new_rc(dispatch_uint_width!(
                self,
                width,
                interpret_wide_uint_binary(&l, &value, Self::compound_to_binary(operator), None)
            )?);
            return Ok(CheckedValueRef::<F>::select(
                &mut self.context,
                &new_value,
                original,
                &|ctx: &mut C, n: &F, o: &F| ctx.cset(o.clone(), n.clone()),
            ));
        }

        let new_value = match (&*old_value.borrow(), &*value.borrow(), operator) {
            (_, _, Eq) => value.clone(),

            (CheckedValue::Felt(l), CheckedValue::Felt(r), AddAssign) => CheckedValueRef::from_felt(self.context.op_add(*l, *r)),
            (CheckedValue::Felt(l), CheckedValue::Felt(r), SubAssign) => CheckedValueRef::from_felt(self.context.op_sub(*l, *r)),
            (CheckedValue::Felt(l), CheckedValue::Felt(r), MulAssign) => CheckedValueRef::from_felt(self.context.op_mul(*l, *r)),
            (CheckedValue::Felt(l), CheckedValue::Felt(r), DivAssign) => {
                let d = self.guard_divisor(*l, *r, false, None)?;
                CheckedValueRef::from_felt(self.context.op_div(*l, d))
            }
            (CheckedValue::Felt(l), CheckedValue::Felt(r), ModAssign) => {
                let d = self.guard_divisor(*l, *r, false, None)?;
                CheckedValueRef::from_felt(self.context.op_mod(*l, d))
            }
            (CheckedValue::Felt(l), CheckedValue::Felt(r), op @ (BitAndAssign | BitOrAssign | BitXorAssign | BitShlAssign | BitShrAssign)) => {
                CheckedValueRef::from_felt(self.felt_bitwise(*l, *r, Self::compound_to_binary(op), None)?)
            }

            (CheckedValue::Uint(l, UintWidth::U32), CheckedValue::Uint(r, UintWidth::U32), op) => CheckedValueRef::from_u32(self.u32_binop(&l[0], &r[0], Self::compound_to_binary(op), None)?),

            (CheckedValue::Bool(l), CheckedValue::Bool(r), BitXorAssign) => CheckedValueRef::from_bool(self.context.op_bool_xor(*l, *r)),

            _ => unreachable!(),
        };

        Ok(CheckedValueRef::<F>::select(
            &mut self.context,
            &new_value,
            original,
            &|ctx: &mut C, n: &F, o: &F| ctx.cset(o.clone(), n.clone()),
        ))
    }

    #[instrument(level = "debug", skip_all)]
    fn __interpret_expr__(
        &mut self,
        program: &CheckedProgram<F>,
        node: &CheckedExprNode<F>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedValueRef<F>> {
        match node {
            CheckedExprNode::Path(path) => Ok(self.interpret_path(program, path, ctx)?),
            CheckedExprNode::Intrinsic(ctx_node) => Ok({
                match ctx_node {
                    CheckedIntrinsicExprNode::GetUserId { .. } => CheckedValueRef::from_felt(self.context.get_user_id()),
                    CheckedIntrinsicExprNode::GetContractId { .. } => CheckedValueRef::from_felt(self.context.get_contract_id()),
                    CheckedIntrinsicExprNode::GetContractDeployer { contract_id, .. } => {
                        let contract_id = self.interpret_expr(program, contract_id.clone(), ctx)?.to_felt();
                        CheckedValueRef::from_felt(self.context.get_contract_deployer(contract_id))
                    }
                    CheckedIntrinsicExprNode::GetContractStateTreeHeight { contract_id, .. } => {
                        let contract_id = self.interpret_expr(program, *contract_id, ctx)?.to_felt();
                        CheckedValueRef::from_felt(self.context.get_contract_state_tree_height(contract_id))
                    }
                    CheckedIntrinsicExprNode::GetCallerContractId { .. } => CheckedValueRef::from_felt(self.context.get_caller_contract_id()),
                    CheckedIntrinsicExprNode::GetCheckpointId { .. } => CheckedValueRef::from_felt(self.context.get_checkpoint_id()),
                    CheckedIntrinsicExprNode::GetUserBalance { .. } => CheckedValueRef::from_felt(self.context.get_user_balance()),
                    CheckedIntrinsicExprNode::GetLastNonce { .. } => CheckedValueRef::from_felt(self.context.get_last_nonce()),
                    CheckedIntrinsicExprNode::GetUserPublicKeyHash { type_id, .. } => {
                        CheckedValueRef::from_vec(type_id.clone(), self.context.get_user_public_key_hash())
                    }
                    CheckedIntrinsicExprNode::GetSessionProofTreeRoot { type_id, .. } => {
                        CheckedValueRef::from_vec(type_id.clone(), self.context.get_session_proof_tree_root())
                    }
                    CheckedIntrinsicExprNode::GetStateHashAt { slot_index, type_id, .. } => {
                        let slot_index = self.interpret_expr(program, slot_index.clone(), ctx)?.to_felt();
                        let slot_index = self.guard_state_index(slot_index, true, true, 4)?;
                        CheckedValueRef::from_vec(type_id.clone(), self.context.get_state_hash_at(slot_index))
                    }
                    CheckedIntrinsicExprNode::ImtGet {
                        key,
                        base_offset,
                        capacity,
                        type_id,
                        ..
                    } => {
                        let key = self.interpret_expr(program, key.clone(), ctx)?.to_array();
                        let base_offset = self.interpret_expr(program, base_offset.clone(), ctx)?.to_felt();
                        let capacity = self.interpret_expr(program, capacity.clone(), ctx)?.to_felt();
                        CheckedValueRef::from_vec(type_id.clone(), self.context.imt_get_value(key, base_offset, capacity))
                    }
                    CheckedIntrinsicExprNode::ImtGetOtherUser {
                        contract_state_tree_height,
                        user_id,
                        contract_id,
                        key,
                        base_offset,
                        capacity,
                        type_id,
                        ..
                    } => {
                        let contract_state_tree_height = self.interpret_expr(program, contract_state_tree_height.clone(), ctx)?.to_felt();
                        let user_id = self.interpret_expr(program, user_id.clone(), ctx)?.to_felt();
                        let contract_id = self.interpret_expr(program, contract_id.clone(), ctx)?.to_felt();
                        let key = self.interpret_expr(program, key.clone(), ctx)?.to_array();
                        let base_offset = self.interpret_expr(program, base_offset.clone(), ctx)?.to_felt();
                        let capacity = self.interpret_expr(program, capacity.clone(), ctx)?.to_felt();
                        let is_current = self.context.get_op_type(contract_id) == DPNOpType::GetContractId
                            && self.context.get_op_type(user_id) == DPNOpType::GetUserId;
                        let value = if is_current {
                            self.context.imt_get_value(key, base_offset, capacity)
                        } else {
                            self.context
                                .imt_get_other_user_value(contract_state_tree_height, user_id, contract_id, key, base_offset, capacity)
                        };
                        CheckedValueRef::from_vec(type_id.clone(), value)
                    }
                    CheckedIntrinsicExprNode::GetOtherContractStateHashAt {
                        contract_state_tree_height,
                        contract_id,
                        slot_index,
                        type_id,
                        ..
                    } => {
                        let contract_state_tree_height = self.interpret_expr(program, contract_state_tree_height.clone(), ctx)?.to_felt();
                        let contract_id = self.interpret_expr(program, contract_id.clone(), ctx)?.to_felt();
                        let slot_index = self.interpret_expr(program, slot_index.clone(), ctx)?.to_felt();
                        CheckedValueRef::from_vec(
                            type_id.clone(),
                            self.context
                                .get_other_contract_state_hash_at(contract_state_tree_height, contract_id, slot_index),
                        )
                    }
                    CheckedIntrinsicExprNode::GetOtherUserContractStateHashAt {
                        contract_state_tree_height,
                        user_id,
                        contract_id,
                        slot_index,
                        type_id,
                        ..
                    } => {
                        let contract_state_tree_height = self.interpret_expr(program, contract_state_tree_height.clone(), ctx)?.to_felt();
                        let user_id = self.interpret_expr(program, user_id.clone(), ctx)?.to_felt();
                        let contract_id = self.interpret_expr(program, contract_id.clone(), ctx)?.to_felt();
                        let slot_index = self.interpret_expr(program, slot_index.clone(), ctx)?.to_felt();
                        let slot_index = self.guard_state_index(slot_index, self.context.get_op_type(contract_id) == DPNOpType::GetContractId, true, 4)?;
                        CheckedValueRef::from_vec(
                            type_id.clone(),
                            self.context
                                .get_other_user_contract_state_hash_at(contract_state_tree_height, user_id, contract_id, slot_index),
                        )
                    }
                    CheckedIntrinsicExprNode::GetOtherUserContractStateHashAtCheckpoint {
                        checkpoint_id,
                        contract_state_tree_height,
                        user_id,
                        contract_id,
                        slot_index,
                        type_id,
                        ..
                    } => {
                        let checkpoint_id = self.interpret_expr(program, checkpoint_id.clone(), ctx)?.to_felt();
                        let contract_state_tree_height = self.interpret_expr(program, contract_state_tree_height.clone(), ctx)?.to_felt();
                        let user_id = self.interpret_expr(program, user_id.clone(), ctx)?.to_felt();
                        let contract_id = self.interpret_expr(program, contract_id.clone(), ctx)?.to_felt();
                        let slot_index = self.interpret_expr(program, slot_index.clone(), ctx)?.to_felt();
                        let slot_index = self.guard_state_index(slot_index, self.context.get_op_type(contract_id) == DPNOpType::GetContractId, true, 4)?;
                        CheckedValueRef::from_vec(
                            type_id.clone(),
                            self.context.get_other_user_contract_state_hash_at_checkpoint(
                                checkpoint_id,
                                contract_state_tree_height,
                                user_id,
                                contract_id,
                                slot_index,
                            ),
                        )
                    }
                    CheckedIntrinsicExprNode::CSetStateHashAt {
                        slot_index,
                        new_value,
                        type_id,
                        ..
                    } => {
                        let new_value = self.interpret_expr(program, new_value.clone(), ctx)?.to_array();
                        let slot_index = self.interpret_expr(program, slot_index.clone(), ctx)?.to_felt();
                        let slot_index = self.guard_state_index(slot_index, true, true, 4)?;
                        CheckedValueRef::from_vec(type_id.clone(), self.context.cset_state_hash_at(slot_index, new_value))
                    }
                    CheckedIntrinsicExprNode::ImtSet {
                        key,
                        new_value,
                        base_offset,
                        capacity,
                        type_id,
                        ..
                    } => {
                        let key = self.interpret_expr(program, key.clone(), ctx)?.to_array();
                        let new_value = self.interpret_expr(program, new_value.clone(), ctx)?.to_array();
                        let base_offset = self.interpret_expr(program, base_offset.clone(), ctx)?.to_felt();
                        let capacity = self.interpret_expr(program, capacity.clone(), ctx)?.to_felt();
                        CheckedValueRef::from_vec(type_id.clone(), self.context.imt_insert(key, new_value, base_offset, capacity))
                    }
                    CheckedIntrinsicExprNode::ImtContains {
                        key, base_offset, capacity, ..
                    } => {
                        let key = self.interpret_expr(program, key.clone(), ctx)?.to_array();
                        let base_offset = self.interpret_expr(program, base_offset.clone(), ctx)?.to_felt();
                        let capacity = self.interpret_expr(program, capacity.clone(), ctx)?.to_felt();
                        CheckedValueRef::from_bool(self.context.imt_contains(key, base_offset, capacity))
                    }
                    CheckedIntrinsicExprNode::ImtContainsOtherUser {
                        contract_state_tree_height,
                        user_id,
                        contract_id,
                        key,
                        base_offset,
                        capacity,
                        ..
                    } => {
                        let contract_state_tree_height = self.interpret_expr(program, contract_state_tree_height.clone(), ctx)?.to_felt();
                        let user_id = self.interpret_expr(program, user_id.clone(), ctx)?.to_felt();
                        let contract_id = self.interpret_expr(program, contract_id.clone(), ctx)?.to_felt();
                        let key = self.interpret_expr(program, key.clone(), ctx)?.to_array();
                        let base_offset = self.interpret_expr(program, base_offset.clone(), ctx)?.to_felt();
                        let capacity = self.interpret_expr(program, capacity.clone(), ctx)?.to_felt();
                        let is_current = self.context.get_op_type(contract_id) == DPNOpType::GetContractId
                            && self.context.get_op_type(user_id) == DPNOpType::GetUserId;
                        let present = if is_current {
                            self.context.imt_contains(key, base_offset, capacity)
                        } else {
                            self.context
                                .imt_contains_other_user(contract_state_tree_height, user_id, contract_id, key, base_offset, capacity)
                        };
                        CheckedValueRef::from_bool(present)
                    }
                    CheckedIntrinsicExprNode::StorageRead {
                        contract_state_tree_height,
                        user_id,
                        contract_id,
                        offset,
                        ..
                    } => {
                        let contract_state_tree_height = self.interpret_expr(program, contract_state_tree_height.clone(), ctx)?.to_felt();
                        let user_id = self.interpret_expr(program, user_id.clone(), ctx)?.to_felt();
                        let contract_id = self.interpret_expr(program, contract_id.clone(), ctx)?.to_felt();
                        let offset = self.interpret_expr(program, offset.clone(), ctx)?.to_felt();
                        let offset = self.guard_state_index(offset, self.context.get_op_type(contract_id) == DPNOpType::GetContractId, false, 1)?;
                        let value = self.context.op_get_state_felt(contract_state_tree_height, contract_id, user_id, offset);
                        return Ok(CheckedValueRef::from_felt(value));
                    }
                    CheckedIntrinsicExprNode::StorageWrite { offset, value, .. } => {
                        let offset = self.interpret_expr(program, offset.clone(), ctx)?;
                        let value = self.interpret_expr(program, value.clone(), ctx)?;
                        let offset = self.guard_state_index(offset.to_felt(), true, false, 1)?;
                        return Ok(CheckedValueRef::from_felt(
                            self.context.op_set_state_felt(offset, value.to_felt()),
                        ));
                    }
                    CheckedIntrinsicExprNode::Hash { data, type_id, .. } => {
                        let data = self.interpret_expr(program, data.clone(), ctx)?;
                        return Ok(CheckedValueRef::from_vec(type_id.clone(), self.context.hash(&data.to_felts())));
                    }
                    CheckedIntrinsicExprNode::Keccak256 { data, type_id, .. } => {
                        let data = self.interpret_expr(program, data.clone(), ctx)?;
                        let mut words = data.to_felts();
                        if self.current_branch_activity() != Some(true) {
                            let condition = self.context.get_current_condition();
                            let zero = self.context.op_const_u32(0);
                            for word in &mut words {
                                *word = self.context.op_select(condition, *word, zero);
                            }
                        }
                        let limbs = self.context.keccak256(&words).to_vec();
                        let values = limbs.into_iter().map(CheckedValueRef::from_u32).collect();
                        return Ok(CheckedValueRef::new_rc(CheckedValue::Array(type_id.clone(), values)));
                    }
                    CheckedIntrinsicExprNode::HashTwoToOne { left, right, type_id, .. } => {
                        let left = self.interpret_expr(program, left.clone(), ctx)?;
                        let right = self.interpret_expr(program, right.clone(), ctx)?;
                        let left_felts = left.to_felts();
                        let right_felts = right.to_felts();

                        assert!(left_felts.len() == 4, "hash_two_to_one left input must be Hash (4 felts)");
                        assert!(right_felts.len() == 4, "hash_two_to_one right input must be Hash (4 felts)");

                        let left_array: [F; 4] = [left_felts[0].clone(), left_felts[1].clone(), left_felts[2].clone(), left_felts[3].clone()];
                        let right_array: [F; 4] = [
                            right_felts[0].clone(),
                            right_felts[1].clone(),
                            right_felts[2].clone(),
                            right_felts[3].clone(),
                        ];

                        return Ok(CheckedValueRef::from_vec(
                            type_id.clone(),
                            self.context.hash_two_to_one(&left_array, &right_array).to_vec(),
                        ));
                    }
                    CheckedIntrinsicExprNode::MemTransmute { data, target_type, location } => {
                        let data = self.interpret_expr(program, data.clone(), ctx)?;
                        let felts = data.to_felts();
                        let expected = self
                            .checked_type_size(*target_type, ctx, &mut HashSet::new())
                            .ok_or_else(|| Error::SemaError(SemaError::InvalidGenericArguments {
                                location: *location,
                                expected: "a sized type".to_string(),
                                found: ctx.debug_type(*target_type),
                            }))?;
                        if felts.len() != expected {
                            return Err(Error::TransmuteSizeMismatch { expected, actual: felts.len(), location: Some(*location) });
                        }
                        self.charge_materialized(Self::value_node_footprint(*target_type, &ctx.symbols), Some(*location))?;
                        let value = CheckedValueRef::decode_felts(&felts, ctx, *target_type).ok_or(Error::TransmuteSizeMismatch {
                            expected,
                            actual: felts.len(),
                            location: Some(*location),
                        })?;
                        self.validate_decoded_value(&value, *location)?;
                        return Ok(value);
                    }
                    CheckedIntrinsicExprNode::MemSizeOf { query_type: ty, location, .. } => {
                        let size = self
                            .checked_type_size(*ty, ctx, &mut HashSet::new())
                            .ok_or_else(|| Error::SemaError(SemaError::InvalidGenericArguments {
                                location: *location,
                                expected: "a sized type".to_string(),
                                found: ctx.debug_type(*ty),
                            }))?;
                        return Ok(CheckedValueRef::from_felt(self.context.op_const(size as u64)));
                    }
                    CheckedIntrinsicExprNode::StorageReadRange {
                        contract_state_tree_height,
                        user_id,
                        contract_id,
                        offset,
                        length,
                        type_id: _,
                        location,
                    } => {
                        let contract_state_tree_height = self.interpret_expr(program, contract_state_tree_height.clone(), ctx)?.to_felt();
                        let user_id = self.interpret_expr(program, user_id.clone(), ctx)?.to_felt();
                        let contract_id = self.interpret_expr(program, contract_id.clone(), ctx)?.to_felt();
                        let offset = self.interpret_expr(program, offset.clone(), ctx)?.to_felt();
                        let length = self.interpret_expr(program, length.clone(), ctx)?.to_felt();
                        // The range is materialized as a fresh vector: charge
                        // it against the global budget. A whole-struct
                        // Storage::read (Self::size() over several huge array
                        // fields) previously allocated gigabytes with no cap
                        // and no bookkeeping (self-audit finding after P1/P2).
                        let length_value = if self.is_constant(length) {
                            self.to_constant(length)
                        } else {
                            // Non-constant length: charge the per-array cap
                            // as a floor; the actual allocation is bounded by
                            // what the VM returns, and callers reaching here
                            // with a symbolic length are already degenerate.
                            MAX_MATERIALIZED_ARRAY_ELEMENTS as u64
                        };
                        self.charge_materialized(length_value, Some(*location))?;
                        if self.is_constant(length) && length_value > MAX_STATE_RANGE_FELTS {
                            return Err(Error::ArrayTooLarge {
                                length: length_value,
                                limit: MAX_STATE_RANGE_FELTS,
                                location: Some(*location),
                            });
                        }
                        if self.is_constant(length) && length_value == 0 {
                            return Ok(CheckedValueRef::from_vec(UNKOWN_TYPE, Vec::new()));
                        }
                        let offset = self.guard_state_index(offset, self.context.get_op_type(contract_id) == DPNOpType::GetContractId, false, length_value)?;
                        let values =
                            self.context
                                .get_other_user_contract_state_range_at(contract_state_tree_height, user_id, contract_id, offset, length);
                        return Ok(CheckedValueRef::from_vec(UNKOWN_TYPE, values));
                    }
                    CheckedIntrinsicExprNode::StorageWriteRange { offset, values, location, .. } => {
                        let expected = self.checked_type_size(program[*values].ty(), ctx, &mut HashSet::new())
                            .ok_or(Error::InvalidStorageWriteType { location: *location })?;
                        let offset = self.interpret_expr(program, offset.clone(), ctx)?;
                        let values = self.interpret_expr(program, values.clone(), ctx)?;
                        let values = values.to_felts();
                        if values.len() != expected {
                            return Err(Error::StorageWriteWidthMismatch { expected, actual: values.len(), location: Some(*location) });
                        }
                        if !values.is_empty() {
                            let offset = self.guard_state_index(offset.to_felt(), true, false, values.len() as u64)?;
                            self.context.cset_state_range_at(offset, &values);
                        }
                        return Ok(CheckedValueRef::new_rc(CheckedValue::Type(VOID_TYPE)));
                    }
                    CheckedIntrinsicExprNode::InvokeSync {
                        contract_id,
                        method_id,
                        inputs,
                        type_id,
                        location,
                    } => {
                        let (contract_id, method_id, inputs) =
                            self.eval_invoke_args(program, *contract_id, *method_id, *inputs, *location, ctx)?;
                        let output_size = self
                            .checked_type_size(*type_id, ctx, &mut HashSet::new())
                            .ok_or(Error::ArithmeticOverflow { location: Some(*location) })?;
                        let output_len = output_size
                            .try_into()
                            .map_err(|_| Error::ArithmeticOverflow { location: Some(*location) })?;
                        let output_footprint = Self::value_node_footprint(*type_id, &ctx.symbols);
                        self.charge_materialized(output_footprint, Some(*location))?;
                        let outputs = self
                            .context
                            .cinvoke_external_contract_function_sync(contract_id, method_id, inputs, output_len);
                        let value = CheckedValueRef::decode_felts(&outputs, ctx, type_id.clone()).ok_or(Error::TransmuteSizeMismatch {
                            expected: output_size,
                            actual: outputs.len(),
                            location: Some(*location),
                        })?;
                        self.validate_decoded_value(&value, *location)?;
                        return Ok(value);
                    }
                    CheckedIntrinsicExprNode::InvokeDeferred {
                        contract_id,
                        method_id,
                        inputs,
                        type_id,
                        location,
                    } => {
                        let (contract_id, method_id, inputs) =
                            self.eval_invoke_args(program, *contract_id, *method_id, *inputs, *location, ctx)?;
                        self.context.cinvoke_external_contract_function_deferred(contract_id, method_id, inputs);
                        return Ok(CheckedValueRef::new_rc(CheckedValue::Type(type_id.clone())));
                    }
                    CheckedIntrinsicExprNode::Secp256k1Verify {
                        pub_key,
                        msg,
                        sig,
                        type_id,
                        location,
                    } => {
                        let public_key = self.interpret_expr(program, pub_key.clone(), ctx)?.to_u32_array();
                        let msg = self.interpret_expr(program, msg.clone(), ctx)?.to_array();
                        let signature = self.interpret_expr(program, sig.clone(), ctx)?.to_u32_array();

                        return Ok(CheckedValueRef::from_bool(self.context.op_secp256k1_verify(public_key, msg, signature)));
                    }
                    CheckedIntrinsicExprNode::SumBits { bits, type_id, location } => {
                        let bits = self.interpret_expr(program, bits.clone(), ctx)?.to_vec();

                        return Ok(CheckedValueRef::from_felt(self.context.sum_bits(&bits)));
                    }
                    CheckedIntrinsicExprNode::SplitBits {
                        target,
                        num_bits,
                        type_id,
                        location,
                    } => {
                        let target = self.interpret_expr(program, target.clone(), ctx)?.to_felt();
                        let num_bits_felt = self.interpret_expr(program, *num_bits, ctx)?.to_felt();
                        // The length must be a compile-time constant. A
                        // non-constant handle previously leaked its input
                        // *index* through `to_constant`, silently emitting a
                        // circuit with the wrong bit count.
                        if !self.is_constant(num_bits_felt) {
                            return Err(Error::SemaError(SemaError::TypeMismatch {
                                location: *location,
                                expected: vec![],
                                found: program.exprs[*num_bits].ty(),
                            }));
                        }
                        let num_bits = self.to_constant(num_bits_felt);
                        // Guard the materialized bit count: a huge (or
                        // negative-wrapped) length like -64 => p-64 previously
                        // aborted with `capacity overflow` in the VM's
                        // (0..length).collect() instead of diagnosing.
                        if num_bits > MAX_MATERIALIZED_ARRAY_ELEMENTS as u64 {
                            return Err(Error::ArrayTooLarge {
                                length: num_bits,
                                limit: MAX_MATERIALIZED_ARRAY_ELEMENTS as u64,
                                location: Some(*location),
                            });
                        }
                        self.charge_materialized(num_bits, Some(*location))?;

                        return Ok(CheckedValueRef::from_vec(type_id.clone(), self.context.split_bits(target, num_bits)));
                    }
                    CheckedIntrinsicExprNode::Emit {
                        event_data,
                        type_id,
                        location,
                    } => {
                        let event_data = self.interpret_expr(program, event_data.clone(), ctx)?;
                        self.context.emit_event(event_data.to_felts());
                        return Ok(CheckedValueRef::new_rc(CheckedValue::Type(type_id.clone())));
                    }
                    CheckedIntrinsicExprNode::GetCheckpointStats {
                        checkpoint_id,
                        type_id,
                        location,
                    } => {
                        let checkpoint_ty = program.exprs[*checkpoint_id].ty();
                        let checkpoint_id = self.interpret_expr(program, checkpoint_id.clone(), ctx)?;
                        let checkpoint_id_value = checkpoint_id
                            .to_felts()
                            .into_iter()
                            .next()
                            .ok_or(Error::SemaError(SemaError::TypeMismatch {
                                location: *location,
                                expected: vec![],
                                found: checkpoint_ty,
                            }))?;
                        let stats = self.context.get_checkpoint_stats(checkpoint_id_value);
                        return Ok(CheckedValueRef::from_vec(type_id.clone(), stats));
                    }
                    CheckedIntrinsicExprNode::GetRegisterUsersRoot {
                        checkpoint_id,
                        type_id,
                        location,
                    } => {
                        let checkpoint_id = self.interpret_expr(program, checkpoint_id.clone(), ctx)?;
                        let checkpoint_id_value = checkpoint_id.to_felt();
                        let root = self.context.get_register_users_root(checkpoint_id_value);
                        return Ok(CheckedValueRef::from_vec(type_id.clone(), root.to_vec()));
                    }
                    CheckedIntrinsicExprNode::GetGutasRoot {
                        checkpoint_id,
                        type_id,
                        location,
                    } => {
                        let checkpoint_id = self.interpret_expr(program, checkpoint_id.clone(), ctx)?;
                        let checkpoint_id_value = checkpoint_id.to_felt();
                        let root = self.context.get_gutas_root(checkpoint_id_value);
                        return Ok(CheckedValueRef::from_vec(type_id.clone(), root.to_vec()));
                    }
                    CheckedIntrinsicExprNode::GetCheckpointUserTreeRoot {
                        checkpoint_id,
                        type_id,
                        location,
                    } => {
                        let checkpoint_id = self.interpret_expr(program, checkpoint_id.clone(), ctx)?;
                        let checkpoint_id_value = checkpoint_id.to_felt();
                        let root = self.context.get_checkpoint_user_tree_root(checkpoint_id_value);
                        return Ok(CheckedValueRef::from_vec(type_id.clone(), root.to_vec()));
                    }
                    CheckedIntrinsicExprNode::GetCheckpointContractTreeRoot {
                        checkpoint_id,
                        type_id,
                        location,
                    } => {
                        let checkpoint_id = self.interpret_expr(program, checkpoint_id.clone(), ctx)?;
                        let checkpoint_id_value = checkpoint_id.to_felt();
                        let root = self.context.get_checkpoint_contract_tree_root(checkpoint_id_value);
                        return Ok(CheckedValueRef::from_vec(type_id.clone(), root.to_vec()));
                    }
                    CheckedIntrinsicExprNode::GetCheckpointDepositTreeRoot {
                        checkpoint_id,
                        type_id,
                        location,
                    } => {
                        let checkpoint_id = self.interpret_expr(program, checkpoint_id.clone(), ctx)?;
                        let checkpoint_id_value = checkpoint_id.to_felt();
                        let root = self.context.get_checkpoint_deposit_tree_root(checkpoint_id_value);
                        return Ok(CheckedValueRef::from_vec(type_id.clone(), root.to_vec()));
                    }
                    CheckedIntrinsicExprNode::GetCheckpointWithdrawalTreeRoot {
                        checkpoint_id,
                        type_id,
                        location,
                    } => {
                        let checkpoint_id = self.interpret_expr(program, checkpoint_id.clone(), ctx)?;
                        let checkpoint_id_value = checkpoint_id.to_felt();
                        let root = self.context.get_checkpoint_withdrawal_tree_root(checkpoint_id_value);
                        return Ok(CheckedValueRef::from_vec(type_id.clone(), root.to_vec()));
                    }
                    CheckedIntrinsicExprNode::GetCheckpointUserRegistrationTreeRoot {
                        checkpoint_id,
                        type_id,
                        location,
                    } => {
                        let checkpoint_id = self.interpret_expr(program, checkpoint_id.clone(), ctx)?;
                        let checkpoint_id_value = checkpoint_id.to_felt();
                        let root = self.context.get_checkpoint_user_registration_tree_root(checkpoint_id_value);
                        return Ok(CheckedValueRef::from_vec(type_id.clone(), root.to_vec()));
                    }
                    CheckedIntrinsicExprNode::GetDeployContractsRoot {
                        checkpoint_id,
                        type_id,
                        location,
                    } => {
                        let checkpoint_id = self.interpret_expr(program, checkpoint_id.clone(), ctx)?;
                        let checkpoint_id_value = checkpoint_id.to_felt();
                        let root = self.context.get_deploy_contracts_root(checkpoint_id_value);
                        return Ok(CheckedValueRef::from_vec(type_id.clone(), root.to_vec()));
                    }
                    CheckedIntrinsicExprNode::GetGutaFeesCollected {
                        checkpoint_id,
                        type_id,
                        location,
                    } => {
                        let checkpoint_id = self.interpret_expr(program, checkpoint_id.clone(), ctx)?;
                        let checkpoint_id_value = checkpoint_id.to_felt();
                        let fees = self.context.get_guta_fees_collected(checkpoint_id_value);
                        return Ok(CheckedValueRef::from_felt(fees));
                    }
                    CheckedIntrinsicExprNode::GetDaFeesCollected {
                        checkpoint_id,
                        type_id,
                        location,
                    } => {
                        let checkpoint_id = self.interpret_expr(program, checkpoint_id.clone(), ctx)?;
                        let checkpoint_id_value = checkpoint_id.to_felt();
                        let fees = self.context.get_da_fees_collected(checkpoint_id_value);
                        return Ok(CheckedValueRef::from_felt(fees));
                    }
                    CheckedIntrinsicExprNode::GetUserOpsProcessed {
                        checkpoint_id,
                        type_id,
                        location,
                    } => {
                        let checkpoint_id = self.interpret_expr(program, checkpoint_id.clone(), ctx)?;
                        let checkpoint_id_value = checkpoint_id.to_felt();
                        let ops = self.context.get_user_ops_processed(checkpoint_id_value);
                        return Ok(CheckedValueRef::from_felt(ops));
                    }
                    CheckedIntrinsicExprNode::GetTotalTransactions {
                        checkpoint_id,
                        type_id,
                        location,
                    } => {
                        let checkpoint_id = self.interpret_expr(program, checkpoint_id.clone(), ctx)?;
                        let checkpoint_id_value = checkpoint_id.to_felt();
                        let txns = self.context.get_total_transactions(checkpoint_id_value);
                        return Ok(CheckedValueRef::from_felt(txns));
                    }
                    CheckedIntrinsicExprNode::GetSlotsModified {
                        checkpoint_id,
                        type_id,
                        location,
                    } => {
                        let checkpoint_id = self.interpret_expr(program, checkpoint_id.clone(), ctx)?;
                        let checkpoint_id_value = checkpoint_id.to_felt();
                        let slots = self.context.get_slots_modified(checkpoint_id_value);
                        return Ok(CheckedValueRef::from_felt(slots));
                    }
                    CheckedIntrinsicExprNode::GetRegisterUsersCompleted {
                        checkpoint_id,
                        type_id,
                        location,
                    } => {
                        let checkpoint_id = self.interpret_expr(program, checkpoint_id.clone(), ctx)?;
                        let checkpoint_id_value = checkpoint_id.to_felt();
                        let completed = self.context.get_register_users_completed(checkpoint_id_value);
                        return Ok(CheckedValueRef::from_felt(completed));
                    }
                    CheckedIntrinsicExprNode::GetGutasCompleted {
                        checkpoint_id,
                        type_id,
                        location,
                    } => {
                        let checkpoint_id = self.interpret_expr(program, checkpoint_id.clone(), ctx)?;
                        let checkpoint_id_value = checkpoint_id.to_felt();
                        let completed = self.context.get_gutas_completed(checkpoint_id_value);
                        return Ok(CheckedValueRef::from_felt(completed));
                    }
                    CheckedIntrinsicExprNode::GetDeployContractsCompleted {
                        checkpoint_id,
                        type_id,
                        location,
                    } => {
                        let checkpoint_id = self.interpret_expr(program, checkpoint_id.clone(), ctx)?;
                        let checkpoint_id_value = checkpoint_id.to_felt();
                        let completed = self.context.get_deploy_contracts_completed(checkpoint_id_value);
                        return Ok(CheckedValueRef::from_felt(completed));
                    }
                }
            }),
            CheckedExprNode::Value(value_node) => Ok(CheckedValueRef::new_rc(self.interpret_value(program, &value_node, ctx)?)),
            CheckedExprNode::Binary(binary_node) => Ok(CheckedValueRef::new_rc(self.interpret_binary(program, binary_node, ctx)?)),
            CheckedExprNode::Unary(unary_node) => Ok(CheckedValueRef::new_rc(self.interpret_unary(program, unary_node, ctx)?)),
            CheckedExprNode::Call(call_node) => Ok(self.interpret_call(program, call_node, ctx)?.unwrap()),
            CheckedExprNode::MemberCall(checked_member_call_node) => Ok(self.interpret_member_call(program, checked_member_call_node, ctx)?.unwrap()),
            CheckedExprNode::Cast(cast_node) => Ok(CheckedValueRef::new_rc(self.interpret_cast(program, cast_node, ctx)?)),
            CheckedExprNode::IndexAccess(index_access_node) => Ok(self.interpret_index_access(program, index_access_node, ctx)?),
            CheckedExprNode::TupleAccess(tuple_access_node) => Ok(self.interpret_tuple_access(program, tuple_access_node, ctx)?),
            CheckedExprNode::MemberAccess(member_access_node) => Ok(self.interpret_member_access(program, member_access_node, ctx)?),
            CheckedExprNode::LambdaFunction(checked_lambda_function_node) => {
                Ok(CheckedValueRef::new_rc(CheckedValue::Type(checked_lambda_function_node.type_id)))
            }
            CheckedExprNode::BlockExpr(block_expr) => {
                ctx.symbols.enter_block(block_expr.scope_id);
                let res = self.interpret_block_expr(program, block_expr, ctx)?;
                ctx.symbols.exit_block();
                Ok(res)
            }
            CheckedExprNode::IfExpr(if_expr) => Ok(self.interpret_if_expr(program, if_expr, ctx)?),
            CheckedExprNode::Match(match_expr) => Ok(self.interpret_match(program, match_expr, ctx)?),
        }
    }
    #[instrument(level = "debug", skip_all)]
    pub fn interpret_expr(
        &mut self,
        program: &CheckedProgram<F>,
        expr_id: ExprId,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedValueRef<F>> {
        let node = &program[expr_id];
        self.__interpret_expr__(program, node, ctx)
    }
    #[instrument(level = "debug", skip_all)]
    fn interpret_member_access(
        &mut self,
        program: &CheckedProgram<F>,
        member_access_node: &CheckedMemberAccessNode,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedValueRef<F>> {
        // A MemberAccess whose type_id is a function is a method reference
        // (e.g. the `callee` of a MemberCall). Its target is the receiver,
        // which is evaluated separately by `interpret_member_call` when
        // building the argument list. Evaluating it here too would run every
        // receiver-side effect twice — for chained `mut self` methods this
        // corrupts the threaded state (e.g. `s.inc().inc().get()` returned 7
        // instead of 3). The receiver value is not needed to resolve the
        // method type, so skip target evaluation entirely in this case.
        if ctx.symbols[member_access_node.type_id].is_function() {
            return Ok(CheckedValueRef::new_rc(CheckedValue::Type(member_access_node.type_id)));
        }
        let s = self.interpret_expr(program, member_access_node.target, ctx)?;
        Ok(s.get_path(&mut self.context, &[IndexPath::Normal(member_access_node.field.id.into())])
            .unwrap())
    }

    #[instrument(level = "debug", skip_all)]
    fn interpret_index_access(
        &mut self,
        program: &CheckedProgram<F>,
        index_access_node: &CheckedIndexAccessNode,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedValueRef<F>> {
        let a = self.interpret_expr(program, index_access_node.target, ctx)?;
        let index = self.interpret_expr(program, index_access_node.index, ctx)?;
        let index_felt = index.to_felt();
        let constant_in_bounds = self.is_constant(index_felt) && matches!(&*a.borrow(), CheckedValue::Array(_, items) if self.context.get_constant_value(index_felt) < items.len() as u64);
        let index_felt = if self.in_logical_rhs && !constant_in_bounds {
            let gate = self.context.get_current_condition();
            self.context.op_select(gate, index_felt, F::from(0))
        } else {
            index_felt
        };

        // Bounds-check constant indices: the VM's `get_path` panics via
        // `assert!(index < arr.len())` on out-of-bounds constant access.
        if let CheckedValue::Array(_, arr) = &*a.borrow() {
            let length = arr.len();
            if length == 0 && !self.is_constant(index_felt) {
                return Err(Error::EmptyArrayIndex { location: Some(index_access_node.location) });
            }
            if self.is_constant(index_felt) {
                // Compare in u64 before the host cast. On wasm32, `as usize`
                // truncates 2^32 + k to k and would accept an out-of-range index.
                let index_value = self.context.get_constant_value(index_felt);
                let length_value = u64::try_from(length).expect("array length fits in u64");
                if index_value >= length_value {
                    return Err(Error::IndexOutOfBounds {
                        index: usize::try_from(index_value).unwrap_or(usize::MAX),
                        length,
                        location: Some(index_access_node.location),
                    });
                }
            }
        }

        return Ok(a.get_path(&mut self.context, &[IndexPath::Felt(index_felt)]).unwrap());
    }

    #[instrument(level = "debug", skip_all)]
    fn interpret_tuple_access(
        &mut self,
        program: &CheckedProgram<F>,
        tuple_access_node: &CheckedTupleAccessNode,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedValueRef<F>> {
        let t = self.interpret_expr(program, tuple_access_node.target, ctx)?;

        Ok(t.get_path(&mut self.context, &[IndexPath::Normal(tuple_access_node.index.into())])
            .unwrap())
    }

    #[instrument(level = "debug", skip_all)]
    fn interpret_cast(
        &mut self,
        program: &CheckedProgram<F>,
        cast_node: &CheckedCastNode,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedValue<F>> {
        let source = self.interpret_expr(program, cast_node.value, ctx)?;
        let guarded = self.current_branch_activity() != Some(true);
        let constant_in_range = guarded && match &*source.borrow() {
            CheckedValue::Felt(n) if self.is_constant(*n) => {
                let value = self.context.get_constant_value(*n);
                match cast_node.target_type {
                    BOOL_TYPE => value <= 1,
                    U32_TYPE => value <= u32::MAX as u64,
                    _ => true,
                }
            }
            CheckedValue::Uint(limbs, _) if limbs.iter().all(|n| self.is_constant(*n)) => {
                let limb = |i: usize| self.context.get_constant_value(limbs[i]);
                if cast_node.target_type == FELT_TYPE {
                    limbs[2..].iter().all(|n| self.context.get_constant_value(*n) == 0)
                        && (limb(1) < u32::MAX as u64 || limb(0) == 0)
                } else {
                    let width = cast_node.target_type.uint_width().map(|w| w.limb_count()).unwrap_or(1);
                    limbs[width..].iter().all(|n| self.context.get_constant_value(*n) == 0)
                        && (cast_node.target_type != BOOL_TYPE || limb(0) <= 1)
                }
            }
            _ => false,
        };
        let source = if guarded && !constant_in_range { self.guard_branch_operand(&source, 0) } else { source };
        let target_width = cast_node.target_type.uint_width();
        // Wide sources (u64+) have no single-felt scalar view, so every target
        // goes through the limb-aware path. The u32 lane keeps the scalar path
        // below so its bool/felt casts and range diagnostics are unchanged.
        if let CheckedValue::Uint(limbs, src_width) = &*source.borrow() {
            if *src_width != UintWidth::U32 {
                return Ok(match target_width {
                    // Same width: identity. Widening: the padded limbs are
                    // already zero. Narrowing: assert the discarded limbs zero.
                    Some(target) if target == *src_width => CheckedValue::Uint(limbs.clone(), *src_width),
                    Some(target) if target.limb_count() > src_width.limb_count() => CheckedValue::Uint(limbs.clone(), target),
                    Some(target) => dispatch_uint_width!(self, *src_width, uint_narrow(limbs, target)),
                    None if cast_node.target_type == FELT_TYPE => dispatch_uint_width!(self, *src_width, uint_to_felt(limbs)),
                    _ => {
                        let unwrap_const = |mut ty: TypeId| {
                            while let Type::Const(const_node) = &ctx.symbols[ty] {
                                ty = const_node.ty;
                            }
                            ty
                        };
                        let src_name = ctx.ident(ctx.symbols[unwrap_const(program[cast_node.value].ty())].name());
                        let target_name = ctx.ident(ctx.symbols[unwrap_const(cast_node.target_type)].name());
                        return Err(Error::SemaError(psy_sema::Error::InvalidCast {
                            location: cast_node.location,
                            expected: "a cast between Felt, bool, and the uint types".to_string(),
                            found: format!("{} as {}", src_name, target_name),
                        }));
                    }
                });
            }
        }
        let value = source.to_value();
        if let Some(width) = target_width {
            if width != UintWidth::U32 {
                match &*source.borrow() {
                    CheckedValue::Uint(limbs, UintWidth::U32) => {
                        let zero = self.context.op_const_u32(0);
                        let low = limbs[0].clone();
                        return Ok(CheckedValue::Uint(
                            std::array::from_fn(|i| if i == 0 { low.clone() } else { zero.clone() }),
                            width,
                        ));
                    }
                    CheckedValue::Bool(flag) => {
                        let zero = self.context.op_const_u32(0);
                        let low = self.context.op_cast_u32(flag.clone());
                        return Ok(CheckedValue::Uint(
                            std::array::from_fn(|i| if i == 0 { low.clone() } else { zero.clone() }),
                            width,
                        ));
                    }
                    _ => {}
                }
                return Ok(dispatch_uint_width!(self, width, uint_from_felt(&value)));
            }
        }

        if self.is_constant(value) {
            let const_value = self.context.get_constant_value(value);
            match cast_node.target_type {
                BOOL_TYPE => {
                    if const_value > 1 {
                        return Err(Error::SemaError(psy_sema::Error::InvalidCast {
                            location: cast_node.location,
                            expected: "cast to bool".to_string(),
                            found: format!("value {} > 1", const_value),
                        }));
                    }
                }
                FELT_TYPE => {}
                U32_TYPE => {
                    if const_value > 0xffffffffu64 {
                        return Err(Error::SemaError(psy_sema::Error::InvalidCast {
                            location: cast_node.location,
                            expected: "cast to u32".to_string(),
                            found: format!("value {} > 0xffffffffu64", const_value),
                        }));
                    }
                }
                _ => unimplemented!(),
            }
        }

        match cast_node.target_type {
            BOOL_TYPE => Ok(CheckedValue::Bool(self.context.op_cast_bool(value))),
            FELT_TYPE => Ok(CheckedValue::Felt(self.context.op_cast_felt(value))),
            U32_TYPE => Ok(CheckedValue::Uint(
                    std::array::from_fn(|i| if i == 0 { self.context.op_cast_u32(value.clone()) } else { self.context.op_const_u32(0) }),
                    UintWidth::U32,
                )),
            _ => unimplemented!(),
        }
    }

    #[instrument(level = "debug", skip_all)]
    fn interpret_call(
        &mut self,
        program: &CheckedProgram<F>,
        call_node: &CheckedCallNode,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<ControlState<CheckedValueRef<F>>> {
        let f = self.interpret_expr(program, call_node.callee, ctx)?;
        let mut parameters = Vec::new();
        for arg in call_node.args.iter() {
            parameters.push(self.interpret_expr(program, arg.clone(), ctx)?);
        }
        return self
            .interpret_function_with_self_out(program, f.type_id(), parameters, Some(call_node.location), ctx)
            .map(|(result, _)| result);
    }

    #[instrument(level = "debug", skip_all)]
    fn interpret_member_call(
        &mut self,
        program: &CheckedProgram<F>,
        call_node: &CheckedMemberCallNode,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<ControlState<CheckedValueRef<F>>> {
        let f = self.interpret_expr(program, call_node.callee, ctx)?;
        let callee_ty = f.type_id();
        let takes_mut_self = ctx.symbols[callee_ty]
            .parameters()
            .first()
            .is_some_and(|param| param.qualifier.is_mutable && ctx.ident(param.name.id).0 == "self");

        let mut receiver_place = None;
        let mut pre_arg_receiver = None;
        if takes_mut_self {
            let mut path = Vec::new();
            if let Some(var_id) = self.try_interpret_place_path(program, &program[call_node.receiver], &mut path, ctx)? {
                receiver_place = Some((var_id, path));
            } else {
                pre_arg_receiver = Some(self.interpret_expr(program, call_node.receiver, ctx)?);
            }
        } else {
            pre_arg_receiver = Some(self.interpret_expr(program, call_node.receiver, ctx)?);
        }

        let mut evaluated_args = Vec::with_capacity(call_node.args.len());
        for arg in call_node.args.iter() {
            evaluated_args.push(self.interpret_expr(program, arg.clone(), ctx)?);
        }

        let receiver_value = if let Some((var_id, path)) = &receiver_place {
            self.read_place_value(*var_id, path, call_node.location, ctx)?
        } else if let Some(value) = pre_arg_receiver {
            value
        } else {
            return Err(Error::AssertionFailure {
                message: "missing evaluated receiver in member call".to_string(),
                location: Some(call_node.location),
            });
        };

        let mut parameters = Vec::with_capacity(1 + evaluated_args.len());
        parameters.push(receiver_value);
        parameters.extend(evaluated_args);
        let (result, self_out) =
            self.interpret_function_with_self_out(program, callee_ty, parameters, Some(call_node.location), ctx)?;
        if let (Some((var_id, path)), Some(updated_self)) = (receiver_place, self_out) {
            if ctx.symbols[var_id].qualifier.is_mutable {
                let mut variable_value = ctx.symbols.get_value(var_id).ok_or_else(|| Error::AssertionFailure {
                    message: "resolved place variable missing during mut self writeback".to_string(),
                    location: Some(call_node.location),
                })?;
                let mut index_condition = vec![];
                variable_value.set_path(&mut self.context, &path, &mut index_condition, updated_self)?;
                ctx.symbols.set_value(var_id, variable_value)?;
            }
        }
        Ok(result)
    }

    #[instrument(level = "debug", skip_all)]
    fn interpret_path(
        &mut self,
        _program: &CheckedProgram<F>,
        path: &CheckedPathNode,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedValueRef<F>> {
        if let Some(var_id) = path.variable {
            return Ok(ctx.symbols.get_value(var_id).unwrap());
        } else if let Some(CheckedConstNode { value, .. }) = ctx.symbols[path.type_id].as_const() {
            return Ok(ctx.symbols.get_constant_value(value.clone()));
        } else {
            return Ok(CheckedValueRef::new_rc(CheckedValue::Type(path.type_id.clone())));
        }
    }

    #[instrument(level = "debug", skip_all)]
    pub fn interpret_assignment(&mut self, program: &CheckedProgram<F>, stmt_id: StmtId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<()> {
        let node = program[stmt_id].as_assignment().unwrap();
        let value = self.interpret_expr(program, node.value, ctx)?;
        let mut path: Vec<IndexPath<F>> = vec![];
        let mut index_condition = vec![];

        let var_id = self
            .try_interpret_place_path(program, &program[node.target], &mut path, ctx)?
            .ok_or_else(|| Error::AssertionFailure {
                message: "typechecked assignment target must be a place".to_string(),
                location: Some(node.location),
            })?;
        let old_value = self.read_place_value(var_id, &path, node.location, ctx)?;

        let new_value = self.interpret_assignment_value(program, &old_value, node.operator, value, ctx).map_err(|error| match error {
            Error::ArithmeticOverflow { location: None } => Error::ArithmeticOverflow { location: Some(node.location) },
            Error::DivisionByZero { location: None } => Error::DivisionByZero { location: Some(node.location) },
            other => other,
        })?;

        let mut variable_value = ctx.symbols.get_value(var_id).ok_or_else(|| Error::AssertionFailure {
            message: "resolved assignment target variable missing from symbol table".to_string(),
            location: Some(node.location),
        })?;
        variable_value.set_path(&mut self.context, &path, &mut index_condition, new_value)?;

        ctx.symbols.set_value(var_id, variable_value)?;

        Ok(())
    }

    fn array_len_at_path(value: &CheckedValueRef<F>, path: &[IndexPath<F>]) -> Option<usize> {
        if path.is_empty() {
            return match &*value.borrow() {
                CheckedValue::Array(_, arr) => Some(arr.len()),
                _ => None,
            };
        }
        let borrowed = value.borrow();
        match &*borrowed {
            CheckedValue::Struct(_, fields) => {
                let field_id = *path[0].as_normal()?;
                let key = Identifier::new(IdentId(field_id), Location::default());
                let inner = fields.get(&key)?;
                Self::array_len_at_path(inner, &path[1..])
            }
            CheckedValue::Tuple { elements, .. } => {
                let tuple_idx = *path[0].as_normal()?;
                let (_, inner) = elements.get(tuple_idx)?;
                Self::array_len_at_path(inner, &path[1..])
            }
            CheckedValue::Array(_, arr) => {
                let first = arr.first()?;
                Self::array_len_at_path(first, &path[1..])
            }
            _ => None,
        }
    }

    fn read_place_value(
        &mut self,
        var_id: VarId,
        path: &[IndexPath<F>],
        location: Location,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedValueRef<F>> {
        let variable_value = ctx.symbols.get_value(var_id).ok_or_else(|| Error::AssertionFailure {
            message: "resolved place variable missing from symbol table".to_string(),
            location: Some(location),
        })?;
        variable_value
            .get_path(&mut self.context, path)
            .ok_or_else(|| Error::AssertionFailure {
                message: "resolved place path missing in variable value".to_string(),
                location: Some(location),
            })
    }

    fn try_interpret_place_path(
        &mut self,
        program: &CheckedProgram<F>,
        expr_node: &CheckedExprNode<F>,
        path: &mut Vec<IndexPath<F>>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<Option<VarId>> {
        match expr_node {
            CheckedExprNode::Path(path_node) => {
                let Some(var_id) = path_node.variable else {
                    return Ok(None);
                };
                if ctx.symbols.get_value(var_id).is_none() {
                    return Ok(None);
                }
                Ok(Some(var_id))
            }
            CheckedExprNode::MemberAccess(member_access_node) => {
                let Some(inner_var_id) = self.try_interpret_place_path(program, &program[member_access_node.target], path, ctx)? else {
                    return Ok(None);
                };
                path.push(IndexPath::Normal(member_access_node.field.id.into()));
                Ok(Some(inner_var_id))
            }
            CheckedExprNode::TupleAccess(tuple_access_node) => {
                let Some(tuple_var_id) = self.try_interpret_place_path(program, &program[tuple_access_node.target], path, ctx)? else {
                    return Ok(None);
                };
                path.push(IndexPath::Normal(tuple_access_node.index));
                Ok(Some(tuple_var_id))
            }
            CheckedExprNode::IndexAccess(index_access_node) => {
                let Some(inner_var_id) = self.try_interpret_place_path(program, &program[index_access_node.target], path, ctx)? else {
                    return Ok(None);
                };
                let index_felt = self.interpret_expr(program, index_access_node.index, ctx)?.to_felt();
                let array_len = ctx
                    .symbols
                    .get_value(inner_var_id)
                    .and_then(|root| Self::array_len_at_path(&root, path));
                let is_constant_in_bounds = self.is_constant(index_felt)
                    && array_len.is_some_and(|length| self.context.get_constant_value(index_felt) < length as u64);
                let index_felt = if self.in_logical_rhs && !is_constant_in_bounds {
                    let gate = self.context.get_current_condition();
                    self.context.op_select(gate, index_felt, F::from(0))
                } else {
                    index_felt
                };
                if let Some(length) = array_len {
                    if length == 0 && !self.is_constant(index_felt.clone()) {
                        return Err(Error::EmptyArrayIndex { location: Some(index_access_node.location) });
                    }
                    if self.is_constant(index_felt.clone()) {
                        let index_value = self.context.get_constant_value(index_felt.clone());
                        let length_value = u64::try_from(length).unwrap_or(u64::MAX);
                        if index_value >= length_value {
                            return Err(Error::IndexOutOfBounds {
                                index: usize::try_from(index_value).unwrap_or(usize::MAX),
                                length,
                                location: Some(index_access_node.location),
                            });
                        }
                    }
                }
                path.push(IndexPath::Felt(index_felt));
                Ok(Some(inner_var_id))
            }
            _ => Ok(None),
        }
    }

    #[instrument(level = "debug", skip_all)]
    fn interpret_variable(&mut self, program: &CheckedProgram<F>, stmt_id: StmtId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<()> {
        let node = program[stmt_id].as_variable().unwrap();
        // Bind a copy so `let b = a` cannot alias `a`'s cells.
        let value = self.interpret_expr(program, node.value, ctx)?.clone();

        ctx.symbols.set_variable(node.scope_id, node.name.id, value)?;
        Ok(())
    }

    #[instrument(level = "debug", skip_all)]
    pub fn interpret_block_expr(
        &mut self,
        program: &CheckedProgram<F>,
        block_expr: &CheckedBlockExprNode,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedValueRef<F>> {
        for stmt_id in &block_expr.stmts {
            if let ControlState::Return(value) = self.interpret_statement(program, *stmt_id, ctx)? {
                return Ok(value);
            }
        }

        if let Some(return_expr) = block_expr.expr {
            return self.interpret_expr(program, return_expr.clone(), ctx);
        };

        Ok(CheckedValueRef::new_rc(CheckedValue::Type(VOID_TYPE)))
    }

    #[instrument(level = "debug", skip_all)]
    pub fn interpret_if_expr(
        &mut self,
        program: &CheckedProgram<F>,
        node: &CheckedIfExprNode,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedValueRef<F>> {
        let predicate = self.interpret_expr(program, node.if_branch.predicate, ctx)?.to_bool();

        self.context.start_if_block(predicate);

        let mut result = self.interpret_expr(program, node.if_branch.body, ctx)?;

        for condition in &node.elseif_branches {
            // The predicate is only reachable when every previous branch was
            // false: evaluate it under the `!prev` gate so its asserts are
            // not dropped with the previous branch's constant-false gate.
            self.context.start_else_block();

            let predicate = self.interpret_expr(program, condition.predicate, ctx)?.to_bool();

            self.context.start_else_if_block(predicate);

            let elseif_result = self.interpret_expr(program, condition.body, ctx)?;

            result = CheckedValueRef::<F>::select(&mut self.context, &elseif_result, &result, &|ctx: &mut C, n: &F, o: &F| {
                ctx.cset(o.clone(), n.clone())
            });
        }

        if let Some(else_branch) = &node.else_branch {
            self.context.start_else_block();

            let else_result = self.interpret_expr(program, else_branch.clone(), ctx)?;
            result = CheckedValueRef::<F>::select(&mut self.context, &else_result, &result, &|ctx: &mut C, n: &F, o: &F| {
                ctx.cset(o.clone(), n.clone())
            });
        }

        self.context.end_if_block();

        Ok(result)
    }

    #[instrument(level = "debug", skip_all)]
    pub fn interpret_match(
        &mut self,
        program: &CheckedProgram<F>,
        match_node: &CheckedMatchNode,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedValueRef<F>> {
        let scrutinee_value = self.interpret_expr(program, match_node.value, ctx)?;
        let scrutinee_type = scrutinee_value.type_id();
        let mut return_value = CheckedValueRef::new_rc(CheckedValue::Type(VOID_TYPE));
        let mut wildcard_case: Option<&CheckedMatchArm> = None;
        let mut match_cases = match_node.cases.iter();

        if let Some(first_arm) = match_cases.next() {
            if let Some(pattern_expr) = &first_arm.pattern {
                let matched = self.match_pattern(program, ctx, pattern_expr, &scrutinee_value)?;
                self.context.start_if_block(matched);
                //note: use the first arm return value to initialize the return value
                return_value = self.interpret_expr(program, first_arm.body, ctx)?;
            } else {
                if match_node.cases.len() == 1 {
                    return self.interpret_expr(program, first_arm.body, ctx);
                }
                wildcard_case = Some(first_arm);
            }
        }

        for arm in match_cases {
            if let Some(pattern_expr) = &arm.pattern {
                // Same gate discipline as else-if predicates: the arm
                // pattern is only reachable when no earlier arm matched.
                self.context.start_else_block();

                let matched = self.match_pattern(program, ctx, pattern_expr, &scrutinee_value)?;
                self.context.start_else_if_block(matched);
                let body_value = self.interpret_expr(program, arm.body, ctx)?;

                return_value = CheckedValueRef::<F>::select(&mut self.context, &body_value, &return_value, &|ctx: &mut C, n: &F, o: &F| {
                    ctx.cset(o.clone(), n.clone())
                });
            } else {
                if wildcard_case.is_some() {
                    return Err(Error::SemaError(SemaError::DuplicateWildcard { location: arm.location }));
                }
                wildcard_case = Some(arm);
            }
        }
        //Caution: Must have a "_" in the match
        if let Some(wildcard_arm) = wildcard_case {
            self.context.start_else_block();
            let body_value = self.interpret_expr(program, wildcard_arm.body, ctx)?;
            return_value = CheckedValueRef::<F>::select(&mut self.context, &body_value, &return_value, &|ctx: &mut C, n: &F, o: &F| {
                ctx.cset(o.clone(), n.clone())
            });
        } else {
            //Caution: in white list, no need to have a "_" in the match
            let white_list = vec![BOOL_TYPE];
            if !white_list.contains(&scrutinee_type) {
                return Err(Error::SemaError(SemaError::IncompleteMatch {
                    location: match_node.location,
                    message: "need a \"_\" for match".to_string(),
                }));
            }
        }

        self.context.end_if_block();

        Ok(return_value)
    }

    fn match_pattern(
        &mut self,
        program: &CheckedProgram<F>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
        pattern_expr: &ExprId,
        scrutinee_value: &CheckedValueRef<F>,
    ) -> Result<F> {
        let pattern_value = self.interpret_expr(program, *pattern_expr, ctx)?;
        let (scrutinee_borrow, pattern_borrow) = (scrutinee_value.borrow(), pattern_value.borrow());

        match (&*scrutinee_borrow, &*pattern_borrow) {
            (CheckedValue::Felt(l), CheckedValue::Felt(r)) | (CheckedValue::Bool(l), CheckedValue::Bool(r)) => Ok(self.context.op_eq(*l, *r)),
            (CheckedValue::Uint(l, width), CheckedValue::Uint(r, _)) => Ok(dispatch_uint_width!(self, *width, uint_eq(l, r))),
            _ => unreachable!("Unsupported match pattern between {:?} and {:?}", scrutinee_borrow, pattern_borrow),
        }
    }

    fn validate_decoded_value(&mut self, value: &CheckedValueRef<F>, location: Location) -> Result<()> {
        match &mut *value.borrow_mut() {
            CheckedValue::Bool(b) => {
                let condition = self.context.get_current_condition();
                let false_val = self.context.op_false();
                let guarded = self.context.op_select(condition, b.clone(), false_val);
                if self.is_constant(guarded) {
                    let const_value = self.context.get_constant_value(guarded);
                    if const_value > 1 {
                        return Err(Error::SemaError(psy_sema::Error::InvalidCast {
                            location,
                            expected: "canonical bool (0 or 1)".to_string(),
                            found: format!("value {} > 1", const_value),
                        }));
                    }
                }
                *b = self.context.op_cast_bool(guarded);
            }
            CheckedValue::Uint(limbs, width) => {
                dispatch_uint_width!(self, *width, uint_revalidate(&mut *limbs));
            }
            CheckedValue::Array(_, values) => {
                for element in values {
                    self.validate_decoded_value(element, location)?;
                }
            }
            CheckedValue::Struct(_, fields) => {
                for element in fields.values() {
                    self.validate_decoded_value(element, location)?;
                }
            }
            CheckedValue::Tuple { elements, .. } => {
                for (_, element) in elements {
                    self.validate_decoded_value(element, location)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn is_std_storage_module(scope_id: ScopeId, ctx: &TypeCheckerVisitorContext<F, C>) -> bool {
        let Some(module_id) = ctx.symbols.module_of_scope(scope_id) else {
            return false;
        };
        ctx.program.is_module_std(module_id) && ctx.ident(ctx.symbols[module_id].name.id).0 == "storage"
    }

    fn is_std_storage_struct(ty: TypeId, expected_names: &[&str], ctx: &TypeCheckerVisitorContext<F, C>) -> bool {
        let Type::Struct(s) = &ctx.symbols[ty] else {
            return false;
        };
        Self::is_std_storage_module(s.scope_id, ctx) && expected_names.contains(&ctx.ident(s.name.id).0.as_str())
    }

    fn is_storage_ref_write_method(name: &str) -> bool {
        matches!(
            name,
            "set"
                | "insert"
                | "insert_ns"
                | "set_ns"
                | "set_value"
                | "eq_assign"
                | "add_assign"
                | "sub_assign"
                | "mul_assign"
                | "div_assign"
                | "rem_assign"
                | "bitand_assign"
                | "bitor_assign"
                | "bitxor_assign"
                | "shl_assign"
                | "shr_assign"
        )
    }

    fn is_generated_ref_write_method(
        func: &CheckedFunctionNode,
        self_ty: TypeId,
        ctx: &TypeCheckerVisitorContext<F, C>,
    ) -> bool {
        let Type::Struct(self_struct) = &ctx.symbols[self_ty] else {
            return false;
        };
        let func_name = func.name.id;
        ctx.program.defs.iter().any(|def| {
            let (is_generated, ty, body) = match def {
                DefinitionNode::Impl(node) => (node.is_generated, &node.ty, &node.body),
                DefinitionNode::TraitImpl(node) => (node.is_generated, &node.ty, &node.body),
                _ => return false,
            };
            if !is_generated || !matches!(ty, UncheckedType::Basic(ident) if ident.id == self_struct.name.id) {
                return false;
            }
            body.iter().any(|&def_id| {
                matches!(
                    &ctx.program.defs[def_id],
                    DefinitionNode::Function(f) if f.name.id == func_name && f.location == func.location
                )
            })
        })
    }

    fn is_current_metadata_fields(
        &self,
        fields: &IndexMap<Identifier, CheckedValueRef<F>>,
        ctx: &TypeCheckerVisitorContext<F, C>,
    ) -> bool {
        let mut contract_id = None;
        let mut user_id = None;
        for (name, val) in fields {
            let felt = match &*val.borrow() {
                CheckedValue::Felt(f) => Some(*f),
                _ => None,
            };
            match ctx.ident(name.id).0.as_str() {
                "contract_id" => contract_id = felt,
                "user_id" => user_id = felt,
                _ => {}
            }
        }
        matches!(
            (contract_id, user_id),
            (Some(cid), Some(uid))
                if self.context.get_op_type(cid) == DPNOpType::GetContractId
                    && self.context.get_op_type(uid) == DPNOpType::GetUserId
        )
    }

    fn has_foreign_metadata(&self, value: &CheckedValueRef<F>, ctx: &TypeCheckerVisitorContext<F, C>) -> bool {
        match &*value.borrow() {
            CheckedValue::Struct(ty, fields) => {
                if Self::is_std_storage_struct(*ty, &["ContractMetadata"], ctx) {
                    return !self.is_current_metadata_fields(fields, ctx);
                }
                fields.values().any(|field| self.has_foreign_metadata(field, ctx))
            }
            CheckedValue::Array(_, elements) => elements.iter().any(|elem| self.has_foreign_metadata(elem, ctx)),
            CheckedValue::Tuple { elements, .. } => elements.iter().any(|(_, elem)| self.has_foreign_metadata(elem, ctx)),
            _ => false,
        }
    }

    fn validate_storage_ref_write(
        &self,
        func_type_id: TypeId,
        args: &[CheckedValueRef<F>],
        call_location: Option<Location>,
        ctx: &TypeCheckerVisitorContext<F, C>,
    ) -> Result<()> {
        let Some(self_val) = args.first() else {
            return Ok(());
        };
        let Some(func) = ctx.symbols[func_type_id].as_function() else {
            return Ok(());
        };
        let Some(first_param) = func.parameters.first() else {
            return Ok(());
        };
        if ctx.ident(first_param.name.id).0 != "self" {
            return Ok(());
        }
        let method_name = ctx.ident(func.name.id).0.as_str();
        if !Self::is_storage_ref_write_method(method_name) {
            return Ok(());
        }
        let self_ty = self_val.type_id();
        let is_std_ref_write = Self::is_std_storage_module(func.scope_id, ctx)
            && Self::is_std_storage_struct(self_ty, &["StorageRef", "ArrayRef", "MapRef", "NamespacedMapRef"], ctx);
        let is_checked_write = is_std_ref_write
            || (matches!(method_name, "set" | "eq_assign") && Self::is_generated_ref_write_method(func, self_ty, ctx));
        if !is_checked_write {
            return Ok(());
        }
        if self.has_foreign_metadata(self_val, ctx) {
            return Err(Error::ForeignStorageWrite {
                location: call_location.or(Some(func.location)),
            });
        }
        Ok(())
    }

    pub fn is_constant(&self, value: F) -> bool {
        let constant_types = [
            DPNOpType::Constant,
            DPNOpType::ConstantTrue,
            DPNOpType::ConstantFalse,
            DPNOpType::ConstantU32,
        ];

        constant_types.contains(&self.context.get_op_type(value))
    }

    /// Whether the interpreter is currently inside a branch that is statically
    /// known to execute. Under symbolic execution both arms of an `if` are
    /// interpreted, so this must be a *positive* proof: only a provably
    /// constant-true condition (including the enclosing condition stack)
    /// counts. A symbolic condition (e.g. `if a > b` on entry inputs) makes
    /// the arm witness-dependent — its assertions stay gated and satisfiable,
    /// so they must not be treated as compile time failures.
    fn current_branch_activity(&self) -> Option<bool> {
        let condition = self.context.get_current_condition();
        let op_type = self.context.get_op_type(condition.clone());
        match op_type {
            DPNOpType::ConstantTrue => Some(true),
            DPNOpType::ConstantFalse => Some(false),
            DPNOpType::Constant => Some(self.context.get_constant_value(condition) != 0),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        fs::File,
        io::{BufWriter, Write},
        time::{SystemTime, UNIX_EPOCH},
    };
    use serial_test::serial;

    use super::*;

    #[test]
    fn selected_contract_owns_compiled_artifact_layout() -> anyhow::Result<()> {
        let source = r#"
            #[contract]
            pub struct First { pub small: Felt, }
            #[contract]
            pub struct FirstRef { pub independent: Felt, }
            impl FirstRef {
                #[contract::view_method]
                pub fn independent_method() -> Felt { 3 }
            }
            impl First {
                #[contract::view_method]
                pub fn read_first() -> Felt { 1 }
            }
            #[contract]
            #[derive(Storage)]
            pub struct Second { pub large: [Felt; 128], }
            impl Second {
                #[contract::view_method]
                pub fn read_second() -> Felt { 2 }
            }
        "#;
        let entry = PathBuf::from("selected.psy");
        let files = [(entry.clone(), source.to_string())];
        let first = compile_loaded(&files, &entry, Some("First".into()))?;
        assert_eq!(first.abi.contract.methods.len(), 1);
        assert_eq!(first.abi.contract.methods[0].name, "read_first");
        for (name, methods) in [("Second", vec![]), ("SecondRef", vec!["read_second".into()])] {
            let mut graph = Graph::new();
            let dependency = PathBuf::from("dependency/src/lib.psy");
            graph.add_node(entry.clone());
            graph.add_edge(entry.clone(), dependency.clone());
            let mut result = interpret_virtual_files(
                Some(name.into()), methods, graph, vec![
                    (entry.clone(), Arc::from(source.to_string())),
                    (
                        dependency,
                        Arc::from(
                            "#[contract] pub struct Second { pub other: Felt, } impl Second { #[contract::view_method] pub fn foreign() -> Felt { 3 } }",
                        ),
                    ),
                ],
            )?;
            let artifact = contract_output_from_interpret(&mut result)?.to_compilation_artifact();
            let abi = artifact.abi.contract;
            assert_eq!(abi.name, "Second");
            assert_eq!(abi.state.len(), 1);
            assert_eq!(abi.state[0].name, "large");
            assert_eq!(abi.state[0].felt_size, 128);
            assert_eq!(abi.state_tree_height, 5);
            assert_eq!(artifact.state_tree_height, abi.state_tree_height);
            assert_eq!(artifact.circuit_definitions.len(), 1);
            assert_eq!(abi.methods.len(), 1);
            assert_eq!(abi.methods[0].name, "read_second");
            assert_eq!(abi.methods[0].name, artifact.circuit_definitions[0].name);
            assert_eq!(abi.methods[0].method_id, artifact.circuit_definitions[0].method_id);
        }
        assert!(compile_loaded(&files, &entry, None).unwrap_err().to_string().contains("ambiguous"));
        assert!(compile_loaded(&files, &entry, Some("Missing".into())).is_err());
        Ok(())
    }

    #[test]
    #[serial]
    fn test_crates_resolve() {
        let entry: PathBuf = "../tests/module_test/foo/src/main.psy".into();
        let dependency_entry: PathBuf = "../tests/module_test/bar/src/lib.psy".into();

        let mut crate_path_graph = Graph::new();
        crate_path_graph.add_node(entry.clone());
        crate_path_graph.add_edge(entry.clone(), dependency_entry);

        let result = super::interpret(Option::<String>::None, Vec::new(), crate_path_graph).unwrap();
        assert_eq!(result.compile_results.len(), 1);
        assert_eq!(result.compile_results[0].name, "main");
        println!("compile_result: {:?}", result.compile_results);
    }
    #[test]
    #[serial]
    fn test_format_file() {
        psy_common::setup_logging().ok();

        insta::glob!("../../tests", "*_test.psy", |path| {
            let entry: PathBuf = path.into();
            let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
            let (_typechecker, mut ctx) = interpreter.typecheck_single(entry.clone()).unwrap();

            let formatted_content = ctx.format_file(&entry).unwrap();

            let file = File::create(&entry).unwrap();
            let mut writer = BufWriter::new(file);
            writer.write_all(formatted_content.as_bytes()).unwrap();
            writer.flush().unwrap();

            let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
            assert!(interpreter.typecheck_single(entry.clone()).is_ok(), "{}", entry.display());
        });
    }

    #[test]
    #[serial]
    fn test_reject_nested_multiple_maps_in_contract_storage() {
        psy_common::setup_logging().ok();

        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("psy_nested_multi_map_{unique}.psy"));
        let source = r#"
#[derive(Storage)]
pub struct Inner {
    pub balances: Map<Hash, Hash, 8u32>,
}

#[contract]
#[derive(Storage)]
pub struct NestedMapContract {
    pub inner: Inner,
    pub allowances: Map<Hash, Hash, 8u32>,
}

fn main() {}
"#;
        fs::write(&path, source).unwrap();

        let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
        let err = match interpreter.typecheck_single(path.clone()) {
            Ok(_) => panic!("expected nested multiple maps to be rejected"),
            Err(err) => err,
        };
        let err_msg = format!("{err:#}");
        assert!(
            err_msg.contains("Map must be a direct top-level contract field"),
            "unexpected error: {err_msg}"
        );

        let _ = fs::remove_file(path);
    }

    #[test]
    #[serial]
    fn test_typecheck_storage_array_generates_read_at_and_write_at_impls() {
        psy_common::setup_logging().ok();

        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("psy_storage_array_{unique}.psy"));
        // Mirrors tests/array_ref_struct_index_test.psy: an array field on a
        // storage-derived contract drives StorageProcessor to synthesize the
        // StorageAt (read_at/write_at) impls during preprocessing.
        let source = r#"
#[derive(Storage)]
pub struct Person {
    pub age: Felt,
    pub score: Felt,
}

#[contract]
#[derive(Storage)]
pub struct C {
    pub people: [Person; 2],
}

fn main() {
    let c = CRef::new(ContractMetadata::current());
    c.people[0] = Person {
        age: 10,
        score: 80,
    };
    let p1: Person::RefType = c.people[0];
    p1.age += 1;
    assert_eq(c.people[0].age, 11, "people[0].age after +=");
    assert(p1 == Person {
        age: 11,
        score: 80,
    }, "RefType from index should support ==");
}
"#;
        fs::write(&path, source).unwrap();

        let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
        interpreter
            .typecheck_single(path.clone())
            .expect("storage array contracts must preprocess and typecheck");

        let _ = fs::remove_file(path);
    }

    #[test]
    #[serial]
    fn test_rejects_raw_intrinsic_outside_std() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("psy_raw_intrinsic_{unique}.psy"));
        let source = r#"
fn main() -> bool {
    __secp256k1_verify([0u32; 16], [0, 0, 0, 0], [0u32; 16])
}
"#;
        fs::write(&path, source).unwrap();

        let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
        let err = match interpreter.typecheck_single(path.clone()) {
            Ok(_) => panic!("expected raw intrinsic to be rejected"),
            Err(err) => err,
        };
        let err_msg = format!("{err:#}");
        assert!(
            err_msg.contains("RawIntrinsicOutsideStd")
                && err_msg.contains("__secp256k1_verify")
                && err_msg.contains("only available inside the std module tree"),
            "unexpected error: {err_msg}"
        );

        let _ = fs::remove_file(path);
    }
    #[test]
    #[serial]
    fn test_fake_inline_std_does_not_authorize_raw_intrinsics() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("psy_fake_std_intrinsic_{unique}.psy"));
        let source = r#"
mod std {
    pub mod prelude {}
    fn raw_inside_fake_std() -> bool {
        __secp256k1_verify([0u32; 16], [0, 0, 0, 0], [0u32; 16])
    }
}


fn main() {}
"#;
        fs::write(&path, source).unwrap();

        let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
        let err = match interpreter.typecheck_single(path.clone()) {
            Ok(_) => panic!("expected fake inline std raw intrinsic to be rejected"),
            Err(err) => err,
        };
        let err_msg = format!("{err:#}");
        assert!(
            err_msg.contains("RawIntrinsicOutsideStd")
                && err_msg.contains("__secp256k1_verify")
                && err_msg.contains("only available inside the std module tree"),
            "unexpected error: {err_msg}"
        );

        let _ = fs::remove_file(path);
    }

    #[test]
    #[serial]
    fn test_fake_inline_std_does_not_authorize_same_file_sibling() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("psy_fake_std_sibling_intrinsic_{unique}.psy"));
        let source = r#"
mod std {
    pub mod prelude {}
}

fn raw_in_same_file_sibling() -> bool {
    __secp256k1_verify([0u32; 16], [0, 0, 0, 0], [0u32; 16])
}

fn main() {}
"#;
        fs::write(&path, source).unwrap();

        let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
        let err = match interpreter.typecheck_single(path.clone()) {
            Ok(_) => panic!("expected same-file sibling raw intrinsic to be rejected"),
            Err(err) => err,
        };
        let err_msg = format!("{err:#}");
        assert!(
            err_msg.contains("RawIntrinsicOutsideStd")
                && err_msg.contains("__secp256k1_verify")
                && err_msg.contains("only available inside the std module tree"),
            "unexpected error: {err_msg}"
        );

        let _ = fs::remove_file(path);
    }

    #[test]
    #[serial]
    fn test_std_intrinsic_wrapper_typechecks() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("psy_intrinsic_wrapper_{unique}.psy"));
        let source = r#"
fn main() -> bool {
    secp256k1_verify([0u32; 16], [0, 0, 0, 0], [0u32; 16])
}
"#;
        fs::write(&path, source).unwrap();

        let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
        interpreter.typecheck_single(path.clone()).unwrap();

        let _ = fs::remove_file(path);
    }

    /// Every raw `__`-prefixed intrinsic family must be gated to the canonical
    /// std module tree, not just `__secp256k1_verify`. One representative call
    /// per family: ctx getters, IMT, storage, cross-contract invoke, emit, mem,
    /// bits, and the statement-level tree clear.
    #[test]
    #[serial]
    fn test_rejects_each_raw_intrinsic_family_outside_std() {
        // (name, call statement). Types are chosen so that if the gate were
        // missing, the program would fail for the intrinsic semantics rather
        // than the call being rejected outright.
        let cases = [
            ("__ctx_get_user_id", "let user: Felt = __ctx_get_user_id();"),
            ("__imt_get", "let v: Felt = __imt_get(0, 0, 0);"),
            ("__storage_read", "let v: Felt = __storage_read(0, 0, 0, 0);"),
            ("__storage_write", "__storage_write(0, 0);"),
            ("__invoke_sync", "let v: Felt = __invoke_sync::<Felt>(0, 0, 0);"),
            ("__invoke_deferred", "__invoke_deferred(0, 0, 0);"),
            ("__emit", "__emit([0, 0, 0, 0]);"),
            ("__mem_size_of", "let v: Felt = __mem_size_of::<Felt>();"),
            ("__mem_transmute", "let v: Felt = __mem_transmute::<Felt>(0);"),
            ("__sum_bits", "let v: Felt = __sum_bits([0, 0]);"),
            ("__split_bits", "let v: [Felt; 2] = __split_bits(0, 2);"),
            ("__ctx_clear_entire_tree", "__ctx_clear_entire_tree();"),
        ];

        for (index, (name, statement)) in cases.into_iter().enumerate() {
            let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
            let path = std::env::temp_dir().join(format!("psy_raw_family_{index}_{unique}.psy"));
            let source = format!("fn main() {{\n    {statement}\n}}\n");
            fs::write(&path, source).unwrap();

            let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
            let err = match interpreter.typecheck_single(path.clone()) {
                Ok(_) => panic!("expected `{name}` to be rejected outside std"),
                Err(err) => err,
            };
            let err_msg = format!("{err:#}");
            assert!(
                err_msg.contains("RawIntrinsicOutsideStd") && err_msg.contains(name),
                "unexpected error for `{name}`: {err_msg}"
            );

            let _ = fs::remove_file(path);
        }
    }

    /// The public builtins stay callable from user code: the hash family has
    /// no gate by design, and sum_bits/split_bits are std-wrapped public API.
    #[test]
    #[serial]
    fn test_public_builtin_intrinsics_remain_callable() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("psy_public_builtin_{unique}.psy"));
        let source = r#"
fn main() {
    let h = hash([1, 2, 3, 4]);
    let k = keccak256([1u32, 2u32]);
    let t = hash_two_to_one(h, h);
    let bits: [Felt; 4] = split_bits(15, 4);
    let total = sum_bits(bits);
    assert(bits[0] == 1, "bit0");
    assert(total == 15, "sum");
}
"#;
        fs::write(&path, source).unwrap();

        let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
        let (mut typechecker, mut ctx) = interpreter
            .typecheck_single(path.clone())
            .unwrap_or_else(|err| panic!("public builtins must stay callable: {err:#}"));
        let compile_results = interpreter
            .interpret(
                &mut typechecker,
                &mut ctx,
                None,
                vec!["main"],
                |context, (method_name, method_id, outputs)| {
                    PsyCompileResult::compile_exec(method_name, method_id, &context.store, context, &outputs)
                },
            )
            .unwrap_or_else(|err| panic!("public builtins must compile without panic: {err:#}"));
        assert_eq!(compile_results.len(), 1);

        let _ = fs::remove_file(path);
    }
    #[test]
    #[serial]
    fn test_derived_event_uses_std_default_method() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("psy_derived_event_{unique}.psy"));
        let source = r#"
#[derive(Event)]
struct Ping {
    value: Felt,
}

fn main() {
    let event = Ping { value: 7 };
    event.emit();
}
"#;
        fs::write(&path, source).unwrap();

        let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
        let (mut typechecker, mut ctx) = interpreter.typecheck_single(path.clone()).unwrap();
        let compile_results = interpreter
            .interpret(
                &mut typechecker,
                &mut ctx,
                None,
                vec!["main"],
                |context, (method_name, method_id, outputs)| {
                    PsyCompileResult::compile_exec(method_name, method_id, &context.store, context, &outputs)
                },
            )
            .unwrap();
        assert_eq!(compile_results.len(), 1);
        assert_eq!(compile_results[0].events.len(), 1, "derived Event::emit must compile one event record");

        let _ = fs::remove_file(path);
    }

    /// The index-access desugaring (`a[i]` on a non-array) reports a specific
    /// error for each reachable failure mode: a non-Felt index, and an
    /// `index` member that does not resolve to a matching method. The
    /// arity/parameter-mismatch arms are unreachable because `find_member`
    /// already filters candidates by the same predicate.
    /// Generic paths through constrained type variables resolve associated
    /// members, and a member that is not provided by the declared trait
    /// constraints is rejected with a TypeMismatch naming the implemented
    /// traits.
    #[test]
    #[serial]
    fn test_generic_type_variable_path_resolution() {
        let cases: [(&str, &str, bool, &str); 3] = [
            (
                "unconstrained_member_access",
                r#"
pub trait Value {
    pub fn value() -> Felt;
}

pub struct Two {}

impl Value for Two {
    pub fn value() -> Felt {
        return 2;
    }
}

fn unconstrained<T>(x: T) -> Felt {
    return <T as Value>::value();
}

fn main() -> Felt {
    return unconstrained(Two {});
}
"#,
                false,
                "Expected",
            ),
            (
                "constrained_associated_type_field",
                r#"
pub trait Produces {
    pub type Out;
    pub fn make() -> Self::Out;
}

pub struct Maker {}

impl Produces for Maker {
    pub type Out = Felt;
    pub fn make() -> Self::Out {
        return 7;
    }
}

struct Wrapper<T: Produces> {
    pub payload: T::Out,
}

fn main() -> Felt {
    let w = Wrapper::<Maker> { payload: 3 };
    return w.payload;
}
"#,
                true,
                "",
            ),
            (
                "constrained_static_method",
                r#"
pub trait Value {
    pub fn value() -> Felt;
}

pub struct Two {}

impl Value for Two {
    pub fn value() -> Felt {
        return 2;
    }
}

fn measured<T: Value>(x: T) -> Felt {
    return T::value();
}

fn main() -> Felt {
    return measured(Two {});
}
"#,
                true,
                "",
            ),
        ];

        for (index, (name, source, must_pass, expected_fragment)) in cases.into_iter().enumerate() {
            let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
            let path = std::env::temp_dir().join(format!("psy_generic_path_{index}_{unique}.psy"));
            fs::write(&path, source).unwrap();

            let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
            let result = interpreter.typecheck_single(path.clone());
            let err_msg = match (&result, must_pass) {
                (Ok(_), true) => String::new(),
                (Ok(_), false) => panic!("expected `{name}` to be rejected"),
                (Err(_), true) => panic!("expected `{name}` to typecheck: {:#}", result.err().unwrap()),
                (Err(err), false) => format!("{err:#}"),
            };
            assert!(err_msg.contains(expected_fragment), "unexpected error for `{name}`: {err_msg}");

            let _ = fs::remove_file(path);
        }
    }

    #[test]
    #[serial]
    fn test_index_access_sugar_error_arms() {
        let cases: [(&str, &str, bool, &str); 3] = [
            (
                "non_felt_index",
                r#"
fn main() {
    let a: [Felt; 2] = [1, 2];
    let v: Felt = a[true];
}
"#,
                false,
                "Expected pub Felt",
            ),
            (
                "unresolved_index_member",
                r#"
struct Wrapper {
    pub index: Felt,
}

fn main() {
    let w = Wrapper { index: 1 };
    let v: Felt = w[0];
}
"#,
                false,
                "Unresolved member index",
            ),
            (
                "index_method_success",
                r#"
struct Wrapper {
    pub pad: Felt,
}

impl Wrapper {
    pub fn index(self: Self, i: Felt) -> Felt {
        return self.pad + i;
    }
}

fn main() -> Felt {
    let w = Wrapper { pad: 1 };
    return w[0];
}
"#,
                true,
                "",
            ),
        ];

        for (index, (name, source, must_pass, expected_fragment)) in cases.into_iter().enumerate() {
            let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
            let path = std::env::temp_dir().join(format!("psy_index_sugar_{index}_{unique}.psy"));
            fs::write(&path, source).unwrap();

            let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
            let result = interpreter.typecheck_single(path.clone());
            let err_msg = match (&result, must_pass) {
                (Ok(_), true) => String::new(),
                (Ok(_), false) => panic!("expected `{name}` to be rejected by the index sugar"),
                (Err(_), true) => panic!("expected `{name}` to typecheck: {:#}", result.err().unwrap()),
                (Err(err), false) => format!("{err:#}"),
            };
            assert!(err_msg.contains(expected_fragment), "unexpected error for `{name}`: {err_msg}");

            let _ = fs::remove_file(path);
        }
    }

    /// The public intrinsics reject mismatched or non-const arguments where
    /// the typechecker enforces them: `hash_two_to_one` requires Hash
    /// operands, and `split_bits` requires a compile-time-const bit length.
    #[test]
    #[serial]
    fn test_public_intrinsic_type_mismatch_arms() {
        let cases = [
            (
                "hash_two_to_one_bad_first",
                r#"fn main() { let h = hash_two_to_one(true, [1, 2, 3, 4]); }"#,
            ),
            (
                "hash_two_to_one_bad_second",
                r#"fn main() { let h = hash_two_to_one([1, 2, 3, 4], true); }"#,
            ),
            ("split_bits_non_const_length", r#"fn main(x: Felt) { let v = split_bits(15, x); }"#),
        ];

        for (index, (name, source)) in cases.into_iter().enumerate() {
            let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
            let path = std::env::temp_dir().join(format!("psy_pub_intrinsic_ty_{index}_{unique}.psy"));
            fs::write(&path, source).unwrap();

            let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());
            let err = match interpreter.typecheck_single(path.clone()) {
                Ok(_) => panic!("expected `{name}` to fail typechecking"),
                Err(err) => err,
            };
            let err_msg = format!("{err:#}");
            assert!(
                err_msg.contains("TypeMismatch") || err_msg.contains("Expected"),
                "unexpected error for `{name}`: {err_msg}"
            );

            let _ = fs::remove_file(path);
        }
    }

    #[test]
    fn intern_assert_message_reuses_entries_and_handles_empty() {
        assert_eq!(intern_assert_message(None), "");
        assert_eq!(intern_assert_message(Some("")), "");
        let first = intern_assert_message(Some("reused assert message"));
        let second = intern_assert_message(Some("reused assert message"));
        assert_eq!(first, "reused assert message");
        assert!(std::ptr::eq(first, second));
    }
}

#[cfg(test)]
mod visibility_tests {
    include!("visibility_tests.rs");
}

#[cfg(test)]
mod generics_sema_tests {
    include!("generics_sema_tests.rs");
}

#[cfg(test)]
mod associated_types_sema_tests {
    include!("associated_types_sema_tests.rs");
}

#[cfg(test)]
mod const_eval_tests {
    include!("const_eval_tests.rs");
}

#[cfg(test)]
mod constraint_sema_tests {
    include!("constraint_sema_tests.rs");
}

#[cfg(test)]
mod qa_fix_tests {
    include!("qa_fix_tests.rs");
}

#[cfg(test)]
mod panic_fix_tests {
    include!("panic_fix_tests.rs");
}

#[cfg(test)]
mod visualizer_tests {
    include!("visualizer_tests.rs");
}

#[cfg(test)]
mod generic_instantiation_tests {
    include!("generic_instantiation_tests.rs");
}

#[cfg(test)]
mod std_override_tests {
    include!("std_override_tests.rs");
}

#[cfg(test)]
mod interp_exec_tests {
    include!("interp_exec_tests.rs");
}

#[cfg(test)]
mod intrinsic_exec_tests {
    include!("intrinsic_exec_tests.rs");
}

#[cfg(test)]
mod sema_edge_tests {
    include!("sema_edge_tests.rs");
}

#[cfg(test)]
pub(crate) mod exec_edge_tests {
    include!("exec_edge_tests.rs");
}

#[cfg(test)]
mod random_graph_diff_tests {
    include!("random_graph_diff_tests.rs");
}
