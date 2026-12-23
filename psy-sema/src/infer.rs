use std::collections::HashSet;

use indexmap::IndexMap;
use itertools::Itertools;
use psy_ast::{IdentId, Location};
use psy_vm::dpn::ops::context_trait::ContextFelt;

use crate::{
    rewriter::Rewriter, CheckedArrayNode, CheckedFunctionSignature, CheckedStructField, CheckedStructNode, Constraint, Error, Implementer, Result,
    Type, TypeChecker, TypeCheckerVisitorContext, TypeId,
};

#[derive(Debug)]
pub struct InferCtxt<F: Clone + From<u32> + ContextFelt, C> {
    contexts: Vec<Vec<IndexMap<TypeId, TypeId>>>,
    _marker: std::marker::PhantomData<(F, C)>,
}

impl<F: Clone + From<u32> + ContextFelt, C> InferCtxt<F, C> {
    pub fn new() -> Self {
        InferCtxt {
            contexts: vec![vec![IndexMap::new()]],
            _marker: std::marker::PhantomData,
        }
    }

    pub fn enter_context(&mut self) {
        self.contexts.push(vec![IndexMap::new()]);
    }

    pub fn exit_context(&mut self) {
        self.contexts.pop();
    }

    pub fn enter_scope(&mut self) {
        self.contexts.last_mut().unwrap().push(IndexMap::new());
    }

    pub fn exit_scope(&mut self) {
        self.contexts.last_mut().unwrap().pop();
    }

    pub fn has_equations(&self) -> bool {
        self.contexts.last().unwrap().iter().any(|x| !x.is_empty())
    }

    pub fn get_equations(&self) -> IndexMap<TypeId, TypeId> {
        self.contexts.last().unwrap().iter().cloned().flatten().collect()
    }

    pub fn probe(&self, type_id: TypeId) -> Option<TypeId> {
        self.contexts.last().unwrap().iter().rev().find_map(|x| x.get(&type_id)).cloned()
    }

    pub fn equate(&mut self, lhs_ty: TypeId, rhs_ty: TypeId) {
        self.contexts.last_mut().unwrap().last_mut().unwrap().insert(lhs_ty, rhs_ty);
    }

    pub fn top_scope_has_key(&self, pred: impl Fn(TypeId) -> bool) -> bool {
        self.contexts
            .last()
            .and_then(|scopes| scopes.last())
            .is_some_and(|scope| scope.keys().copied().any(pred))
    }
}

