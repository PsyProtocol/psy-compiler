use std::collections::HashMap;

use indexmap::{IndexMap, IndexSet};
use itertools::Itertools;
use psy_ast::{DefId, IdentId, Location, VisitorContext};
use psy_vm::dpn::ops::context_trait::ContextFelt;
use tracing::instrument;

use crate::{
    rewriter::Rewriter, AstVisualizer, CheckedFunctionNode, CheckedImplNode, CheckedTraitImplNode, Constraint, Error, Result, ScopeKind, TypeChecker,
    TypeCheckerVisitorContext, TypeId, TypeKey,
};

#[derive(Debug)]
pub struct ImplementerCtxt {
    // poly
    impl_ids: IndexMap<TypeId, IndexMap<Constraint, IndexSet<DefId>>>,
    // trait poly -> poly
    trait_impls: IndexMap<TypeId, IndexMap<Constraint, IndexSet<TypeId>>>,
    // trait impl def -> the trait generic args it was declared with
    // (`impl Conv<u32> for W` -> [u32]), so lookups can match a trait
    // instantiation to the exact impls that provide it.
    trait_impl_constraints: IndexMap<DefId, Constraint>,
    // poly -> instance
    instances: IndexMap<TypeId, IndexMap<Constraint, TypeId>>,
    // instance -> poly
    polys: IndexMap<TypeId, TypeId>,
    // impl def -> number of non-type-variable generic arguments on the
    // template it was instantiated from. An instance of
    // `MapRef<K, V, C>` stays at 1 (`C`) even after `V` is substituted,
    // so it cannot outrank the `MapRef<K, u64, C>` template (2).
    impl_template_specificity: HashMap<DefId, usize>,
}

impl ImplementerCtxt {
    pub fn new() -> Self {
        Self {
            impl_ids: IndexMap::new(),
            trait_impls: IndexMap::new(),
            trait_impl_constraints: IndexMap::new(),
            instances: IndexMap::new(),
            polys: IndexMap::new(),
            impl_template_specificity: HashMap::new(),
        }
    }

    pub(crate) fn inherit_specificity(&mut self, template: DefId, instance: DefId) {
        if let Some(&specificity) = self.impl_template_specificity.get(&template) {
            self.impl_template_specificity.insert(instance, specificity);
        }
    }
}

