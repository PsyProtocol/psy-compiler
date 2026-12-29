use std::collections::HashMap;

use indexmap::IndexMap;
use itertools::Itertools;
use psy_ast::{BinaryOperator, DefId, ExprId, IdentId, NodeInfo, StmtId, VisitorContext};
use psy_vm::dpn::ops::context_trait::ContextFelt;
use tracing::instrument;

use crate::{
    ActiveTraitImplContext, CheckedBinaryNode, CheckedDefinitionNode, CheckedExprNode, CheckedIntrinsicExprNode, CheckedIntrinsicStmtNode,
    CheckedPathNode, CheckedReturnNode, CheckedStmtNode, CheckedValueNode, Error, ExpectedFunctionSignature, ExpectedReturnType, Implementer, Result,
    ScopeKind, Type, TypeChecker, TypeCheckerVisitorContext, TypeId, FELT_TYPE, U32_TYPE,
};

pub trait Rewriter<F: Clone + From<u32> + ContextFelt, C> {
    fn instantiate_impl(&mut self, impl_id: DefId, generic_parameters: Vec<TypeId>, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<DefId>;
    fn instantiate_trait_impl(
        &mut self,
        impl_id: DefId,
        trait_generic_parameters: Vec<TypeId>,
        generic_parameters: Vec<TypeId>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<DefId>;
    fn instantiate_trait(&mut self, type_id: TypeId, generic_parameters: Vec<TypeId>, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<DefId>;
    fn instantiate_function(&mut self, type_id: TypeId, generic_parameters: Vec<TypeId>, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<DefId>;
    fn instantiate_function_signature(
        &mut self,
        function_id: DefId,
        generic_parameters: Vec<TypeId>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<DefId>;
    fn instantiate_function_body(&mut self, function_id: DefId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<DefId>;
    fn rewrite_stmt(&mut self, stmt_id: StmtId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<StmtId>;
    fn rewrite_expr(&mut self, expr_id: ExprId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<ExprId>;
}

impl<F: Clone + From<u32> + ContextFelt, C> TypeChecker<F, C> {
    fn resolve_rewritten_type_path(
        &mut self,
        type_path: &mut CheckedPathNode,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<TypeId> {
        let path = type_path.origin_path.clone();
        let path_target = path.target.as_basic().ok_or(Error::InvalidPathSegment {
            location: path.target.location(),
            segment: format!("{:?}", path.target),
        })?;
        let mut root_type_id = self.substitute_all(
            type_path.root.ok_or(Error::InvalidPathSegment {
                location: type_path.location,
                segment: format!("{:?}", path),
            })?,
            ctx,
        )?;
        type_path.root = Some(root_type_id);

        let subst_trait_ty = type_path.trait_ty.map(|t| self.substitute_all(t, ctx)).transpose()?;
        type_path.trait_ty = subst_trait_ty;

        if path.segments.is_empty() {
            if let Some(trait_ty) = subst_trait_ty {
                for idx in (0..self.active_trait_impl_tys.len()).rev() {
                    let active_impl_ty = self.active_trait_impl_tys[idx].impl_ty;
                    let active_trait_ty = self.active_trait_impl_tys[idx].trait_ty;
                    let active_assoc = self.active_trait_impl_tys[idx].associated_types.get(&path_target.id).copied();
                    if active_impl_ty == root_type_id && self.trait_generics_equal(active_trait_ty, trait_ty, ctx) {
                        if let Some(assoc_ty) = active_assoc {
                            type_path.type_id = assoc_ty;
                            return Ok(assoc_ty);
                        }
                    }
                }
            }
        }

        for segment in path.segments.iter() {
            let segment = segment.basic_target().ok_or(Error::InvalidPathSegment {
                location: segment.location(),
                segment: format!("{:?}", segment),
            })?;
            root_type_id = self.find_member(root_type_id, None, Some(segment.location), segment, None, ctx)?;
        }

        let resolved = if path.segments.is_empty() && subst_trait_ty.is_some() {
            self.find_member_with_flags(
                root_type_id,
                subst_trait_ty,
                Some(type_path.location),
                path_target.id,
                None,
                false,
                ctx,
            )?
        } else {
            self.resolve_member_type(&path, root_type_id, path_target.id, ctx)?
        };
        type_path.type_id = resolved;
        Ok(resolved)
    }
}

impl<F: Clone + From<u32> + ContextFelt, C> Rewriter<F, C> for TypeChecker<F, C> {
    #[instrument(level = "debug", skip_all)]
    fn instantiate_impl(&mut self, impl_id: DefId, generic_parameters: Vec<TypeId>, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<DefId> {
        let mut checked_impl = self.program[impl_id].as_impl().cloned().unwrap();
        ctx.symbols.start_scope(ScopeKind::Impl);
        self.infcx.enter_context();

        for (generic_parameter, generic_arg) in ctx.symbols[checked_impl.ty]
            .generic_parameters()
            .iter()
            .zip_eq(generic_parameters.into_iter())
        {
            if !self.unify(generic_parameter.clone(), generic_arg, ctx) {
                return Err(Error::TypeMismatch {
                    location: checked_impl.location,
                    expected: vec![generic_parameter.clone()],
                    found: generic_arg,
                });
            }
            ctx.symbols.add_type_id(None, ctx.symbols[*generic_parameter].name(), generic_arg)?;
        }

        checked_impl.ty = self.substitute_all(checked_impl.ty, ctx)?;
        ctx.symbols.add_type_id(None, IdentId::TYPE_SELF, checked_impl.ty)?;

        for (_name, associated_type) in &mut checked_impl.associated_types {
            associated_type.type_id = if let Some((ref mut root, target)) = associated_type.root.zip(associated_type.target) {
                *root = self.substitute_all(*root, ctx)?;
                self.find_associated_type(*root, None, Some(associated_type.location), target, ctx)?
            } else {
                self.substitute_all(associated_type.type_id, ctx)?
            };
        }

        for method in &mut checked_impl.body {
            *method = self.instantiate_function_signature(*method, vec![], ctx)?;
        }

        let template_id = impl_id;
        let impl_id = self.program.defs.alloc_item(CheckedDefinitionNode::Impl(checked_impl.clone()));
        self.register_impl(impl_id, ctx)?;
        self.implementer.inherit_specificity(template_id, impl_id);

        for method in &checked_impl.body {
            self.instantiate_function_body(*method, ctx)?;
        }

        self.infcx.exit_context();
        ctx.symbols.end_scope();
        Ok(impl_id)
    }

    #[instrument(level = "debug", skip_all)]
    fn instantiate_trait_impl(
        &mut self,
        impl_id: DefId,
        trait_generic_parameters: Vec<TypeId>,
        generic_parameters: Vec<TypeId>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<DefId> {
        let mut checked_impl = self.program[impl_id].as_trait_impl().cloned().unwrap();
        ctx.symbols.start_scope(ScopeKind::Impl);
        self.infcx.enter_context();

        for (generic_parameter, generic_arg) in ctx.symbols[checked_impl.ty]
            .generic_parameters()
            .iter()
            .zip_eq(generic_parameters.into_iter())
        {
            if !self.unify(generic_parameter.clone(), generic_arg, ctx) {
                return Err(Error::TypeMismatch {
                    location: checked_impl.location,
                    expected: vec![generic_parameter.clone()],
                    found: generic_arg,
                });
            }
            ctx.symbols.add_type_id(None, ctx.symbols[*generic_parameter].name(), generic_arg)?;
        }

        for (generic_parameter, generic_arg) in ctx.symbols[checked_impl.trait_ty]
            .generic_parameters()
            .iter()
            .zip_eq(trait_generic_parameters.into_iter())
        {
            if !self.unify(generic_parameter.clone(), generic_arg, ctx) {
                return Err(Error::TypeMismatch {
                    location: checked_impl.location,
                    expected: vec![generic_parameter.clone()],
                    found: generic_arg,
                });
            }
        }

        checked_impl.ty = self.substitute_all(checked_impl.ty, ctx)?;
        ctx.symbols.add_type_id(None, IdentId::TYPE_SELF, checked_impl.ty)?;

        for (name, associated_type) in &mut checked_impl.associated_types {
            let type_id = if let Some((ref mut root, target)) = associated_type.root.zip(associated_type.target) {
                *root = self.substitute_all(*root, ctx)?;
                self.find_associated_type(*root, None, Some(associated_type.location), target, ctx)?
            } else {
                self.substitute_all(associated_type.type_id, ctx)?
            };

            let generic_associated_type = ctx.symbols[checked_impl.trait_ty]
                .as_trait()
                .unwrap()
                .associated_types
                .get(name)
                .unwrap()
                .type_id;

            if !self.unify(generic_associated_type, type_id, ctx) {
                return Err(Error::TypeMismatch {
                    location: associated_type.location,
                    expected: vec![associated_type.type_id],
                    found: type_id,
                });
            }

            associated_type.type_id = type_id;
        }

        checked_impl.trait_ty = self.substitute_all(checked_impl.trait_ty, ctx)?;
        let active_assoc_types: IndexMap<IdentId, TypeId> = checked_impl
            .associated_types
            .iter()
            .map(|(ident, val)| (ident.id, val.type_id))
            .collect();
        self.active_trait_impl_tys.push(ActiveTraitImplContext {
            trait_ty: checked_impl.trait_ty,
            impl_ty: checked_impl.ty,
            associated_types: active_assoc_types,
        });

        let trait_impl_res: Result<DefId> = (|| {
            for method in &mut checked_impl.body {
                *method = self.instantiate_function_signature(*method, vec![], ctx)?;
            }

            let impl_id = self.program.defs.alloc_item(CheckedDefinitionNode::TraitImpl(checked_impl.clone()));
            self.register_trait_impl(impl_id, ctx)?;

            for method in &checked_impl.body {
                self.instantiate_function_body(*method, ctx)?;
            }
            Ok(impl_id)
        })();
        self.active_trait_impl_tys.pop();
        let impl_id = trait_impl_res?;

        self.infcx.exit_context();
        ctx.symbols.end_scope();
        Ok(impl_id)
    }

    #[instrument(level = "debug", skip_all)]
    fn instantiate_trait(&mut self, poly_ty: TypeId, generic_parameters: Vec<TypeId>, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<DefId> {
        // assuming type_id is the poly type
        let mut checked_trait = ctx.symbols[poly_ty].as_trait().cloned().unwrap();
        self.infcx.enter_context();

        for (generic_parameter, generic_arg) in ctx.symbols[checked_trait.type_id]
            .generic_parameters()
            .iter()
            .zip_eq(generic_parameters.into_iter())
        {
            if !self.unify(generic_parameter.clone(), generic_arg, ctx) {
                return Err(Error::TypeMismatch {
                    location: checked_trait.location,
                    expected: vec![generic_parameter.clone()],
                    found: generic_arg,
                });
            }
        }

        for generic_parameter in &mut checked_trait.generic_parameters {
            *generic_parameter = self.substitute_all(*generic_parameter, ctx)?;
        }

        for (_name, associated_type) in &mut checked_trait.associated_types {
            associated_type.type_id = self.substitute_all(associated_type.type_id, ctx)?;
        }

        checked_trait.type_id = ctx.symbols.next_type_id(0);

        let ty = Type::Trait(checked_trait.clone());
        let type_id = ctx.symbols.add_type(ctx.symbols[checked_trait.scope_id].parent, ty.key(), ty)?;

        let trait_id = self.program.defs.alloc_item(CheckedDefinitionNode::Trait(checked_trait.clone()));
        self.register_instance(type_id, poly_ty, ctx)?;

        for method in &mut checked_trait.body {
            *method = self.instantiate_function_signature(*method, vec![], ctx)?;
        }

        self.program.modify_definition(trait_id, |def: &mut CheckedDefinitionNode| {
            def.as_trait_mut().unwrap().body = checked_trait.body.clone();
            Ok(())
        })?;
        ctx.symbols.modify_type(type_id, |ty: &mut Type| {
            ty.as_trait_mut().unwrap().body = checked_trait.body.clone();
            Ok(())
        })?;

        for method in &checked_trait.body {
            self.instantiate_function_body(*method, ctx)?;
        }

        self.infcx.exit_context();
        Ok(trait_id)
    }

    #[instrument(level = "debug", skip_all)]
    fn instantiate_function(&mut self, poly_ty: TypeId, generic_parameters: Vec<TypeId>, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<DefId> {
        // assuming type_id is the poly type
        let mut checked_function = ctx.symbols[poly_ty].as_function().cloned().unwrap();
        ctx.symbols.start_scope(ScopeKind::ImplMethod);
        self.infcx.enter_scope();

        for (generic_parameter, generic_arg) in ctx.symbols[checked_function.type_id]
            .generic_parameters()
            .iter()
            .zip(generic_parameters.into_iter())
        {
            if !self.unify(generic_parameter.clone(), generic_arg, ctx) {
                return Err(Error::TypeMismatch {
                    location: checked_function.location,
                    expected: vec![generic_parameter.clone()],
                    found: generic_arg,
                });
            }
            ctx.symbols.add_type_id(None, ctx.symbols[*generic_parameter].name(), generic_arg)?;
        }

        if let Some(ref mut body) = checked_function.body {
            let fn_module = ctx.symbols.module_of_scope(checked_function.scope_id);
            if let Some(module_id) = fn_module {
                ctx.symbols.push_module_context(module_id);
            }
            let rewritten = self.rewrite_expr(*body, ctx);
            if fn_module.is_some() {
                ctx.symbols.pop_module_context();
            }
            *body = rewritten?;
        }
        for generic_parameter in &mut checked_function.generic_parameters {
            *generic_parameter = self.substitute_all(*generic_parameter, ctx)?;
        }
        for parameter in &mut checked_function.parameters {
            if let Some(type_path) = &mut parameter.path {
                parameter.ty = self.resolve_rewritten_type_path(type_path, ctx)?;
            } else {
                parameter.ty = self.substitute_all(parameter.ty, ctx)?;
            }
        }
        if let Some(type_path) = &mut checked_function.return_type_path {
            checked_function.return_type = self.resolve_rewritten_type_path(type_path, ctx)?;
        } else {
            checked_function.return_type = self.substitute_all(checked_function.return_type, ctx)?;
        }
        checked_function.type_id = ctx.symbols.next_type_id(0);

        let ty = Type::Function(checked_function.clone());
        let type_id = ctx.symbols.create_type(ty)?;

        let function_id = self.program.defs.alloc_item(CheckedDefinitionNode::Function(checked_function));
        self.register_instance(type_id, poly_ty, ctx)?;

        self.infcx.exit_scope();
        ctx.symbols.end_scope();
        Ok(function_id)
    }

    #[instrument(level = "debug", skip_all)]
    fn instantiate_function_signature(
        &mut self,
        function_id: DefId,
        generic_parameters: Vec<TypeId>,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<DefId> {
        let mut checked_function = self.program[function_id].as_function().cloned().unwrap();
        let poly_ty = self.poly_of(checked_function.type_id, ctx).unwrap();
        ctx.symbols.start_scope(ScopeKind::Function);
        self.infcx.enter_scope();

        for (generic_parameter, generic_arg) in ctx.symbols[checked_function.type_id]
            .generic_parameters()
            .iter()
            .zip(generic_parameters.into_iter())
        {
            if !self.unify(generic_parameter.clone(), generic_arg, ctx) {
                return Err(Error::TypeMismatch {
                    location: checked_function.location,
                    expected: vec![generic_parameter.clone()],
                    found: generic_arg,
                });
            }
            ctx.symbols.add_type_id(None, ctx.symbols[*generic_parameter].name(), generic_arg)?;
        }

        for generic_parameter in &mut checked_function.generic_parameters {
            *generic_parameter = self.substitute_all(*generic_parameter, ctx)?;
        }
        for parameter in &mut checked_function.parameters {
            if let Some(type_path) = &mut parameter.path {
                parameter.ty = self.resolve_rewritten_type_path(type_path, ctx)?;
            } else {
                parameter.ty = self.substitute_all(parameter.ty, ctx)?;
            }
        }
        if let Some(type_path) = &mut checked_function.return_type_path {
            checked_function.return_type = self.resolve_rewritten_type_path(type_path, ctx)?;
        } else {
            checked_function.return_type = self.substitute_all(checked_function.return_type, ctx)?;
        }
        checked_function.type_id = ctx.symbols.next_type_id(0);

        let ty = Type::Function(checked_function.clone());
        let type_id = ctx.symbols.create_type(ty)?;

        let function_id = self.program.defs.alloc_item(CheckedDefinitionNode::Function(checked_function));
        self.register_instance(type_id, poly_ty, ctx)?;

        self.infcx.exit_scope();
        ctx.symbols.end_scope();
        Ok(function_id)
    }

    #[instrument(level = "debug", skip_all)]
    fn instantiate_function_body(&mut self, function_id: DefId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<DefId> {
        let mut checked_function = self.program[function_id].as_function().cloned().unwrap();
        self.infcx.enter_scope();
        self.rewritten_var_tys.push(HashMap::new());

        let fn_module = ctx.symbols.module_of_scope(checked_function.scope_id);
        if let Some(module_id) = fn_module {
            ctx.symbols.push_module_context(module_id);
        }
        let body_res: Result<()> = (|| {
            if let Some(ref mut body) = checked_function.body {
                *body = self.rewrite_expr(*body, ctx)?;
            }

            self.program.modify_definition(function_id, |def: &mut CheckedDefinitionNode| {
                def.as_function_mut().unwrap().body = checked_function.body;
                Ok(())
            })?;
            ctx.symbols.modify_type(checked_function.type_id, |ty: &mut Type| {
                ty.as_function_mut().unwrap().body = checked_function.body;
                Ok(())
            })?;
            Ok(())
        })();
        if fn_module.is_some() {
            ctx.symbols.pop_module_context();
        }

        self.rewritten_var_tys.pop();
        self.infcx.exit_scope();
        body_res?;
        Ok(function_id)
    }

    #[instrument(level = "debug", skip_all)]
    fn rewrite_stmt(&mut self, stmt_id: StmtId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<StmtId> {
        if !self.infcx.has_equations() {
            return Ok(stmt_id);
        }

        let mut checked_stmt = self.program[stmt_id].clone();
        match &mut checked_stmt {
            CheckedStmtNode::While(checked_while_node) => {
                checked_while_node.type_id = self.substitute_all(checked_while_node.type_id, ctx)?;
                checked_while_node.predicate = self.rewrite_expr(checked_while_node.predicate, ctx)?;
                checked_while_node.body = self.rewrite_expr(checked_while_node.body, ctx)?;
            }
            CheckedStmtNode::For(checked_for_node) => {
                checked_for_node.start = self.rewrite_expr(checked_for_node.start, ctx)?;
                checked_for_node.end = self.rewrite_expr(checked_for_node.end, ctx)?;
                checked_for_node.body = self.rewrite_expr(checked_for_node.body, ctx)?;
                // After instantiation a still-free generic endpoint is now
                // concrete: a non-Felt/u32 endpoint (e.g. a struct via
                // loopgen::<P>) must be rejected here — it previously
                // slipped through and panicked at interpretation (M2).
                let start_ty = self.substitute_all(self.program[checked_for_node.start].ty(), ctx)?;
                let end_ty = self.substitute_all(self.program[checked_for_node.end].ty(), ctx)?;
                let endpoint_ok = |ty: TypeId| {
                    ty == FELT_TYPE
                        || ty == U32_TYPE
                        || ctx.symbols[ty].is_type_variable()
                        // A named const endpoint (`for i in 0..N` after N
                        // resolved to a Const) carries ty Felt/u32.
                        || matches!(&ctx.symbols[ty], Type::Const(const_node) if const_node.ty == FELT_TYPE || const_node.ty == U32_TYPE)
                };
                if !endpoint_ok(start_ty) || !endpoint_ok(end_ty) {
                    return Err(Error::TypeMismatch {
                        location: checked_for_node.location,
                        expected: vec![FELT_TYPE, U32_TYPE],
                        found: start_ty,
                    });
                }
            }
            CheckedStmtNode::Assignment(checked_assignment_node) => {
                checked_assignment_node.type_id = self.substitute_all(checked_assignment_node.type_id, ctx)?;
                checked_assignment_node.target = self.rewrite_expr(checked_assignment_node.target, ctx)?;
                checked_assignment_node.value = self.rewrite_expr(checked_assignment_node.value, ctx)?;
                let lhs_ty = self.program[checked_assignment_node.target].ty();
                if self.is_storage_ref_type(lhs_ty, ctx)? {
                    let checked_lhs = self.program[checked_assignment_node.target].clone();
                    let checked_rhs = self.program[checked_assignment_node.value].clone();
                    checked_stmt = self.lower_assignment_method_call(
                        checked_lhs,
                        checked_rhs,
                        checked_assignment_node.operator,
                        checked_assignment_node.location,
                        true,
                        ctx,
                    )?;
                }
            }
            CheckedStmtNode::Variable(checked_variable_node) => {
                checked_variable_node.ty = self.substitute_all(checked_variable_node.ty, ctx)?;
                checked_variable_node.value = self.rewrite_expr(checked_variable_node.value, ctx)?;
                if ctx.symbols[checked_variable_node.ty].is_type_variable() {
                    let value_ty = self.program[checked_variable_node.value].ty();
                    checked_variable_node.ty = value_ty;
                    if let Some(var_id) = ctx.symbols.get_variable(Some(checked_variable_node.scope_id), checked_variable_node.name) {
                        if let Some(map) = self.rewritten_var_tys.last_mut() {
                            map.insert(var_id, value_ty);
                        }
                    }
                }
            }
            CheckedStmtNode::Definition(def_id) => {
                let def = self.program[*def_id].clone();
                match def {
                    CheckedDefinitionNode::Function(mut func) => {
                        let old_ty = func.type_id;
                        for generic_parameter in &mut func.generic_parameters {
                            *generic_parameter = self.substitute_all(*generic_parameter, ctx)?;
                        }
                        self.rewritten_var_tys.push(HashMap::new());
                        for parameter in &mut func.parameters {
                            if let Some(type_path) = &mut parameter.path {
                                parameter.ty = self.resolve_rewritten_type_path(type_path, ctx)?;
                            } else {
                                parameter.ty = self.substitute_all(parameter.ty, ctx)?;
                            }
                            if let Some(var_id) = ctx.symbols.get_variable(Some(func.scope_id), parameter.name) {
                                if let Some(map) = self.rewritten_var_tys.last_mut() {
                                    map.insert(var_id, parameter.ty);
                                }
                            }
                        }
                        if let Some(type_path) = &mut func.return_type_path {
                            func.return_type = self.resolve_rewritten_type_path(type_path, ctx)?;
                        } else {
                            func.return_type = self.substitute_all(func.return_type, ctx)?;
                        }
                        let body_res = if let Some(ref mut body) = func.body {
                            self.rewrite_expr(*body, ctx).map(|rewritten| {
                                *body = rewritten;
                            })
                        } else {
                            Ok(())
                        };
                        self.rewritten_var_tys.pop();
                        body_res?;
                        func.type_id = ctx.symbols.next_type_id(0);
                        let new_ty = ctx.symbols.create_type(Type::Function(func.clone()))?;
                        self.infcx.equate(old_ty, new_ty);
                        *def_id = self.program.defs.alloc_item(CheckedDefinitionNode::Function(func));
                    }
                    CheckedDefinitionNode::TypeAlias(mut alias) => {
                        alias.ty = self.substitute_all(alias.ty, ctx)?;
                        *def_id = self.program.defs.alloc_item(CheckedDefinitionNode::TypeAlias(alias));
                    }
                    CheckedDefinitionNode::Struct(mut strukt) => {
                        let old_ty = strukt.type_id;
                        for generic_parameter in &mut strukt.generic_parameters {
                            *generic_parameter = self.substitute_all(*generic_parameter, ctx)?;
                        }
                        for (_, field) in &mut strukt.fields {
                            field.ty = self.substitute_all(field.ty, ctx)?;
                        }
                        strukt.type_id = ctx.symbols.next_type_id(0);
                        let new_ty = ctx.symbols.create_type(Type::Struct(strukt.clone()))?;
                        self.infcx.equate(old_ty, new_ty);
                        *def_id = self.program.defs.alloc_item(CheckedDefinitionNode::Struct(strukt));
                    }
                    _ => {}
                }
            }
            CheckedStmtNode::Expression(expr_id) => {
                *expr_id = self.rewrite_expr(*expr_id, ctx)?;
            }
            CheckedStmtNode::Return(checked_return_node) => {
                if let Some(ret) = checked_return_node.ret {
                    checked_return_node.ret = Some(self.rewrite_expr(ret, ctx)?);
                }
            }
            CheckedStmtNode::Intrinsic(checked_intrinsic_stmt_node) => match checked_intrinsic_stmt_node {
                CheckedIntrinsicStmtNode::Assert { left, .. } => {
                    *left = self.rewrite_expr(*left, ctx)?;
                }
                CheckedIntrinsicStmtNode::AssertEq { left, right, .. } => {
                    *left = self.rewrite_expr(*left, ctx)?;
                    *right = self.rewrite_expr(*right, ctx)?;
                }
                CheckedIntrinsicStmtNode::ClearEntireTree { .. } => {}
            },
        }

        Ok(self.program.stmts.alloc_item(checked_stmt))
    }

    #[instrument(level = "debug", skip_all)]
    fn rewrite_expr(&mut self, expr_id: ExprId, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Result<ExprId> {
        if !self.infcx.has_equations() {
            return Ok(expr_id);
        }

        let mut checked_expr = self.program[expr_id].clone();
        match &mut checked_expr {
            CheckedExprNode::Path(checked_path_node) => {
                if let Some(ref mut trait_ty) = checked_path_node.trait_ty {
                    *trait_ty = self.substitute_all(*trait_ty, ctx)?;
                }

                if checked_path_node.origin_path.root.is_some() {
                    let path = checked_path_node.origin_path.clone();
                    let path_target = path.target.as_basic().unwrap();
                    let mut root_type_id = self
                        .typecheck(&path.root.clone().unwrap(), ctx)
                        .unwrap_or(checked_path_node.root.unwrap());

                    checked_path_node.root = Some(root_type_id);
                    for segment in path.segments.iter() {
                        let segment = segment.basic_target().ok_or(Error::InvalidPathSegment {
                            location: segment.location(),
                            segment: format!("{:?}", segment),
                        })?;
                        root_type_id = self.find_member(root_type_id, None, Some(segment.location), segment, None, ctx)?;
                    }
                    let expected = ctx.expected_signature();
                    checked_path_node.type_id = self.find_member_by_signature(
                        root_type_id,
                        checked_path_node.trait_ty,
                        Some(path.location),
                        path_target.id,
                        expected.as_ref().map(|sig| sig.parameters.as_slice()),
                        expected.as_ref().and_then(|sig| match sig.return_type {
                            ExpectedReturnType::Known(ty) => Some(ty),
                            _ => None,
                        }),
                        ctx,
                    )?;
                } else {
                    checked_path_node.type_id = self.substitute_all(checked_path_node.type_id, ctx)?;
                    if let Some(var_id) = checked_path_node.variable {
                        if ctx.symbols[checked_path_node.type_id].is_type_variable() {
                            if let Some(&resolved) = self.rewritten_var_tys.last().and_then(|m| m.get(&var_id)) {
                                checked_path_node.type_id = resolved;
                            }
                        }
                    }
                }
            }
            CheckedExprNode::Value(checked_value_node) => match checked_value_node {
                CheckedValueNode::Felt(_, _location) => {}
                CheckedValueNode::Bool(_, _location) => {}
                CheckedValueNode::Uint(_, _, _location) => {}
                CheckedValueNode::Array(type_id, vec, _location) => {
                    *type_id = self.substitute_all(*type_id, ctx)?;
                    for value in vec {
                        *value = self.rewrite_expr(*value, ctx)?;
                    }
                }
                CheckedValueNode::ArrayRepeat(type_id, value, _size, _location) => {
                    *type_id = self.substitute_all(*type_id, ctx)?;
                    *value = self.rewrite_expr(*value, ctx)?;
                }
                CheckedValueNode::Tuple(type_id, vec, _location) => {
                    *type_id = self.substitute_all(*type_id, ctx)?;
                    for value in vec {
                        value.0 = self.substitute_all(value.0, ctx)?;
                        value.1 = self.rewrite_expr(value.1, ctx)?;
                    }
                }
                CheckedValueNode::Struct(type_id, index_map, _location) => {
                    *type_id = self.substitute_all(*type_id, ctx)?;
                    for (_index, value) in index_map {
                        *value = self.rewrite_expr(*value, ctx)?;
                    }
                }
                CheckedValueNode::Type(type_id) => {
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
            },
            CheckedExprNode::Binary(checked_binary_node) => {
                let op = checked_binary_node.operator;
                let loc = checked_binary_node.location;
                checked_binary_node.type_id = self.substitute_all(checked_binary_node.type_id, ctx)?;
                checked_binary_node.lhs = self.rewrite_expr(checked_binary_node.lhs, ctx)?;
                checked_binary_node.rhs = self.rewrite_expr(checked_binary_node.rhs, ctx)?;
                if matches!(op, BinaryOperator::Eq | BinaryOperator::Neq) {
                    let lhs_expr = self.program[checked_binary_node.lhs].clone();
                    let rhs_expr = self.program[checked_binary_node.rhs].clone();
                    let lhs_ty = lhs_expr.ty();
                    let rhs_ty = rhs_expr.ty();
                    let is_builtin_or_deferred = match (
                        self.inspect_primitive_scalar_or_deferred(lhs_ty, ctx),
                        self.inspect_primitive_scalar_or_deferred(rhs_ty, ctx),
                    ) {
                        (crate::PrimitiveScalarCheck::Scalar(l), crate::PrimitiveScalarCheck::Scalar(r)) => l == r,
                        (crate::PrimitiveScalarCheck::DeferredTypeVar(l), crate::PrimitiveScalarCheck::DeferredTypeVar(r)) => {
                            l == r
                        }
                        (crate::PrimitiveScalarCheck::DeferredTypeVar(_), crate::PrimitiveScalarCheck::Scalar(_))
                        | (crate::PrimitiveScalarCheck::Scalar(_), crate::PrimitiveScalarCheck::DeferredTypeVar(_)) => true,
                        _ => false,
                    };
                    if !is_builtin_or_deferred {
                        let eq_ident = psy_ast::Identifier::new(ctx.intern("eq"), loc);
                        let method_ty =
                            self.find_member(lhs_ty, None, Some(loc), eq_ident, Some(&[lhs_ty, rhs_ty]), ctx)?;
                        let signature = ctx.symbols[method_ty].try_signature().ok_or_else(|| {
                            Error::InvalidFunctionArguments {
                                location: loc,
                                method_name: method_ty,
                                expected: "a callable equality method".to_string(),
                                found: "a non-callable member".to_string(),
                            }
                        })?;
                        if signature.parameters.len() != 2 {
                            return Err(Error::InvalidFunctionArguments {
                                location: loc,
                                method_name: method_ty,
                                expected: "2 parameters".to_string(),
                                found: format!("{}", signature.parameters.len()),
                            });
                        }
                        if !self.unify(signature.parameters[0], lhs_ty, ctx)
                            || !self.unify(signature.parameters[1], rhs_ty, ctx)
                        {
                            return Err(Error::TypeMismatch {
                                location: loc,
                                expected: vec![signature.parameters[0], signature.parameters[1]],
                                found: rhs_ty,
                            });
                        }
                        if !self.unify(signature.return_type, crate::BOOL_TYPE, ctx) {
                            return Err(Error::TypeMismatch {
                                location: loc,
                                expected: vec![crate::BOOL_TYPE],
                                found: signature.return_type,
                            });
                        }
                        let callee = CheckedExprNode::MemberAccess(crate::CheckedMemberAccessNode {
                            target: checked_binary_node.lhs,
                            field: eq_ident,
                            type_id: method_ty,
                            trait_ty: None,
                            location: loc,
                        });
                        let eq_call = CheckedExprNode::MemberCall(crate::CheckedMemberCallNode {
                            callee: self.program.exprs.alloc_item(callee),
                            receiver: checked_binary_node.lhs,
                            generic_parameters: ctx.symbols[method_ty]
                                .generic_parameters()
                                .into_iter()
                                .map(|generic_param| self.substitute_all(generic_param, ctx))
                                .collect::<Result<Vec<TypeId>>>()?,
                            args: vec![checked_binary_node.rhs],
                            type_id: crate::BOOL_TYPE,
                            location: loc,
                        });
                        checked_expr = if op == BinaryOperator::Neq {
                            CheckedExprNode::Unary(crate::CheckedUnaryNode {
                                operator: psy_ast::UnaryOperator::Not,
                                rhs: self.program.exprs.alloc_item(eq_call),
                                type_id: crate::BOOL_TYPE,
                                location: loc,
                            })
                        } else {
                            eq_call
                        };
                    }
                } else if matches!(
                    op,
                    BinaryOperator::Add | BinaryOperator::Sub | BinaryOperator::Mul | BinaryOperator::Div
                ) {
                    let lhs_expr = self.program[checked_binary_node.lhs].clone();
                    let rhs_expr = self.program[checked_binary_node.rhs].clone();
                    let lhs_ty = self.unwrap_const_type(lhs_expr.ty(), ctx);
                    let rhs_ty = self.unwrap_const_type(rhs_expr.ty(), ctx);
                    let still_generic_var = ctx.symbols[lhs_ty].is_type_variable() || ctx.symbols[rhs_ty].is_type_variable();
                    checked_expr = self.lower_checked_arithmetic(
                        lhs_expr,
                        rhs_expr,
                        None,
                        None,
                        op,
                        loc,
                        still_generic_var,
                        ctx,
                    )?;
                }
            }
            CheckedExprNode::Unary(checked_unary_node) => {
                checked_unary_node.type_id = self.substitute_all(checked_unary_node.type_id, ctx)?;
                checked_unary_node.rhs = self.rewrite_expr(checked_unary_node.rhs, ctx)?;
            }
            CheckedExprNode::Cast(checked_cast_node) => {
                checked_cast_node.value = self.rewrite_expr(checked_cast_node.value, ctx)?;
                checked_cast_node.target_type = self.substitute_all(checked_cast_node.target_type, ctx)?;
                let src_ty = self.program[checked_cast_node.value].ty();
                let target_ty = checked_cast_node.target_type;
                if !self.is_valid_cast_without_mutating(src_ty, target_ty, ctx) {
                    let display_src = match self.inspect_primitive_scalar_or_deferred(src_ty, ctx) {
                        crate::PrimitiveScalarCheck::Scalar(scalar) => ctx.ident(ctx.symbols[scalar].name()),
                        _ => ctx.ident(ctx.symbols[src_ty].name()),
                    };
                    let display_target = match self.inspect_primitive_scalar_or_deferred(target_ty, ctx) {
                        crate::PrimitiveScalarCheck::Scalar(scalar) => ctx.ident(ctx.symbols[scalar].name()),
                        _ => ctx.ident(ctx.symbols[target_ty].name()),
                    };
                    return Err(Error::InvalidCast {
                        location: checked_cast_node.location,
                        expected: "a cast between Felt, bool, and the uint types".to_string(),
                        found: format!("{} as {}", display_src, display_target),
                    });
                }
            }
            CheckedExprNode::Call(checked_call_node) => {
                checked_call_node.type_id = self.substitute_all(checked_call_node.type_id, ctx)?;
                for arg in &mut checked_call_node.args {
                    *arg = self.rewrite_expr(*arg, ctx)?;
                }
                let mut args = Vec::new();
                for arg in &checked_call_node.args {
                    args.push(self.program[*arg].ty());
                }
                let expected_signature = ExpectedFunctionSignature {
                    parameters: args,
                    return_type: ExpectedReturnType::Known(checked_call_node.type_id),
                    receiver: None,
                };
                ctx.push_expected_signature(expected_signature);
                checked_call_node.callee = self.rewrite_expr(checked_call_node.callee, ctx)?;
                ctx.pop_expected_signature();
                if let Some(sig) = ctx.symbols[self.program[checked_call_node.callee].ty()].try_signature() {
                    let ret_ty = self.substitute_all(sig.return_type, ctx)?;
                    if !ctx.symbols[ret_ty].is_type_variable() || ctx.symbols[checked_call_node.type_id].is_type_variable() {
                        checked_call_node.type_id = ret_ty;
                    }
                }
                for generic_parameter in &mut checked_call_node.generic_parameters {
                    *generic_parameter = self.substitute_all(*generic_parameter, ctx)?;
                }
            }
            CheckedExprNode::MemberCall(checked_member_call_node) => {
                checked_member_call_node.type_id = self.substitute_all(checked_member_call_node.type_id, ctx)?;
                checked_member_call_node.receiver = self.rewrite_expr(checked_member_call_node.receiver, ctx)?;
                for arg in &mut checked_member_call_node.args {
                    *arg = self.rewrite_expr(*arg, ctx)?;
                }
                let raw_receiver_ty = self.program[checked_member_call_node.receiver].ty();
                let std_ops_info = if checked_member_call_node.args.len() == 1 {
                    if let CheckedExprNode::MemberAccess(member_access) = &self.program[checked_member_call_node.callee] {
                        member_access
                            .trait_ty
                            .and_then(|trait_ty| self.std_ops_binary_operator(trait_ty, member_access.field.id, ctx))
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some(op) = std_ops_info {
                    let rhs_ty = self.program[checked_member_call_node.args[0]].ty();
                    if let (Some(native_lhs), Some(native_rhs)) = (
                        self.effective_native_numeric_type(raw_receiver_ty, ctx),
                        self.effective_native_numeric_type(rhs_ty, ctx),
                    ) {
                        if native_lhs == native_rhs {
                            checked_expr = CheckedExprNode::Binary(CheckedBinaryNode {
                                lhs: checked_member_call_node.receiver,
                                operator: op,
                                rhs: checked_member_call_node.args[0],
                                type_id: native_lhs,
                                location: checked_member_call_node.location,
                            });
                        }
                    }
                }

                if let CheckedExprNode::MemberCall(checked_member_call_node) = &mut checked_expr {
                    let has_trait_ty = matches!(
                        &self.program[checked_member_call_node.callee],
                        CheckedExprNode::MemberAccess(ma) if ma.trait_ty.is_some()
                    );
                    let receiver_ty = if has_trait_ty {
                        self.unwrap_const_type(raw_receiver_ty, ctx)
                    } else {
                        raw_receiver_ty
                    };
                    let mut parameters = Vec::with_capacity(checked_member_call_node.args.len() + 1);
                    parameters.push(receiver_ty);
                    for arg in &checked_member_call_node.args {
                        let arg_ty = self.program[*arg].ty();
                        parameters.push(if has_trait_ty { self.unwrap_const_type(arg_ty, ctx) } else { arg_ty });
                    }
                    let expected_signature = ExpectedFunctionSignature {
                        parameters,
                        return_type: ExpectedReturnType::Known(checked_member_call_node.type_id),
                        receiver: Some(receiver_ty),
                    };
                    ctx.push_expected_signature(expected_signature);
                    checked_member_call_node.callee = self.rewrite_expr(checked_member_call_node.callee, ctx)?;
                    ctx.pop_expected_signature();
                    if let Some(sig) = ctx.symbols[self.program[checked_member_call_node.callee].ty()].try_signature() {
                        let ret_ty = self.substitute_all(sig.return_type, ctx)?;
                        if !ctx.symbols[ret_ty].is_type_variable() || ctx.symbols[checked_member_call_node.type_id].is_type_variable() {
                            checked_member_call_node.type_id = ret_ty;
                        }
                    }
                    for generic_parameter in &mut checked_member_call_node.generic_parameters {
                        *generic_parameter = self.substitute_all(*generic_parameter, ctx)?;
                    }
                }
            }
            CheckedExprNode::IndexAccess(checked_index_access_node) => {
                checked_index_access_node.type_id = self.substitute_all(checked_index_access_node.type_id, ctx)?;
                checked_index_access_node.index = self.rewrite_expr(checked_index_access_node.index, ctx)?;
                checked_index_access_node.target = self.rewrite_expr(checked_index_access_node.target, ctx)?;
            }
            CheckedExprNode::TupleAccess(checked_tuple_access_node) => {
                checked_tuple_access_node.type_id = self.substitute_all(checked_tuple_access_node.type_id, ctx)?;
                checked_tuple_access_node.target = self.rewrite_expr(checked_tuple_access_node.target, ctx)?;
            }
            CheckedExprNode::MemberAccess(checked_member_access_node) => {
                if let Some(ref mut trait_ty) = checked_member_access_node.trait_ty {
                    *trait_ty = self.substitute_all(*trait_ty, ctx)?;
                }
                checked_member_access_node.target = self.rewrite_expr(checked_member_access_node.target, ctx)?;
                let raw_target_ty = self.program[checked_member_access_node.target].ty();
                let type_id = if checked_member_access_node.trait_ty.is_some() {
                    self.unwrap_const_type(raw_target_ty, ctx)
                } else {
                    raw_target_ty
                };

                if ctx.symbols[checked_member_access_node.type_id].is_function() {
                    let expected = ctx.expected_signature();
                    checked_member_access_node.type_id = self.find_member_by_signature(
                        type_id,
                        checked_member_access_node.trait_ty,
                        Some(checked_member_access_node.location),
                        checked_member_access_node.field,
                        expected.as_ref().map(|sig| sig.parameters.as_slice()),
                        expected.as_ref().and_then(|sig| match sig.return_type {
                            ExpectedReturnType::Known(ty) => Some(ty),
                            _ => None,
                        }),
                        ctx,
                    )?;
                } else {
                    checked_member_access_node.type_id = ctx.symbols[type_id]
                        .as_struct()
                        .unwrap()
                        .fields
                        .get(&checked_member_access_node.field)
                        .unwrap()
                        .ty;
                }
            }
            CheckedExprNode::Intrinsic(checked_intrinsic_expr_node) => match checked_intrinsic_expr_node {
                CheckedIntrinsicExprNode::GetUserId { type_id, .. } => {
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetContractId { type_id, .. } => {
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetContractDeployer { contract_id, type_id, .. } => {
                    *contract_id = self.rewrite_expr(*contract_id, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetContractStateTreeHeight { contract_id, type_id, .. } => {
                    *contract_id = self.rewrite_expr(*contract_id, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetCallerContractId { type_id, .. } => {
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetCheckpointId { type_id, .. } => {
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetUserBalance { type_id, .. } => {
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetLastNonce { type_id, .. } => {
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetUserPublicKeyHash { type_id, .. } => {
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetSessionProofTreeRoot { type_id, .. } => {
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetStateHashAt { slot_index, type_id, .. } => {
                    *slot_index = self.rewrite_expr(*slot_index, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::ImtGet {
                    key,
                    base_offset,
                    capacity,
                    type_id,
                    ..
                } => {
                    *key = self.rewrite_expr(*key, ctx)?;
                    *base_offset = self.rewrite_expr(*base_offset, ctx)?;
                    *capacity = self.rewrite_expr(*capacity, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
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
                    *contract_state_tree_height = self.rewrite_expr(*contract_state_tree_height, ctx)?;
                    *user_id = self.rewrite_expr(*user_id, ctx)?;
                    *contract_id = self.rewrite_expr(*contract_id, ctx)?;
                    *key = self.rewrite_expr(*key, ctx)?;
                    *base_offset = self.rewrite_expr(*base_offset, ctx)?;
                    *capacity = self.rewrite_expr(*capacity, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetOtherContractStateHashAt {
                    contract_state_tree_height,
                    contract_id,
                    slot_index,
                    type_id,
                    ..
                } => {
                    *contract_state_tree_height = self.rewrite_expr(*contract_state_tree_height, ctx)?;
                    *contract_id = self.rewrite_expr(*contract_id, ctx)?;
                    *slot_index = self.rewrite_expr(*slot_index, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetOtherUserContractStateHashAt {
                    contract_state_tree_height,
                    user_id,
                    contract_id,
                    slot_index,
                    type_id,
                    ..
                } => {
                    *contract_state_tree_height = self.rewrite_expr(*contract_state_tree_height, ctx)?;
                    *user_id = self.rewrite_expr(*user_id, ctx)?;
                    *contract_id = self.rewrite_expr(*contract_id, ctx)?;
                    *slot_index = self.rewrite_expr(*slot_index, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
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
                    *checkpoint_id = self.rewrite_expr(*checkpoint_id, ctx)?;
                    *contract_state_tree_height = self.rewrite_expr(*contract_state_tree_height, ctx)?;
                    *user_id = self.rewrite_expr(*user_id, ctx)?;
                    *contract_id = self.rewrite_expr(*contract_id, ctx)?;
                    *slot_index = self.rewrite_expr(*slot_index, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::CSetStateHashAt {
                    slot_index,
                    new_value,
                    type_id,
                    ..
                } => {
                    *new_value = self.rewrite_expr(*new_value, ctx)?;
                    *slot_index = self.rewrite_expr(*slot_index, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::ImtSet {
                    key,
                    new_value,
                    base_offset,
                    capacity,
                    type_id,
                    ..
                } => {
                    *key = self.rewrite_expr(*key, ctx)?;
                    *new_value = self.rewrite_expr(*new_value, ctx)?;
                    *base_offset = self.rewrite_expr(*base_offset, ctx)?;
                    *capacity = self.rewrite_expr(*capacity, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::ImtContains {
                    key,
                    base_offset,
                    capacity,
                    type_id,
                    ..
                } => {
                    *key = self.rewrite_expr(*key, ctx)?;
                    *base_offset = self.rewrite_expr(*base_offset, ctx)?;
                    *capacity = self.rewrite_expr(*capacity, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::ImtContainsOtherUser {
                    contract_state_tree_height,
                    user_id,
                    contract_id,
                    key,
                    base_offset,
                    capacity,
                    type_id,
                    ..
                } => {
                    *contract_state_tree_height = self.rewrite_expr(*contract_state_tree_height, ctx)?;
                    *user_id = self.rewrite_expr(*user_id, ctx)?;
                    *contract_id = self.rewrite_expr(*contract_id, ctx)?;
                    *key = self.rewrite_expr(*key, ctx)?;
                    *base_offset = self.rewrite_expr(*base_offset, ctx)?;
                    *capacity = self.rewrite_expr(*capacity, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::StorageRead {
                    contract_state_tree_height,
                    user_id,
                    contract_id,
                    offset,
                    type_id,
                    ..
                } => {
                    *contract_state_tree_height = self.rewrite_expr(*contract_state_tree_height, ctx)?;
                    *user_id = self.rewrite_expr(*user_id, ctx)?;
                    *contract_id = self.rewrite_expr(*contract_id, ctx)?;
                    *offset = self.rewrite_expr(*offset, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::StorageWrite { offset, value, type_id, .. } => {
                    *offset = self.rewrite_expr(*offset, ctx)?;
                    *value = self.rewrite_expr(*value, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::Hash { data, type_id, .. } => {
                    *data = self.rewrite_expr(*data, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::Keccak256 { data, type_id, .. } => {
                    *data = self.rewrite_expr(*data, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::HashTwoToOne { left, right, type_id, .. } => {
                    *left = self.rewrite_expr(*left, ctx)?;
                    *right = self.rewrite_expr(*right, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::MemTransmute { data, target_type, location } => {
                    *data = self.rewrite_expr(*data, ctx)?;
                    *target_type = self.substitute_all(*target_type, ctx)?;
                    let data_node = &self.program.exprs[*data];
                    crate::validate_sized_type(*target_type, *location, true, false, ctx)?;
                    crate::validate_sized_type(data_node.ty(), data_node.location(), true, true, ctx)?;
                }
                CheckedIntrinsicExprNode::MemSizeOf { query_type: ty, type_id, location } => {
                    *ty = self.substitute_all(*ty, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                    crate::validate_sized_type(*ty, *location, true, false, ctx)?;
                }
                CheckedIntrinsicExprNode::StorageReadRange {
                    contract_state_tree_height,
                    user_id,
                    contract_id,
                    offset,
                    length,
                    type_id,
                    ..
                } => {
                    *contract_state_tree_height = self.rewrite_expr(*contract_state_tree_height, ctx)?;
                    *user_id = self.rewrite_expr(*user_id, ctx)?;
                    *contract_id = self.rewrite_expr(*contract_id, ctx)?;
                    *offset = self.rewrite_expr(*offset, ctx)?;
                    *length = self.rewrite_expr(*length, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::StorageWriteRange { offset, values, type_id, .. } => {
                    *offset = self.rewrite_expr(*offset, ctx)?;
                    *values = self.rewrite_expr(*values, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::InvokeSync {
                    contract_id,
                    method_id,
                    inputs,
                    type_id,
                    location,
                } => {
                    *contract_id = self.rewrite_expr(*contract_id, ctx)?;
                    *method_id = self.rewrite_expr(*method_id, ctx)?;
                    *inputs = self.rewrite_expr(*inputs, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                    let input_node = &self.program.exprs[*inputs];
                    crate::validate_invoke_inputs_type(input_node.ty(), input_node.location(), ctx)?;
                }
                CheckedIntrinsicExprNode::InvokeDeferred {
                    contract_id,
                    method_id,
                    inputs,
                    type_id,
                    location,
                } => {
                    *contract_id = self.rewrite_expr(*contract_id, ctx)?;
                    *method_id = self.rewrite_expr(*method_id, ctx)?;
                    *inputs = self.rewrite_expr(*inputs, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                    let input_node = &self.program.exprs[*inputs];
                    crate::validate_invoke_inputs_type(input_node.ty(), input_node.location(), ctx)?;
                }
                CheckedIntrinsicExprNode::Secp256k1Verify {
                    pub_key,
                    msg,
                    sig,
                    type_id,
                    location,
                } => {
                    *pub_key = self.rewrite_expr(*pub_key, ctx)?;
                    *msg = self.rewrite_expr(*msg, ctx)?;
                    *sig = self.rewrite_expr(*sig, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                    crate::validate_secp256k1_verify_types(
                        &self.program.exprs[*pub_key],
                        &self.program.exprs[*msg],
                        &self.program.exprs[*sig],
                        ctx,
                    )?;
                }
                CheckedIntrinsicExprNode::SumBits { bits, type_id, location } => {
                    *bits = self.rewrite_expr(*bits, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::SplitBits {
                    target,
                    num_bits,
                    type_id,
                    location,
                } => {
                    *target = self.rewrite_expr(*target, ctx)?;
                    *num_bits = self.rewrite_expr(*num_bits, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                    // After instantiation, if the length resolves to a Const
                    // type (literal or named const), bake the folded value
                    // into the node so the interpreter sees a plain constant.
                    // Other shapes are left as-is; the interpreter rejects a
                    // non-constant length (H4 guard) rather than emitting a
                    // wrong circuit. Trying to fold arbitrary expressions
                    // here (e.g. `30 + 34`, which carries ty Felt even when
                    // constant) is unsafe in the rewriter: evaluate_expr
                    // consults runtime variable frames.
                    let resolved = self.substitute_all(self.program[*num_bits].ty(), ctx)?;
                    if let Some(const_node) = ctx.symbols[resolved].as_const().cloned() {
                        let const_value = ctx.symbols.get_constant_value(const_node.value).to_value();
                        if let Ok(n) = u32::try_from(ContextFelt::get_u64(&const_value)) {
                            *num_bits = self.program.exprs.alloc_item(CheckedExprNode::Value(CheckedValueNode::Felt(F::from(n), *location)));
                        }
                    }
                }
                CheckedIntrinsicExprNode::Emit {
                    event_data,
                    type_id,
                    location,
                } => {
                    *event_data = self.rewrite_expr(*event_data, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetCheckpointStats {
                    checkpoint_id,
                    type_id,
                    location,
                } => {
                    *checkpoint_id = self.rewrite_expr(*checkpoint_id, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetRegisterUsersRoot {
                    checkpoint_id,
                    type_id,
                    location,
                } => {
                    *checkpoint_id = self.rewrite_expr(*checkpoint_id, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetGutasRoot {
                    checkpoint_id,
                    type_id,
                    location,
                } => {
                    *checkpoint_id = self.rewrite_expr(*checkpoint_id, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetCheckpointUserTreeRoot {
                    checkpoint_id,
                    type_id,
                    location,
                } => {
                    *checkpoint_id = self.rewrite_expr(*checkpoint_id, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetCheckpointContractTreeRoot {
                    checkpoint_id,
                    type_id,
                    location,
                } => {
                    *checkpoint_id = self.rewrite_expr(*checkpoint_id, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetCheckpointDepositTreeRoot {
                    checkpoint_id,
                    type_id,
                    location,
                } => {
                    *checkpoint_id = self.rewrite_expr(*checkpoint_id, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetCheckpointWithdrawalTreeRoot {
                    checkpoint_id,
                    type_id,
                    location,
                } => {
                    *checkpoint_id = self.rewrite_expr(*checkpoint_id, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetCheckpointUserRegistrationTreeRoot {
                    checkpoint_id,
                    type_id,
                    location,
                } => {
                    *checkpoint_id = self.rewrite_expr(*checkpoint_id, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetDeployContractsRoot {
                    checkpoint_id,
                    type_id,
                    location,
                } => {
                    *checkpoint_id = self.rewrite_expr(*checkpoint_id, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetGutaFeesCollected {
                    checkpoint_id,
                    type_id,
                    location,
                } => {
                    *checkpoint_id = self.rewrite_expr(*checkpoint_id, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetDaFeesCollected {
                    checkpoint_id,
                    type_id,
                    location,
                } => {
                    *checkpoint_id = self.rewrite_expr(*checkpoint_id, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetUserOpsProcessed {
                    checkpoint_id,
                    type_id,
                    location,
                } => {
                    *checkpoint_id = self.rewrite_expr(*checkpoint_id, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetTotalTransactions {
                    checkpoint_id,
                    type_id,
                    location,
                } => {
                    *checkpoint_id = self.rewrite_expr(*checkpoint_id, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetSlotsModified {
                    checkpoint_id,
                    type_id,
                    location,
                } => {
                    *checkpoint_id = self.rewrite_expr(*checkpoint_id, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetRegisterUsersCompleted {
                    checkpoint_id,
                    type_id,
                    location,
                } => {
                    *checkpoint_id = self.rewrite_expr(*checkpoint_id, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetGutasCompleted {
                    checkpoint_id,
                    type_id,
                    location,
                } => {
                    *checkpoint_id = self.rewrite_expr(*checkpoint_id, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
                CheckedIntrinsicExprNode::GetDeployContractsCompleted {
                    checkpoint_id,
                    type_id,
                    location,
                } => {
                    *checkpoint_id = self.rewrite_expr(*checkpoint_id, ctx)?;
                    *type_id = self.substitute_all(*type_id, ctx)?;
                }
            },
            CheckedExprNode::LambdaFunction(lambda) => {
                self.rewritten_var_tys.push(HashMap::new());
                for parameter in &mut lambda.parameters {
                    if let Some(type_path) = &mut parameter.path {
                        parameter.ty = self.resolve_rewritten_type_path(type_path, ctx)?;
                    } else {
                        parameter.ty = self.substitute_all(parameter.ty, ctx)?;
                    }
                    if let Some(var_id) = ctx.symbols.get_variable(Some(lambda.scope_id), parameter.name) {
                        if let Some(map) = self.rewritten_var_tys.last_mut() {
                            map.insert(var_id, parameter.ty);
                        }
                    }
                }
                lambda.return_type = self.substitute_all(lambda.return_type, ctx)?;
                let body_res = self.rewrite_expr(lambda.body, ctx);
                self.rewritten_var_tys.pop();
                lambda.body = body_res?;
                lambda.type_id = ctx.symbols.next_type_id(0);
                ctx.symbols.create_type(Type::LambdaFunction(lambda.clone()))?;
            }
            CheckedExprNode::BlockExpr(checked_block_expr_node) => {
                checked_block_expr_node.type_id = self.substitute_all(checked_block_expr_node.type_id, ctx)?;
                for stmt in &mut checked_block_expr_node.stmts {
                    *stmt = self.rewrite_stmt(*stmt, ctx)?;
                }
                if let Some(expr) = checked_block_expr_node.expr {
                    let rewritten_expr = self.rewrite_expr(expr, ctx)?;
                    checked_block_expr_node.expr = Some(rewritten_expr);
                    if ctx.symbols[checked_block_expr_node.type_id].is_type_variable() {
                        checked_block_expr_node.type_id = self.program[rewritten_expr].ty();
                    }
                } else if ctx.symbols[checked_block_expr_node.type_id].is_type_variable() {
                    if let Some(CheckedReturnNode { ret: Some(ret), .. }) = checked_block_expr_node
                        .stmts
                        .last()
                        .and_then(|stmt_id| self.program[*stmt_id].as_return())
                    {
                        checked_block_expr_node.type_id = self.program[*ret].ty();
                    }
                }
            }
            CheckedExprNode::IfExpr(checked_if_expr_node) => {
                checked_if_expr_node.type_id = self.substitute_all(checked_if_expr_node.type_id, ctx)?;

                checked_if_expr_node.if_branch.type_id = self.substitute_all(checked_if_expr_node.if_branch.type_id, ctx)?;
                checked_if_expr_node.if_branch.predicate = self.rewrite_expr(checked_if_expr_node.if_branch.predicate, ctx)?;
                checked_if_expr_node.if_branch.body = self.rewrite_expr(checked_if_expr_node.if_branch.body, ctx)?;

                for elseif_branch in &mut checked_if_expr_node.elseif_branches {
                    elseif_branch.type_id = self.substitute_all(elseif_branch.type_id, ctx)?;
                    elseif_branch.predicate = self.rewrite_expr(elseif_branch.predicate, ctx)?;
                    elseif_branch.body = self.rewrite_expr(elseif_branch.body, ctx)?;
                }

                if let Some(else_branch) = checked_if_expr_node.else_branch {
                    checked_if_expr_node.else_branch = Some(self.rewrite_expr(else_branch, ctx)?);
                }
            }
            CheckedExprNode::Match(checked_match_node) => {
                checked_match_node.type_id = self.substitute_all(checked_match_node.type_id, ctx)?;
                checked_match_node.value = self.rewrite_expr(checked_match_node.value, ctx)?;
                for case in &mut checked_match_node.cases {
                    if let Some(pattern) = &mut case.pattern {
                        *pattern = self.rewrite_expr(*pattern, ctx)?;
                    }
                    case.body = self.rewrite_expr(case.body, ctx)?;
                }
            }
        }

        Ok(self.program.exprs.alloc_item(checked_expr))
    }
}