impl<F: Clone + From<u32> + ContextFelt, C> TypeChecker<F, C> {
    pub fn unify(&mut self, lhs_ty: TypeId, rhs_ty: TypeId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> bool {
        let Ok(lhs_ty) = self.substitute_all(lhs_ty, ctx) else {
            return false;
        };
        let Ok(rhs_ty) = self.substitute_all(rhs_ty, ctx) else {
            return false;
        };

        if lhs_ty == rhs_ty {
            return true;
        }

        match (&ctx.symbols[lhs_ty], &ctx.symbols[rhs_ty]) {
            (Type::Unknown, Type::Unknown) => false,
            (Type::Unknown, _) | (_, Type::Unknown) => true,
            (Type::TypeVariable(_), _) => {
                if self.occurs_in(lhs_ty, rhs_ty, ctx, &mut HashSet::new()) {
                    return false;
                }
                if self.satisfies_constraint(rhs_ty, lhs_ty, ctx) {
                    self.infcx.equate(lhs_ty, rhs_ty);
                    return true;
                }
                false
            }
            (_, Type::TypeVariable(_)) => {
                if self.occurs_in(rhs_ty, lhs_ty, ctx, &mut HashSet::new()) {
                    return false;
                }
                if self.satisfies_constraint(lhs_ty, rhs_ty, ctx) {
                    self.infcx.equate(rhs_ty, lhs_ty);
                    return true;
                }
                false
            }
            (Type::Struct(s1), Type::Struct(s2)) => {
                self.poly_of(lhs_ty, ctx) == self.poly_of(rhs_ty, ctx)
                    && s1.generic_parameters.len() == s2.generic_parameters.len()
                    && s1
                        .generic_parameters
                        .clone()
                        .into_iter()
                        .zip_eq(s2.generic_parameters.clone().into_iter())
                        .all(|(p1, p2)| self.unify(p1, p2, ctx))
            }
            (
                &Type::Array(CheckedArrayNode {
                    inner_ty: lhs_inner_ty,
                    size_ty: lhs_size_ty,
                    ..
                }),
                &Type::Array(CheckedArrayNode {
                    inner_ty: rhs_inner_ty,
                    size_ty: rhs_size_ty,
                    ..
                }),
            ) => self.unify(lhs_inner_ty, rhs_inner_ty, ctx) && self.unify(lhs_size_ty, rhs_size_ty, ctx),
            (Type::Tuple(t1), Type::Tuple(t2)) => {
                if t1.len() != t2.len() { return false; }
                for (lhs_ty, rhs_ty) in t1.clone().into_iter().zip_eq(t2.clone().into_iter()) {
                    if !self.unify(lhs_ty, rhs_ty, ctx) {
                        return false;
                    }
                }
                true
            }
            (Type::Trait(t1), Type::Trait(t2)) => {
                self.poly_of(lhs_ty, ctx) == self.poly_of(rhs_ty, ctx)
                    && t1.generic_parameters.len() == t2.generic_parameters.len()
                    && t1
                        .generic_parameters
                        .clone()
                        .into_iter()
                        .zip_eq(t2.generic_parameters.clone().into_iter())
                        .all(|(p1, p2)| self.unify(p1, p2, ctx))
            }

            (Type::Function(f), Type::FunctionSignature(sig)) | (Type::FunctionSignature(sig), Type::Function(f)) => &f.signature() == sig,
            (Type::LambdaFunction(f), Type::FunctionSignature(sig)) | (Type::FunctionSignature(sig), Type::LambdaFunction(f)) => {
                &f.signature() == sig
            }
            // Const types include both the underlying type and the evaluated
            // constant value. Comparing only `ty` would unify e.g. `2` and
            // `3` when they are used as array-length/generic parameters.
            (Type::Const(c), Type::Const(d)) => c.ty == d.ty && c.value == d.value,
            (Type::Const(c), _) => c.ty == rhs_ty,
            (_, Type::Const(c)) => c.ty == lhs_ty,
            _ => lhs_ty == rhs_ty,
        }
    }

    fn occurs_in(
        &self,
        needle: TypeId,
        haystack: TypeId,
        ctx: &TypeCheckerVisitorContext<F, C>,
        visiting: &mut HashSet<TypeId>,
    ) -> bool {
        if haystack == needle {
            return true;
        }
        if !visiting.insert(haystack) {
            return false;
        }
        let found = if let Some(bound) = self.infcx.probe(haystack) {
            self.occurs_in(needle, bound, ctx, visiting)
        } else {
            match &ctx.symbols[haystack] {
                Type::Array(array) => {
                    self.occurs_in(needle, array.inner_ty, ctx, visiting)
                        || self.occurs_in(needle, array.size_ty, ctx, visiting)
                }
                Type::Tuple(items) => items.iter().any(|&item| self.occurs_in(needle, item, ctx, visiting)),
                Type::Struct(s) => {
                    s.generic_parameters.iter().any(|&param| self.occurs_in(needle, param, ctx, visiting))
                        || s.fields.values().any(|field| self.occurs_in(needle, field.ty, ctx, visiting))
                }
                Type::Trait(t) => t.generic_parameters.iter().any(|&param| self.occurs_in(needle, param, ctx, visiting)),
                Type::Const(c) => self.occurs_in(needle, c.ty, ctx, visiting),
                Type::Function(f) => {
                    f.generic_parameters.iter().any(|&param| self.occurs_in(needle, param, ctx, visiting))
                        || f.parameters.iter().any(|param| self.occurs_in(needle, param.ty, ctx, visiting))
                        || self.occurs_in(needle, f.return_type, ctx, visiting)
                }
                Type::FunctionSignature(sig) => {
                    sig.parameters.iter().any(|&param| self.occurs_in(needle, param, ctx, visiting))
                        || self.occurs_in(needle, sig.return_type, ctx, visiting)
                }
                _ => false,
            }
        };
        visiting.remove(&haystack);
        found
    }

    pub fn substitute_all(&mut self, type_id: TypeId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<TypeId> {
        self.substitute_all_inner(type_id, &mut HashSet::new(), ctx)
    }

    fn substitute_all_inner(
        &mut self,
        type_id: TypeId,
        visiting: &mut HashSet<TypeId>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<TypeId> {
        if !self.infcx.has_equations() {
            return Ok(type_id);
        }

        let mut result = type_id;
        let mut seen = Vec::new();
        let outcome = loop {
            if !visiting.insert(result) {
                break Err(Error::UnsupportedRecursion {
                    location: Location::default(),
                    what: "recursive type variable substitution",
                });
            }
            seen.push(result);
            match self.substitute_type_inner(result, visiting, ctx) {
                Ok(next) if next == result => break Ok(result),
                Ok(next) => result = next,
                Err(err) => break Err(err),
            }
        };
        for ty in seen {
            visiting.remove(&ty);
        }
        outcome
    }

    pub fn substitute_type(&mut self, type_id: TypeId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<TypeId> {
        self.substitute_type_inner(type_id, &mut HashSet::new(), ctx)
    }

    fn substitute_type_inner(
        &mut self,
        type_id: TypeId,
        visiting: &mut HashSet<TypeId>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<TypeId> {
        if let Some(subst_type) = self.infcx.probe(type_id) {
            return Ok(subst_type);
        }

        match ctx.symbols[type_id].clone() {
            Type::TypeVariable(_) => Ok(type_id),

            Type::Array(array) => {
                let ty = Type::Array(CheckedArrayNode {
                    inner_ty: self.substitute_all_inner(array.inner_ty, visiting, ctx)?,
                    size_ty: self.substitute_all_inner(array.size_ty, visiting, ctx)?,
                    scope_id: array.scope_id,
                });
                let type_id = ctx.symbols.get_or_add_type(Some(ctx.symbols.primitive_scope_id()), ty.key(), ty)?;
                let poly_ty = ctx.symbols.get_type_id(Some(ctx.symbols.primitive_scope_id()), IdentId::TYPE_ARRAY).unwrap();
                self.register_instance(type_id, poly_ty, ctx)?;
                Ok(type_id)
            }

            Type::Tuple(tuple) => {
                let mut new_types = Vec::new();
                for ty in tuple {
                    new_types.push(self.substitute_all_inner(ty, visiting, ctx)?);
                }
                let ty = Type::Tuple(new_types);
                ctx.symbols.get_or_add_type(Some(ctx.symbols.primitive_scope_id()), ty.key(), ty)
            }

            Type::FunctionSignature(sig) => {
                let mut new_parameters = Vec::new();
                for parameter in sig.parameters {
                    new_parameters.push(self.substitute_all_inner(parameter, visiting, ctx)?);
                }
                let new_return_type = self.substitute_all_inner(sig.return_type, visiting, ctx)?;
                let ty = Type::FunctionSignature(CheckedFunctionSignature {
                    parameters: new_parameters,
                    return_type: new_return_type,
                });
                ctx.symbols.get_or_add_type(None, ty.key(), ty)
            }

            Type::Function(func) => {
                let generic_parameters = func
                    .generic_parameters
                    .iter()
                    .map(|x| self.substitute_all_inner(*x, visiting, ctx))
                    .collect::<Result<Vec<_>>>()?;

                let poly_ty = self.poly_of(type_id, ctx).unwrap();

                if let Some(instance) = self.find_instance(poly_ty, generic_parameters.clone(), ctx) {
                    return Ok(instance);
                }

                if !self.active_function_instantiations.insert(poly_ty) {
                    return Err(Error::UnsupportedRecursion {
                        location: func.location,
                        what: "generic function instantiation is recursive",
                    });
                }
                let instance = self.instantiate_function(poly_ty, generic_parameters, ctx);
                self.active_function_instantiations.remove(&poly_ty);
                let instance = instance?;
                Ok(self.program[instance].as_function().unwrap().type_id)
            }

            Type::Struct(struct_node) => {
                let mut new_fields = IndexMap::new();
                for (
                    field_name,
                    CheckedStructField {
                        ty: field_type,
                        attrs,
                        visibility,
                        comments,
                        location,
                    },
                ) in struct_node.fields
                {
                    let substituted_type = self.substitute_all_inner(field_type, visiting, ctx)?;
                    new_fields.insert(
                        field_name,
                        CheckedStructField {
                            ty: substituted_type,
                            attrs,
                            visibility,
                            comments,
                            location,
                        },
                    );
                }

                let mut new_generic_parameters = Vec::new();
                for generic_param in struct_node.generic_parameters {
                    new_generic_parameters.push(self.substitute_all_inner(generic_param, visiting, ctx)?);
                }

                let ty = Type::Struct(CheckedStructNode {
                    name: struct_node.name,
                    generic_parameters: new_generic_parameters,
                    fields: new_fields,
                    scope_id: struct_node.scope_id,
                    attrs: struct_node.attrs,
                    visibility: struct_node.visibility,
                    comments: struct_node.comments,
                    location: struct_node.location,
                    type_id: struct_node.type_id,
                });
                let scope_id = ctx.symbols[struct_node.scope_id].parent;
                let type_id = ctx.symbols.get_or_add_type(scope_id, ty.key(), ty)?;
                let poly_ty = ctx.symbols.get_type_id(scope_id, struct_node.name).unwrap();
                self.register_instance(type_id, poly_ty, ctx)?;
                Ok(type_id)
            }

            Type::Trait(trait_node) => {
                let generic_parameters = trait_node
                    .generic_parameters
                    .iter()
                    .map(|x| self.substitute_all_inner(*x, visiting, ctx))
                    .collect::<Result<Vec<_>>>()?;

                let poly_ty = self.poly_of(type_id, ctx).unwrap();

                if let Some(instance) = self.find_instance(poly_ty, generic_parameters.clone(), ctx) {
                    return Ok(instance);
                }

                let instance = self.instantiate_trait(poly_ty, generic_parameters, ctx)?;
                Ok(self.program[instance].as_trait().unwrap().type_id)
            }

            _ => Ok(type_id),
        }
    }
}

#[cfg(test)]
mod tests {
    use psy_ast::{ConstValue, Identifier, Location, ModuleNode, Program, Visibility};
    use psy_common::FileId;
    use psy_vm::dpn::ops::sym_felt::SymFeltRef;

    use super::*;
    use crate::{
        CheckedArrayNode, CheckedConstNode, CheckedExprNode, CheckedGenericParameter, CheckedProgram, Evaluator, FELT_TYPE, ScopeId, ScopeKind,
        TypeCheckerVisitorContext, U32_TYPE,
    };

    struct StubEvaluator;

    impl Evaluator<SymFeltRef, ()> for StubEvaluator {
        fn evaluate_expr(
            &mut self,
            _program: &CheckedProgram<SymFeltRef>,
            _expr: &CheckedExprNode<SymFeltRef>,
            _ctx: &mut TypeCheckerVisitorContext<SymFeltRef, ()>,
        ) -> anyhow::Result<crate::CheckedValueRef<SymFeltRef>> {
            unreachable!("not used in infer unit tests")
        }

        fn to_constant(&mut self, value: SymFeltRef) -> u64 {
            value.0 as u64
        }

        fn from_constant(&mut self, value: ConstValue) -> SymFeltRef {
            match value {
                ConstValue::Felt(n) => SymFeltRef(n as u128),
                ConstValue::U32(n) => SymFeltRef(n as u128),
                ConstValue::Bool(b) => SymFeltRef(u128::from(b)),
                _ => SymFeltRef(0),
            }
        }
    }

    fn setup_checker() -> (TypeChecker<SymFeltRef, ()>, TypeCheckerVisitorContext<SymFeltRef, ()>) {
        let mut program = Program::new();
        program.modules.add_node(ModuleNode {
            name: Identifier::new(IdentId(1), Location::default()),
            file_id: FileId(0),
            definitions: vec![],
            modules: vec![],
            inline_modules: vec![],
            visibility: Visibility::Public,
            comments: vec![],
            location: Location::default(),
        });
        let mut ctx = TypeCheckerVisitorContext::new(program);
        let modules: Vec<_> = ctx.program.modules.iter().cloned().collect();
        ctx.symbols.load_modules(modules.iter());
        ctx.symbols.enter_scope(ScopeId::root());
        let prim_scope = ScopeId::root();
        ctx.symbols.set_primitive_scope_id(prim_scope);
        for ty in &*crate::PRIMITIVE_TYPES {
            ctx.symbols.add_type(None, ty.key(), ty.clone()).unwrap();
        }
        let array_name = IdentId::TYPE_ARRAY;
        let array_poly_ty = ctx
            .symbols
            .create_type(Type::Array(CheckedArrayNode {
                inner_ty: FELT_TYPE,
                size_ty: FELT_TYPE,
                scope_id: prim_scope,
            }))
            .unwrap();
        ctx.symbols.add_type_id(Some(prim_scope), array_name, array_poly_ty).unwrap();
        let tc = TypeChecker::new(CheckedProgram::new(), Box::new(StubEvaluator));
        (tc, ctx)
    }

    fn add_type_var(ctx: &mut TypeCheckerVisitorContext<SymFeltRef, ()>, id: usize) -> TypeId {
        let scope = ctx.symbols.primitive_scope_id();
        ctx.symbols
            .add_type_variable(
                ScopeKind::Function,
                CheckedGenericParameter::new(IdentId(id), vec![], scope, Location::default()),
            )
            .unwrap()
    }

    fn add_array(ctx: &mut TypeCheckerVisitorContext<SymFeltRef, ()>, inner_ty: TypeId, size_ty: TypeId) -> TypeId {
        let scope = ctx.symbols.primitive_scope_id();
        let ty = Type::Array(CheckedArrayNode { inner_ty, size_ty, scope_id: scope });
        ctx.symbols.get_or_add_type(Some(scope), ty.key(), ty).unwrap()
    }

    fn add_tuple(ctx: &mut TypeCheckerVisitorContext<SymFeltRef, ()>, items: Vec<TypeId>) -> TypeId {
        let scope = ctx.symbols.primitive_scope_id();
        let ty = Type::Tuple(items);
        ctx.symbols.get_or_add_type(Some(scope), ty.key(), ty).unwrap()
    }

    #[test]
    fn equations_track_scopes_and_contexts() {
        let mut infcx: InferCtxt<SymFeltRef, ()> = InferCtxt::new();
        assert!(!infcx.has_equations(), "a fresh context has no equations");
        assert!(infcx.get_equations().is_empty());
        assert_eq!(infcx.probe(TypeId(0)), None, "nothing is bound yet");

        infcx.equate(TypeId(0), TypeId(1));
        assert!(infcx.has_equations());
        assert_eq!(infcx.get_equations().get(&TypeId(0)), Some(&TypeId(1)));
        assert_eq!(infcx.probe(TypeId(0)), Some(TypeId(1)), "innermost binding wins");
        assert_eq!(infcx.probe(TypeId(1)), None, "reverse direction stays unbound");

        // A nested scope shadows the outer binding; leaving the scope
        // restores it.
        infcx.enter_scope();
        infcx.equate(TypeId(0), TypeId(2));
        assert_eq!(infcx.probe(TypeId(0)), Some(TypeId(2)));
        infcx.exit_scope();
        assert_eq!(infcx.probe(TypeId(0)), Some(TypeId(1)));

        // A nested context hides every outer equation; leaving the context
        // brings them back.
        infcx.enter_context();
        assert!(!infcx.has_equations(), "a fresh context starts empty");
        assert_eq!(infcx.probe(TypeId(0)), None);
        infcx.equate(TypeId(0), TypeId(3));
        assert_eq!(infcx.probe(TypeId(0)), Some(TypeId(3)));
        infcx.exit_context();
        assert_eq!(infcx.probe(TypeId(0)), Some(TypeId(1)));
    }

    #[test]
    fn substitute_all_resolves_multi_hop_type_variable_chain() {
        let (mut tc, mut ctx) = setup_checker();
        let t0 = add_type_var(&mut ctx, 500);
        let t1 = add_type_var(&mut ctx, 501);
        let t2 = add_type_var(&mut ctx, 502);
        let arr_t0 = add_array(&mut ctx, t0, FELT_TYPE);
        let arr_felt = add_array(&mut ctx, FELT_TYPE, FELT_TYPE);

        tc.infcx.equate(t0, t1);
        tc.infcx.equate(t1, t2);
        tc.infcx.equate(t2, FELT_TYPE);

        assert_eq!(tc.substitute_all(t0, &mut ctx).unwrap(), FELT_TYPE);
        assert_eq!(tc.substitute_all(arr_t0, &mut ctx).unwrap(), arr_felt);
    }

    #[test]
    fn unify_rejects_recursive_type_variable_occurs_check() {
        let (mut tc, mut ctx) = setup_checker();
        let t0 = add_type_var(&mut ctx, 510);
        let t1 = add_type_var(&mut ctx, 511);
        let arr_t0 = add_array(&mut ctx, t0, FELT_TYPE);
        let tup_t1 = add_tuple(&mut ctx, vec![t1, FELT_TYPE]);

        assert!(!tc.unify(t0, arr_t0, &mut ctx));
        assert!(!tc.unify(arr_t0, t0, &mut ctx));
        assert_eq!(tc.infcx.probe(t0), None);

        tc.infcx.equate(t1, t0);
        assert!(!tc.unify(t0, tup_t1, &mut ctx));
        assert_eq!(tc.infcx.probe(t0), None);
    }

    #[test]
    fn inspect_primitive_scalar_rejects_unknown_and_does_not_mutate_type_vars() {
        let (tc, mut ctx) = setup_checker();
        assert_eq!(tc.inspect_primitive_scalar(crate::UNKOWN_TYPE, &ctx), None);
        assert_eq!(tc.inspect_primitive_scalar(FELT_TYPE, &ctx), Some(FELT_TYPE));
        assert_eq!(tc.inspect_primitive_scalar(crate::BOOL_TYPE, &ctx), Some(crate::BOOL_TYPE));
        assert_eq!(tc.inspect_primitive_scalar(crate::U64_TYPE, &ctx), Some(crate::U64_TYPE));

        let tv_unconstrained = add_type_var(&mut ctx, 520);
        assert_eq!(tc.inspect_primitive_scalar(tv_unconstrained, &ctx), None);
        assert!(!tc.infcx.has_equations());
        assert_eq!(tc.infcx.probe(tv_unconstrained), None);

        let scope = ctx.symbols.primitive_scope_id();
        let tv_u32 = ctx
            .symbols
            .add_type_variable(
                ScopeKind::Function,
                CheckedGenericParameter::new(IdentId(521), vec![crate::U32_TYPE], scope, Location::default()),
            )
            .unwrap();
        assert_eq!(tc.inspect_primitive_scalar(tv_u32, &ctx), Some(crate::U32_TYPE));
        assert!(!tc.infcx.has_equations());
    }

    #[test]
    fn substitute_all_rejects_cyclic_type_variable_bindings() {
        let (mut tc, mut ctx) = setup_checker();
        let t0 = add_type_var(&mut ctx, 520);
        let t1 = add_type_var(&mut ctx, 521);
        tc.infcx.equate(t0, t1);
        tc.infcx.equate(t1, t0);

        let err = tc.substitute_all(t0, &mut ctx).unwrap_err();
        assert!(matches!(err, Error::UnsupportedRecursion { .. }), "unexpected error: {err:?}");
    }

    #[test]
    fn unify_binds_type_variable_on_right_hand_side() {
        let (mut tc, mut ctx) = setup_checker();
        let t0 = add_type_var(&mut ctx, 530);
        let t1 = add_type_var(&mut ctx, 531);
        let t2 = add_type_var(&mut ctx, 532);

        assert!(tc.unify(FELT_TYPE, t0, &mut ctx));
        assert_eq!(tc.infcx.probe(t0), Some(FELT_TYPE));
        assert_eq!(tc.substitute_all(t0, &mut ctx).unwrap(), FELT_TYPE);
        assert!(tc.unify(FELT_TYPE, t0, &mut ctx));
        assert!(!tc.unify(U32_TYPE, t0, &mut ctx));
        assert!(!tc.unify(t0, U32_TYPE, &mut ctx));
        assert_eq!(tc.infcx.probe(t0), Some(FELT_TYPE));

        assert!(tc.unify(t1, t2, &mut ctx));
        assert!(tc.unify(U32_TYPE, t2, &mut ctx));
        assert_eq!(tc.infcx.probe(t2), Some(U32_TYPE));
        assert_eq!(tc.substitute_all(t1, &mut ctx).unwrap(), U32_TYPE);
        assert!(!tc.unify(FELT_TYPE, t1, &mut ctx));
    }

    #[test]
    fn unify_covers_unknown_tuples_arrays_and_const_values() {
        let (mut tc, mut ctx) = setup_checker();
        let unknown_a = ctx.symbols.create_type(Type::Unknown).unwrap();
        let unknown_b = ctx.symbols.create_type(Type::Unknown).unwrap();
        assert!(!tc.unify(unknown_a, unknown_b, &mut ctx));
        assert!(tc.unify(unknown_a, FELT_TYPE, &mut ctx));
        assert!(tc.unify(FELT_TYPE, unknown_a, &mut ctx));

        let t_elem = add_type_var(&mut ctx, 540);
        let t_size = add_type_var(&mut ctx, 541);
        let arr_var = add_array(&mut ctx, t_elem, t_size);
        let arr_felt = add_array(&mut ctx, FELT_TYPE, U32_TYPE);
        assert!(tc.unify(arr_felt, arr_var, &mut ctx));
        assert_eq!(tc.substitute_all(t_elem, &mut ctx).unwrap(), FELT_TYPE);
        assert_eq!(tc.substitute_all(t_size, &mut ctx).unwrap(), U32_TYPE);

        let tup_a = add_tuple(&mut ctx, vec![FELT_TYPE, U32_TYPE]);
        let tup_short = add_tuple(&mut ctx, vec![FELT_TYPE]);
        assert!(!tc.unify(tup_a, tup_short, &mut ctx));
        let t_tup = add_type_var(&mut ctx, 542);
        let tup_var = add_tuple(&mut ctx, vec![FELT_TYPE, t_tup]);
        assert!(tc.unify(tup_a, tup_var, &mut ctx));
        assert_eq!(tc.substitute_all(t_tup, &mut ctx).unwrap(), U32_TYPE);
        let tup_mismatch = add_tuple(&mut ctx, vec![FELT_TYPE, FELT_TYPE]);
        assert!(!tc.unify(tup_a, tup_mismatch, &mut ctx));

        let prim = ctx.symbols.primitive_scope_id();
        let c_two_a = ctx.symbols.create_type(Type::Const(CheckedConstNode { name: None, ty: FELT_TYPE, value: crate::ConstId(2), visibility: Visibility::Private, scope_id: prim })).unwrap();
        let c_two_b = ctx.symbols.create_type(Type::Const(CheckedConstNode { name: None, ty: FELT_TYPE, value: crate::ConstId(2), visibility: Visibility::Private, scope_id: prim })).unwrap();
        let c_three = ctx.symbols.create_type(Type::Const(CheckedConstNode { name: None, ty: FELT_TYPE, value: crate::ConstId(3), visibility: Visibility::Private, scope_id: prim })).unwrap();
        assert!(tc.unify(c_two_a, c_two_b, &mut ctx));
        assert!(!tc.unify(c_two_a, c_three, &mut ctx));
        assert!(tc.unify(c_two_a, FELT_TYPE, &mut ctx));
        assert!(tc.unify(FELT_TYPE, c_two_a, &mut ctx));
        assert!(!tc.unify(c_two_a, U32_TYPE, &mut ctx));
        assert!(!tc.unify(FELT_TYPE, U32_TYPE, &mut ctx));
    }
}