pub trait Implementer<F: Clone + From<u32> + ContextFelt, C> {
    fn register_impl(&mut self, impl_id: DefId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<()>;
    fn register_trait_impl(&mut self, impl_id: DefId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<()>;
    fn register_instance(&mut self, ty: TypeId, poly_ty: TypeId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<()>;
    fn register_poly(&mut self, ty: TypeId, poly_ty: TypeId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<()>;
    fn find_instance(&mut self, ty: TypeId, generic_parameters: Vec<TypeId>, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Option<TypeId>;
    fn find_member(
        &mut self,
        ty: TypeId,
        trait_ty: Option<TypeId>,
        location: Option<Location>,
        method: impl Into<IdentId>,
        expected_parameters: Option<&[TypeId]>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<TypeId> {
        self.find_member_by_signature(ty, trait_ty, location, method, expected_parameters, None, ctx)
    }
    fn find_member_by_signature(
        &mut self,
        ty: TypeId,
        trait_ty: Option<TypeId>,
        location: Option<Location>,
        method: impl Into<IdentId>,
        expected_parameters: Option<&[TypeId]>,
        expected_return: Option<TypeId>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<TypeId>;
    fn find_member_with_flags(
        &mut self,
        ty: TypeId,
        trait_ty: Option<TypeId>,
        location: Option<Location>,
        method: impl Into<IdentId>,
        expected_parameters: Option<&[TypeId]>,
        is_function: bool,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<TypeId>;
    fn find_associated_type(
        &mut self,
        ty: TypeId,
        trait_ty: Option<TypeId>,
        location: Option<Location>,
        method: impl Into<IdentId>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<TypeId>;
    fn get_impl_ids<R: Copy>(
        &self,
        ty: TypeId,
        f: impl Fn(&CheckedImplNode) -> Option<R>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Vec<(Constraint, DefId, R)>;
    fn get_trait_impl_ids<R: Copy>(
        &self,
        ty: TypeId,
        f: impl Fn(&CheckedTraitImplNode) -> Option<R>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Option<Vec<(Constraint, Vec<(Constraint, DefId, R)>)>>;
    fn implements_trait(
        &mut self,
        ty: TypeId,       // mono
        trait_ty: TypeId, // mono OR poly
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> bool;
    fn implemented_traits(
        &mut self,
        ty: TypeId, // mono
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Vec<(TypeId, Constraint)>;
    fn satisfies_constraint(&mut self, gen_ty: TypeId, constr_ty: TypeId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> bool;
    fn satisfies_constraints(&mut self, generics: Vec<TypeId>, constraint: &Constraint, ctx: &mut TypeCheckerVisitorContext<F, C>) -> bool;
    fn poly_of(&self, type_id: TypeId, ctx: &TypeCheckerVisitorContext<F, C>) -> Option<TypeId>;
    fn does_function_match_expected_signature(&mut self, function: &CheckedFunctionNode, ctx: &mut TypeCheckerVisitorContext<F, C>) -> bool;
}

impl<F: Clone + From<u32> + ContextFelt, C> TypeChecker<F, C> {
    /// Filter trait-impl candidates against the caller's requested trait.
    ///
    /// When no trait is specified, every impl of a trait providing `member`
    /// stays a candidate (ambiguity detection decides later). When the caller
    /// names a trait — including a *generic* instantiation like
    /// `<W as Conv<Felt>>::conv` — the impl's trait must be the same trait
    /// AND its generic arguments must unify with the requested ones, so
    /// `Conv<u32> for W` no longer answers a `Conv<Felt>` request.
    fn trait_impl_matches_requested(
        &mut self,
        requested_trait: Option<TypeId>,
        impl_trait_ty: TypeId,
        impl_trait_constraint: &Constraint,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> bool {
        let Some(requested) = requested_trait else {
            return true;
        };
        if self.poly_of(requested, ctx) != self.poly_of(impl_trait_ty, ctx) {
            return false;
        }
        // Same trait poly: compare generic arguments. The requested trait is
        // already instantiated (`Conv<Felt>`); the impl's args arrive as its
        // registered trait constraint (free type variables at registration).
        // Unify each requested arg against the impl's arg under a scratch
        // scope so no bindings leak.
        let requested_generics = ctx.symbols[requested].generic_parameters();
        if requested_generics.len() != impl_trait_constraint.constraints.len() {
            return false;
        }
        self.infcx.enter_scope();
        let ok = requested_generics
            .iter()
            .zip(impl_trait_constraint.constraints.iter())
            .all(|(&req, &imp)| self.unify(req, imp, ctx));
        self.infcx.exit_scope();
        ok
}

    pub(crate) fn trait_generics_equal(&mut self, lhs_trait_ty: TypeId, rhs_trait_ty: TypeId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> bool {
        if self.poly_of(lhs_trait_ty, ctx) != self.poly_of(rhs_trait_ty, ctx) {
            return false;
        }
        let lhs_generics = ctx.symbols[lhs_trait_ty].generic_parameters();
        let rhs_generics = ctx.symbols[rhs_trait_ty].generic_parameters();
        if lhs_generics.len() != rhs_generics.len() {
            return false;
        }
        self.infcx.enter_scope();
        let ok = lhs_generics.iter().zip(rhs_generics.iter()).all(|(&l, &r)| self.unify(l, r, ctx));
        self.infcx.exit_scope();
        ok
    }

    fn get_trait_member(&self, trait_type_id: TypeId, member: IdentId, ctx: &TypeCheckerVisitorContext<F, C>) -> Option<TypeId> {
        // Read instantiated trait method/associated-type entries first because instantiated traits
        // share the polymorphic trait's SymbolTable scope (`scope_id`), whose entries remain poly.
        if let Some(trait_node) = ctx.symbols[trait_type_id].as_trait() {
            if let Some(&method_id) = trait_node
                .body
                .iter()
                .find(|&&def_id| self.program[def_id].as_function().is_some_and(|f| f.name == member))
            {
                return Some(self.program[method_id].as_function().unwrap().type_id);
            }
            if let Some((_, assoc_ty)) = trait_node.associated_types.iter().find(|(name, _)| name.id == member) {
                return Some(assoc_ty.type_id);
            }
        }
        let trait_scope_id = ctx.symbols[trait_type_id].scope_id();
        ctx.symbols[trait_scope_id].types.get::<TypeKey>(&member.into()).copied()
    }

    fn type_contains(&mut self, container: TypeId, target: TypeId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> bool {
        fn inner<F: Clone + From<u32> + ContextFelt, C>(
            tc: &mut TypeChecker<F, C>,
            ty: TypeId,
            target: TypeId,
            visited: &mut IndexSet<TypeId>,
            ctx: &mut TypeCheckerVisitorContext<F, C>,
        ) -> bool {
            let ty = tc.substitute_all(ty, ctx).unwrap_or(ty);
            if ty == target {
                return true;
            }
            if !visited.insert(ty) {
                return false;
            }
            match ctx.symbols[ty].clone() {
                crate::Type::Array(arr) => {
                    inner(tc, arr.inner_ty, target, visited, ctx) || inner(tc, arr.size_ty, target, visited, ctx)
                }
                crate::Type::Struct(s) => s.generic_parameters.into_iter().any(|p| inner(tc, p, target, visited, ctx)),
                crate::Type::Enum(e) => e.generic_parameters.into_iter().any(|p| inner(tc, p, target, visited, ctx)),
                crate::Type::Trait(t) => t.generic_parameters.into_iter().any(|p| inner(tc, p, target, visited, ctx)),
                crate::Type::Tuple(elems) => elems.into_iter().any(|e| inner(tc, e, target, visited, ctx)),
                crate::Type::Const(c) => inner(tc, c.ty, target, visited, ctx),
                crate::Type::Function(f) => {
                    f.generic_parameters.into_iter().any(|p| inner(tc, p, target, visited, ctx))
                        || f.parameters.into_iter().any(|p| inner(tc, p.ty, target, visited, ctx))
                        || inner(tc, f.return_type, target, visited, ctx)
                }
                crate::Type::FunctionSignature(sig) => {
                    sig.parameters.into_iter().any(|p| inner(tc, p, target, visited, ctx))
                        || inner(tc, sig.return_type, target, visited, ctx)
                }
                _ => false,
            }
        }
        let target = self.substitute_all(target, ctx).unwrap_or(target);
        inner(self, container, target, &mut IndexSet::new(), ctx)
    }

    fn is_scope_in_current_chain(&self, target: crate::ScopeId, ctx: &TypeCheckerVisitorContext<F, C>) -> bool {
        let mut current = ctx.symbols.current_scope_id();
        while let Some(scope_id) = current {
            if scope_id == target {
                return true;
            }
            if ctx.symbols[scope_id].kind == ScopeKind::Module {
                break;
            }
            current = ctx.symbols[scope_id].parent;
        }
        false
    }

    fn get_trait_impl_ids_for_trait<R: Copy>(
        &self,
        ty: TypeId,
        trait_ty: Option<TypeId>,
        f: impl Fn(&CheckedTraitImplNode) -> Option<R>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Option<Vec<(Constraint, Vec<(Constraint, DefId, R)>)>> {
        let poly_ty = self.poly_of(ty, ctx).unwrap();
        let generic_parameters = ctx.symbols[ty].generic_parameters();
        let requested_poly_trait = trait_ty.and_then(|t| self.poly_of(t, ctx));

        let mut get_result = |impl_set: &IndexSet<DefId>| {
            let mut result = Vec::new();
            for &impl_id in impl_set {
                if let Some(impl_node) = self.program[impl_id].as_trait_impl() {
                    if let Some(function_idx) = f(impl_node) {
                        let trait_poly_ty = self.poly_of(impl_node.trait_ty, ctx).unwrap();
                        if let Some(req_poly) = requested_poly_trait {
                            if trait_poly_ty != req_poly {
                                continue;
                            }
                        } else if ctx
                            .symbols
                            .find(None, vec![ScopeKind::Module], |scope| {
                                scope.types.values().find(|type_id| type_id == &&trait_poly_ty).cloned()
                            })
                            .is_none()
                        {
                            continue;
                        }
                        if let Some(trait_map) = self.implementer.trait_impls.get(&trait_poly_ty) {
                            let declared = self.implementer.trait_impl_constraints.get(&impl_id);
                            for (trait_constraint, trait_impl_set) in trait_map.iter() {
                                if Some(trait_constraint) == declared && trait_impl_set.contains(&poly_ty) {
                                    result.push((trait_constraint.clone(), impl_id, function_idx));
                                }
                            }
                        }
                    }
                }
            }
            result
        };

        let mut results = Vec::new();
        let impl_map = self.implementer.impl_ids.get(&poly_ty)?;
        let constraint = Constraint::new(generic_parameters.clone());

        for (constraint, impl_set) in impl_map
            .get(&constraint)
            .map(|impl_set| (constraint.clone(), impl_set))
            .into_iter()
            .chain(
                impl_map
                    .iter()
                    .filter(|(c, _)| c != &&constraint)
                    .filter(|(c, _)| c.constraints.iter().any(|ty| ctx.symbols[*ty].is_type_variable()))
                    .map(|(c, impl_set)| (c.clone(), impl_set)),
            )
        {
            let result = get_result(impl_set);
            if !result.is_empty() {
                results.push((constraint.clone(), result));
            }
        }

        if !results.is_empty() {
            return Some(results);
        }

        None
    }
}

impl<F: Clone + From<u32> + ContextFelt, C> Implementer<F, C> for TypeChecker<F, C> {
    #[instrument(level = "debug", skip_all)]
    fn register_impl(&mut self, impl_id: DefId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<()> {
        let impl_node = self.program[impl_id].as_impl().unwrap();
        let constraint = Constraint::new(ctx.symbols[impl_node.ty].generic_parameters());
        let parameters = ctx.symbols[impl_node.ty].generic_parameters();
        let specificity = parameters.iter().filter(|ty| !ctx.symbols[**ty].is_type_variable()).count();

        let _ = self
            .implementer
            .impl_ids
            .entry(self.poly_of(impl_node.ty, ctx).unwrap())
            .or_insert_with(IndexMap::new)
            .entry(constraint)
            .or_insert_with(IndexSet::new)
            .insert(impl_id);
        self.implementer.impl_template_specificity.insert(impl_id, specificity);

        Ok(())
    }

    #[instrument(level = "debug", skip_all)]
    fn register_trait_impl(&mut self, impl_id: DefId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<()> {
        let trait_impl_node = self.program[impl_id].as_trait_impl().unwrap();
        let trait_constraint = Constraint::new(ctx.symbols[trait_impl_node.trait_ty].generic_parameters());
        let constraint = Constraint::new(ctx.symbols[trait_impl_node.ty].generic_parameters());

        let trait_poly_ty = self.poly_of(trait_impl_node.trait_ty, ctx).unwrap();
        let poly_ty = self.poly_of(trait_impl_node.ty, ctx).unwrap();

        self.implementer
            .trait_impls
            .entry(trait_poly_ty)
            .or_insert_with(IndexMap::new)
            .entry(trait_constraint.clone())
            .or_insert_with(IndexSet::new)
            .insert(poly_ty);

        self.implementer.trait_impl_constraints.insert(impl_id, trait_constraint);

        self.implementer
            .impl_ids
            .entry(poly_ty)
            .or_insert_with(IndexMap::new)
            .entry(constraint)
            .or_insert_with(IndexSet::new)
            .insert(impl_id);

        Ok(())
    }

    #[instrument(level = "debug", skip_all)]
    fn register_instance(&mut self, ty: TypeId, poly_ty: TypeId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<()> {
        let constraint = Constraint::new(ctx.symbols[ty].generic_parameters());

        self.implementer
            .instances
            .entry(poly_ty)
            .or_insert_with(IndexMap::new)
            .entry(constraint)
            .or_insert(ty);

        self.register_poly(ty, poly_ty, ctx)?;

        Ok(())
    }

    #[instrument(level = "debug", skip_all)]
    fn register_poly(&mut self, ty: TypeId, poly_ty: TypeId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<()> {
        self.implementer.polys.entry(ty).or_insert(poly_ty);
        Ok(())
    }

    fn find_instance(&mut self, ty: TypeId, generic_parameters: Vec<TypeId>, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Option<TypeId> {
        self.implementer
            .instances
            .get(&ty)
            .and_then(|instance_map| instance_map.get(&Constraint::new(generic_parameters.clone())))
            .cloned()
    }

    fn find_member_by_signature(
        &mut self,
        ty: TypeId, // mono OR poly
        trait_ty: Option<TypeId>,
        location: Option<Location>,
        member: impl Into<IdentId>,
        expected_parameters: Option<&[TypeId]>,
        expected_return: Option<TypeId>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<TypeId> {
        let ty = self.substitute_all(ty, ctx)?;
        let generic_parameters = ctx.symbols[ty].generic_parameters();
        let member = member.into();

        macro_rules! candidate_matches {
            ($candidate:expr) => {{
                if let Some(expected) = expected_parameters {
                    if let Some(signature) = ctx.symbols[$candidate].try_signature() {
                        if signature.parameters.len() != expected.len() {
                            false
                        } else {
                            self.infcx.enter_scope();
                            let ok = signature
                                .parameters
                                .iter()
                                .zip(expected.iter())
                                .all(|(parameter_ty, expected_ty)| self.unify(*parameter_ty, *expected_ty, ctx));
                            let ok = ok && expected_return.is_none_or(|ty| self.unify(signature.return_type, ty, ctx));
                            let rigid_var_bound = ok
                                && (trait_ty.is_some() || ctx.symbols[ty].is_type_variable())
                                && self.infcx.top_scope_has_key(|var| {
                                    ctx.symbols[var].is_type_variable()
                                        && self.is_scope_in_current_chain(ctx.symbols[var].scope_id(), ctx)
                                });
                            self.infcx.exit_scope();
                            ok && !rigid_var_bound
                        }
                    } else {
                        false
                    }
                } else {
                    // Plain member lookup is also used for associated types and
                    // constants (for example `T::RefType`). Only call sites that
                    // provide expected parameters require a callable candidate.
                    true
                }
            }};
        }

        if trait_ty.is_none() {
            for (constraint, impl_id, function_idx) in self.get_impl_ids(
                ty,
                |impl_node: &CheckedImplNode| {
                    impl_node
                        .body
                        .iter()
                        .position(|&function_id| self.program[function_id].as_function().unwrap().name == member)
                },
                ctx,
            ) {
                let impl_scope = self.program[impl_id].as_impl().unwrap().scope_id;
                if generic_parameters == constraint.constraints {
                    let function_id = self.program[impl_id].as_impl().unwrap().body[function_idx];
                    let candidate = self.program[function_id].as_function().unwrap().type_id;
                    if candidate_matches!(candidate) {
                        if !ctx.symbols[candidate].visibility().is_public() && !ctx.symbols.is_in_same_module(impl_scope) {
                            return Err(Error::MemberNotPublic {
                                location: location.unwrap_or_default(),
                                ty,
                                field: member,
                            });
                        }
                        return Ok(candidate);
                    }
                }

                if self.satisfies_constraints(generic_parameters.clone(), &constraint, ctx) {
                    let poly_function_id = self.program[impl_id].as_impl().unwrap().body[function_idx];
                    let poly_candidate = self.program[poly_function_id].as_function().unwrap().type_id;
                    if candidate_matches!(poly_candidate) {
                        if !ctx.symbols[poly_candidate].visibility().is_public() && !ctx.symbols.is_in_same_module(impl_scope) {
                            return Err(Error::MemberNotPublic {
                                location: location.unwrap_or_default(),
                                ty,
                                field: member,
                            });
                        }
                        let instance = self.instantiate_impl(impl_id, generic_parameters.clone(), ctx)?;
                        let function_id = self.program[instance].as_impl().unwrap().body[function_idx];
                        let candidate = self.program[function_id].as_function().unwrap().type_id;
                        if candidate_matches!(candidate) {
                            return Ok(candidate);
                        }
                    }
                }
            }
        }

        if let Some(results) = self.get_trait_impl_ids_for_trait(
            ty,
            trait_ty,
            |trait_impl_node: &CheckedTraitImplNode| {
                trait_impl_node
                    .body
                    .iter()
                    .position(|&function_id| self.program[function_id].as_function().unwrap().name == member)
            },
            ctx,
        ) {
            let mut exact_matches: Vec<(TypeId, TypeId, TypeId)> = Vec::new();
            for (constraint, result) in &results {
                for (trait_constraint, impl_id, function_idx) in result {
                    let (impl_trait_ty, function_id) = {
                        let impl_node = self.program[*impl_id].as_trait_impl().unwrap();
                        (impl_node.trait_ty, impl_node.body[*function_idx])
                    };
                    if !self.trait_impl_matches_requested(trait_ty, impl_trait_ty, trait_constraint, ctx) {
                        continue;
                    }

                    if generic_parameters == constraint.constraints {
                        let candidate = self.program[function_id].as_function().unwrap().type_id;
                        let provider = self.poly_of(impl_trait_ty, ctx).unwrap();
                        // Dedup by (trait poly, trait generic args): two impls
                        // of the same *generic* trait for one type (e.g.
                        // `Conv<u32> for W` and `Conv<Felt> for W`) are
                        // distinct providers, not duplicates.
                        let dup = exact_matches
                            .iter()
                            .any(|(_, matched_provider, matched_trait_ty)| *matched_provider == provider && self.trait_generics_equal(*matched_trait_ty, impl_trait_ty, ctx));
                        if candidate_matches!(candidate) && !dup {
                            exact_matches.push((candidate, provider, impl_trait_ty));
                        }
                    }
                }
            }

            if exact_matches.len() > 1 {
                return Err(Error::AmbiguousTraitMethod {
                    location: location.unwrap_or_default(),
                    method: member,
                    traits: exact_matches.iter().map(|(_, _, trait_ty)| *trait_ty).unique().collect(),
                });
            }
            if let Some((candidate, _, _)) = exact_matches.first() {
                return Ok(*candidate);
            }

            let mut generic_matches: Vec<(TypeId, TypeId, TypeId)> = Vec::new();
            for (constraint, result) in results {
                for (trait_constraint, impl_id, function_idx) in result {
                    let impl_trait_ty = self.program[impl_id].as_trait_impl().unwrap().trait_ty;
                    if !self.trait_impl_matches_requested(trait_ty, impl_trait_ty, &trait_constraint, ctx) {
                        continue;
                    }
                    let provider = self.poly_of(impl_trait_ty, ctx).unwrap();
                    let provider_already_matched = generic_matches
                        .iter()
                        .any(|(_, matched_provider, matched_trait_ty)| *matched_provider == provider && self.trait_generics_equal(*matched_trait_ty, impl_trait_ty, ctx));
                    if provider_already_matched {
                        continue;
                    }
                    if self.satisfies_constraints(generic_parameters.clone(), &constraint, ctx) {
                        let poly_function_id = self.program[impl_id].as_trait_impl().unwrap().body[function_idx];
                        let poly_candidate = self.program[poly_function_id].as_function().unwrap().type_id;
                        if !candidate_matches!(poly_candidate) {
                            continue;
                        }
                        let instance = self.instantiate_trait_impl(impl_id, trait_constraint.constraints.clone(), generic_parameters.clone(), ctx)?;
                        let function_id = self.program[instance].as_trait_impl().unwrap().body[function_idx];
                        let candidate = self.program[function_id].as_function().unwrap().type_id;
                        if candidate_matches!(candidate) {
                            generic_matches.push((candidate, provider, impl_trait_ty));
                        }
                    }

                    if generic_matches
                        .iter()
                        .any(|(_, matched_provider, matched_trait_ty)| *matched_provider == provider && self.trait_generics_equal(*matched_trait_ty, impl_trait_ty, ctx))
                    {
                        continue;
                    }

                    if ctx.symbols[ty].is_array() && constraint.constraints.iter().any(|c| ctx.symbols[*c].is_type_variable()) {
                        let poly_function_id = self.program[impl_id].as_trait_impl().unwrap().body[function_idx];
                        let poly_candidate = self.program[poly_function_id].as_function().unwrap().type_id;
                        if !candidate_matches!(poly_candidate) {
                            continue;
                        }
                        let mut inner_ty = ty;
                        let mut array_stack = vec![];
                        let mut instance = None;

                        loop {
                            if ctx.symbols[inner_ty].is_array() {
                                array_stack.push(ctx.symbols[inner_ty].generic_parameters());
                                inner_ty = ctx.symbols[inner_ty].as_array().unwrap().inner_ty;
                            } else {
                                break;
                            }
                        }

                        for array_generic_parameters in array_stack.iter().rev() {
                            instance = Some(self.instantiate_trait_impl(
                                impl_id,
                                trait_constraint.constraints.clone(),
                                array_generic_parameters.clone(),
                                ctx,
                            )?);
                        }

                        if let Some(instance) = instance {
                            let function_id = self.program[instance].as_trait_impl().unwrap().body[function_idx];
                            let candidate = self.program[function_id].as_function().unwrap().type_id;
                            if candidate_matches!(candidate) {
                                generic_matches.push((candidate, provider, impl_trait_ty));
                            }
                        }
                    }
                }
            }

            if generic_matches.len() > 1 {
                return Err(Error::AmbiguousTraitMethod {
                    location: location.unwrap_or_default(),
                    method: member,
                    traits: generic_matches.iter().map(|(_, _, trait_ty)| *trait_ty).unique().collect(),
                });
            }
            if let Some((candidate, _, _)) = generic_matches.first() {
                return Ok(*candidate);
            }
        }

        if let Some(constraints) = ctx.symbols[ty].as_type_variable().map(|x| x.constraints.clone()) {
            let mut constrained_matches = Vec::new();
            for trait_type_id in constraints.into_iter() {
                if trait_ty.is_some() {
                    let trait_constraint = Constraint::new(ctx.symbols[trait_type_id].generic_parameters());
                    if !self.trait_impl_matches_requested(trait_ty, trait_type_id, &trait_constraint, ctx) {
                        continue;
                    }
                }
                if let Some(method_type_id) = self.get_trait_member(trait_type_id, member, ctx) {
                    if candidate_matches!(method_type_id) {
                        if !constrained_matches.iter().any(|(matched, _)| *matched == method_type_id) {
                            constrained_matches.push((method_type_id, trait_type_id));
                        }
                    }
                }
            }
            if constrained_matches.len() > 1 {
                return Err(Error::AmbiguousTraitMethod {
                    location: location.unwrap_or_default(),
                    method: member,
                    traits: constrained_matches.iter().map(|(_, trait_ty)| *trait_ty).unique().collect(),
                });
            }
            if let Some((method_type_id, _)) = constrained_matches.first() {
                return Ok(*method_type_id);
            }
        } else {
            match self.find_associated_type(ty, trait_ty, location, member, ctx) {
                Ok(associated_type) => {
                    if candidate_matches!(associated_type) {
                        return Ok(associated_type);
                    }
                }
                Err(Error::UnresolvedMember { .. }) => {}
                Err(error) => return Err(error),
            }
        }

        Err(Error::UnresolvedMember {
            location: location.unwrap_or_default(),
            member_name: member,
        })
    }

    fn find_member_with_flags(
        &mut self,
        ty: TypeId,
        trait_ty: Option<TypeId>,
        location: Option<Location>,
        method: impl Into<IdentId>,
        expected_parameters: Option<&[TypeId]>,
        is_function: bool,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<TypeId> {
        let method = method.into();
        if is_function {
            return self.find_member(ty, trait_ty, location, method, expected_parameters, ctx);
        }

        match self.find_associated_type(ty, trait_ty, location, method, ctx) {
            Ok(associated_type) => return Ok(associated_type),
            Err(Error::UnresolvedMember { .. }) => {}
            Err(error) => return Err(error),
        }

        self.find_member(ty, trait_ty, location, method, expected_parameters, ctx)
    }

    fn find_associated_type(
        &mut self,
        ty: TypeId, // mono OR poly
        trait_ty: Option<TypeId>,
        location: Option<Location>,
        member: impl Into<IdentId>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<TypeId> {
        let ty = self.substitute_all(ty, ctx)?;
        let poly_ty = self.poly_of(ty, ctx).unwrap();
        let generic_parameters = ctx.symbols[ty].generic_parameters();
        let member = member.into();

        if trait_ty.is_none() {
            for (constraint, impl_id, name) in self.get_impl_ids(
                ty,
                |impl_node: &CheckedImplNode| {
                    impl_node
                        .associated_types
                        .iter()
                        .find(|(name, ty)| name.id == member)
                        .map(|(name, _)| name.clone())
                },
                ctx,
            ) {
                if generic_parameters == constraint.constraints {
                    return Ok(self.program[impl_id]
                        .as_impl()
                        .and_then(|x| x.associated_types.get(&name))
                        .unwrap()
                        .type_id);
                }

                if self.satisfies_constraints(generic_parameters.clone(), &constraint, ctx) {
                    let instance = self.instantiate_impl(impl_id, generic_parameters.clone(), ctx)?;
                    return Ok(self.program[instance]
                        .as_impl()
                        .and_then(|x| x.associated_types.get(&name))
                        .unwrap()
                        .type_id);
                }
            }
        }

        if let Some(results) = self.get_trait_impl_ids_for_trait(
            ty,
            trait_ty,
            |impl_node: &CheckedTraitImplNode| {
                impl_node
                    .associated_types
                    .iter()
                    .find(|(name, ty)| name.id == member)
                    .map(|(name, _)| name.clone())
            },
            ctx,
        ) {
            let requested_generics = trait_ty.map(|requested| ctx.symbols[requested].generic_parameters());
            let mut exact_matches: Vec<(TypeId, TypeId)> = Vec::new();
            for (constraint, result) in &results {
                for (trait_constraint, impl_id, name) in result {
                    let impl_trait_ty = self.program[*impl_id].as_trait_impl().unwrap().trait_ty;
                    if generic_parameters != constraint.constraints
                        || requested_generics.as_ref().is_some_and(|args| args != &trait_constraint.constraints)
                        || !self.trait_impl_matches_requested(trait_ty, impl_trait_ty, trait_constraint, ctx)
                    {
                        continue;
                    }
                    let duplicate = exact_matches.iter().any(|(_, matched_trait)| {
                        self.trait_generics_equal(*matched_trait, impl_trait_ty, ctx)
                    });
                    if !duplicate {
                        let associated_ty = self.program[*impl_id].as_trait_impl().unwrap().associated_types.get(name).unwrap().type_id;
                        exact_matches.push((associated_ty, impl_trait_ty));
                    }
                }
            }

            if exact_matches.len() > 1 {
                return Err(Error::AmbiguousAssociatedType {
                    location: location.unwrap_or_default(),
                    member,
                    traits: exact_matches.iter().map(|(_, trait_ty)| *trait_ty).unique().collect(),
                });
            }
            if let Some((associated_ty, _)) = exact_matches.first() {
                return Ok(*associated_ty);
            }

            let mut generic_matches: Vec<(TypeId, TypeId)> = Vec::new();
            for (constraint, result) in results {
                if !self.satisfies_constraints(generic_parameters.clone(), &constraint, ctx) {
                    continue;
                }
                for (trait_constraint, impl_id, name) in result {
                    let impl_trait_ty = self.program[impl_id].as_trait_impl().unwrap().trait_ty;
                    if !self.trait_impl_matches_requested(trait_ty, impl_trait_ty, &trait_constraint, ctx) {
                        continue;
                    }
                    let trait_args = if let Some(args) = &requested_generics {
                        // A variable may occur in both the receiver and the trait arguments.
                        // Check both in one scope before instantiating the candidate.
                        self.infcx.enter_scope();
                        let matches = generic_parameters.iter().zip(&constraint.constraints)
                            .all(|(&arg, &param)| self.unify(param, arg, ctx))
                            && args.iter().zip(&trait_constraint.constraints)
                                .all(|(&arg, &param)| self.unify(param, arg, ctx));
                        self.infcx.exit_scope();
                        if !matches {
                            continue;
                        }
                        args.clone()
                    } else {
                        trait_constraint.constraints
                    };
                    let instance = self.instantiate_trait_impl(impl_id, trait_args, generic_parameters.clone(), ctx)?;
                    let instantiated_trait = self.program[instance].as_trait_impl().unwrap().trait_ty;
                    if trait_ty.is_some_and(|requested| !self.trait_generics_equal(requested, instantiated_trait, ctx))
                        || generic_matches.iter().any(|(_, matched_trait)| {
                            self.trait_generics_equal(*matched_trait, instantiated_trait, ctx)
                        })
                    {
                        continue;
                    }
                    let associated_ty = self.program[instance].as_trait_impl().unwrap().associated_types.get(&name).unwrap().type_id;
                    generic_matches.push((associated_ty, instantiated_trait));
                }
            }

            if generic_matches.len() > 1 {
                return Err(Error::AmbiguousAssociatedType {
                    location: location.unwrap_or_default(),
                    member,
                    traits: generic_matches.iter().map(|(_, trait_ty)| *trait_ty).unique().collect(),
                });
            }
            if let Some((associated_ty, _)) = generic_matches.first() {
                return Ok(*associated_ty);
            }
        }

        return Err(Error::UnresolvedMember {
            location: location.unwrap_or_default(),
            member_name: member,
        });
    }

    fn implements_trait(
        &mut self,
        ty: TypeId,       // mono
        trait_ty: TypeId, // mono or poly
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> bool {
        let _trait_poly_ty = match self.poly_of(trait_ty, ctx) {
            Some(ty) => ty,
            None => return false,
        };

        for (trait_poly_ty, trait_constraint) in self.implemented_traits(ty, ctx) {
            if _trait_poly_ty == trait_poly_ty && self.satisfies_constraints(ctx.symbols[trait_ty].generic_parameters(), &trait_constraint, ctx) {
                return true;
            }
        }

        false
    }

    fn implemented_traits(&mut self, ty: TypeId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Vec<(TypeId, Constraint)> {
        let poly_ty = match self.poly_of(ty, ctx) {
            Some(ty) => ty,
            None => return vec![],
        };

        let find_constraints = |poly_ty: TypeId, ctx: &mut TypeCheckerVisitorContext<F, C>| -> Vec<(Constraint, TypeId, Constraint)> {
            let mut result = Vec::new();
            if let Some(impl_map) = self.implementer.impl_ids.get(&poly_ty) {
                for (constraint, impl_set) in impl_map.iter() {
                    for &impl_id in impl_set {
                        if let Some(impl_node) = self.program[impl_id].as_trait_impl() {
                            let trait_poly_ty = self.poly_of(impl_node.trait_ty, ctx).unwrap();
                            if let Some(trait_map) = self.implementer.trait_impls.get(&trait_poly_ty) {
                                for (trait_constraint, trait_impl_set) in trait_map.iter() {
                                    if trait_impl_set.contains(&poly_ty) {
                                        result.push((constraint.clone(), trait_poly_ty, trait_constraint.clone()));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            result
        };

        let mut results = vec![];
        for (constraint, trait_poly_ty, trait_constraint) in find_constraints(poly_ty, ctx) {
            if self.satisfies_constraints(ctx.symbols[ty].generic_parameters(), &constraint, ctx) {
                results.push((trait_poly_ty, trait_constraint))
            }
        }

        results
    }

    // rhs_ty will be substituted by lhs_ty if they are both type variables
    // so lhs_ty should be the stricter one
    fn satisfies_constraint(&mut self, lhs_ty: TypeId, rhs_ty: TypeId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> bool {
        let lhs_ty = self.substitute_all(lhs_ty, ctx).unwrap();
        let rhs_ty = self.substitute_all(rhs_ty, ctx).unwrap();

        if lhs_ty == rhs_ty {
            return true;
        }

        let is_lhs_var = ctx.symbols[lhs_ty].is_type_variable();
        let is_rhs_var = ctx.symbols[rhs_ty].is_type_variable();

        self.infcx.enter_scope();
        let satisfied = match (is_rhs_var, is_lhs_var) {
            (false, false) => self.unify(rhs_ty, lhs_ty, ctx),

            (true, false) => {
                // Reject cyclic occurrences (e.g. `T = StorageRef<T>`) before binding so
                // constraint checking cannot construct infinitely nested types.
                if self.type_contains(lhs_ty, rhs_ty, ctx) {
                    false
                } else {
                    // Assume `rhs_ty = lhs_ty` in this scratch scope so F-bounded
                    // constraints like `T: Add<T>` do not recurse infinitely.
                    self.infcx.equate(rhs_ty, lhs_ty);
                    let rhs_traits = ctx.symbols[rhs_ty].as_type_variable().unwrap().constraints.clone();
                    rhs_traits.is_empty()
                        || rhs_traits.iter().all(|&type_id| {
                            if ctx.symbols[type_id].is_trait() {
                                return self.implements_trait(lhs_ty, type_id, ctx);
                            }
                            self.unify(lhs_ty, type_id, ctx)
                        })
                }
            }

            (false, true) => {
                if self.type_contains(rhs_ty, lhs_ty, ctx) {
                    false
                } else {
                    self.infcx.equate(lhs_ty, rhs_ty);
                    let lhs_traits = ctx.symbols[lhs_ty].as_type_variable().unwrap().constraints.clone();
                    lhs_traits.is_empty()
                        || lhs_traits.iter().all(|&type_id| {
                            if ctx.symbols[type_id].is_trait() {
                                return self.implements_trait(rhs_ty, type_id, ctx);
                            }
                            self.unify(rhs_ty, type_id, ctx)
                        })
                }
            }

            (true, true) => {
                self.infcx.equate(rhs_ty, lhs_ty);
                let rhs_scope_id = ctx.symbols[rhs_ty].scope_id();
                let rhs_traits = ctx.symbols[rhs_ty].as_type_variable().unwrap().constraints.clone();
                let lhs_traits = ctx.symbols[lhs_ty].as_type_variable().unwrap().constraints.clone();
                rhs_traits.iter().all(|&r_trait| {
                    let r_poly = self.poly_of(r_trait, ctx);
                    let r_args: Vec<TypeId> = ctx.symbols[r_trait]
                        .generic_parameters()
                        .into_iter()
                        .map(|g| self.substitute_all(g, ctx).unwrap_or(g))
                        .collect();
                    lhs_traits.iter().any(|&l_trait| {
                        if self.poly_of(l_trait, ctx) != r_poly {
                            return false;
                        }
                        let l_args: Vec<TypeId> = ctx.symbols[l_trait]
                            .generic_parameters()
                            .into_iter()
                            .map(|g| self.substitute_all(g, ctx).unwrap_or(g))
                            .collect();
                        if l_args.len() != r_args.len() {
                            return false;
                        }
                        r_args.iter().zip(l_args.iter()).all(|(&ra, &la)| {
                            if ra == la {
                                true
                            } else if ctx.symbols[ra].is_type_variable() && ctx.symbols[ra].scope_id() == rhs_scope_id {
                                self.unify(ra, la, ctx)
                            } else {
                                self.unify(la, ra, ctx)
                            }
                        })
                    })
                })
            }
        };
        self.infcx.exit_scope();

        satisfied
    }

    fn satisfies_constraints(&mut self, generic_args: Vec<TypeId>, constraint: &Constraint, ctx: &mut TypeCheckerVisitorContext<F, C>) -> bool {
        if generic_args.len() != constraint.constraints.len() {
            return false;
        }

        let satisfied = constraint
            .constraints
            .iter()
            .zip(generic_args.iter())
            .all(|(constr_ty, gen_ty)| self.satisfies_constraint(*gen_ty, *constr_ty, ctx));

        satisfied
    }

    fn poly_of(&self, type_id: TypeId, ctx: &TypeCheckerVisitorContext<F, C>) -> Option<TypeId> {
        self.implementer.polys.get(&type_id).cloned().or(Some(type_id))
    }

    fn does_function_match_expected_signature(&mut self, function: &CheckedFunctionNode, ctx: &mut TypeCheckerVisitorContext<F, C>) -> bool {
        let Some(expected) = ctx.expected_signature() else {
            return true;
        };

        if expected.parameters.len() != function.parameters.len() {
            return false;
        }

        self.infcx.enter_scope();
        let matched = function
            .parameters
            .iter()
            .zip(expected.parameters.iter())
            .all(|(parameter, expected_ty)| self.unify(parameter.ty, *expected_ty, ctx)) && match expected.return_type {
                crate::ExpectedReturnType::Known(ty) => self.unify(function.return_type, ty, ctx),
                _ => true,
            };
        self.infcx.exit_scope();
        matched
    }

    fn get_impl_ids<R: Copy>(
        &self,
        ty: TypeId,
        f: impl Fn(&CheckedImplNode) -> Option<R>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Vec<(Constraint, DefId, R)> {
        let poly_ty = self.poly_of(ty, ctx).unwrap();
        let generic_parameters = ctx.symbols[ty].generic_parameters();
        let Some(impl_map) = self.implementer.impl_ids.get(&poly_ty) else { return Vec::new() };
        let requested = Constraint::new(generic_parameters.clone());
        let mut candidates = Vec::new();
        for (constraint, impl_set) in impl_map
            .get(&requested)
            .map(|impl_set| (requested.clone(), impl_set))
            .into_iter()
            .chain(
                impl_map
                    .iter()
                    .filter(|(c, _)| *c != &requested)
                    // Only fall back to polymorphic impls. Reusing an already
                    // instantiated concrete impl as a template can leak the
                    // previous concrete generic arguments into a new call site.
                    .filter(|(c, _)| c.constraints.iter().any(|ty| ctx.symbols[*ty].is_type_variable()))
                    .map(|(c, impl_set)| (c.clone(), impl_set)),
            )
        {
            let exact = constraint == requested;
            for &impl_id in impl_set {
                if let Some(impl_node) = self.program[impl_id].as_impl() {
                    if let Some(result) = f(impl_node) {
                        candidates.push((constraint.clone(), impl_id, result, exact));
                    }
                }
            }
        }
        // `impl_map` keeps registration order, which puts
        // `impl<K: ToHash, V: ToHash, C> MapRef<K, V, C>` ahead of
        // `impl<K: ToHash, C> MapRef<K, u64, C>`. Both match a u64 map
        // because u64 implements ToHash. Instantiating the generic impl for
        // `get` also registers it under the exact `[Hash, u64, C]`
        // constraint, which would otherwise outrank the specialized template.
        // Rank by the template's declared specificity first, then by an exact
        // constraint match. `sort_by` is stable, so ties keep registration order.
        let specificity = |impl_id: &DefId| self.implementer.impl_template_specificity.get(impl_id).copied().unwrap_or(0);
        candidates.sort_by(|(_, left_impl, _, left_exact), (_, right_impl, _, right_exact)| {
            specificity(right_impl).cmp(&specificity(left_impl)).then(right_exact.cmp(left_exact))
        });
        candidates.into_iter().map(|(constraint, impl_id, result, _)| (constraint, impl_id, result)).collect()
    }

    fn get_trait_impl_ids<R: Copy>(
        &self,
        ty: TypeId,
        f: impl Fn(&CheckedTraitImplNode) -> Option<R>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Option<Vec<(Constraint, Vec<(Constraint, DefId, R)>)>> {
        self.get_trait_impl_ids_for_trait(ty, None, f, ctx)
    }
}
