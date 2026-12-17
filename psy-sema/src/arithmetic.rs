use psy_ast::{AstVisitor, BinaryNode, BinaryOperator, ExprId, ExprNode, IdentId, Identifier, Location, UintWidth, ValueNode, VisitorContext};
use psy_vm::dpn::ops::context_trait::ContextFelt;

use crate::{
    CheckedBinaryNode, CheckedExprNode, CheckedMemberAccessNode, CheckedMemberCallNode, CheckedValueNode, Error, Implementer, Result, Type,
    TypeChecker, TypeCheckerVisitorContext, TypeId, TypeKey, BOOL_TYPE, FELT_TYPE, U128_TYPE, U256_TYPE, U32_TYPE, U64_TYPE,
};

pub(crate) fn arithmetic_trait_and_method(op: BinaryOperator) -> Option<(&'static str, &'static str)> {
    match op {
        BinaryOperator::Add => Some(("Add", "add")),
        BinaryOperator::Sub => Some(("Sub", "sub")),
        BinaryOperator::Mul => Some(("Mul", "mul")),
        BinaryOperator::Div => Some(("Div", "div")),
        _ => None,
    }
}

fn is_native_numeric_type(ty: TypeId) -> bool {
    matches!(ty, FELT_TYPE | U32_TYPE | U64_TYPE | U128_TYPE | U256_TYPE)
}

fn int_literal_to_checked_uint<F: Clone + From<u32> + ContextFelt>(
    value: u64,
    width: UintWidth,
    location: Location,
) -> (CheckedExprNode<F>, TypeId) {
    let mut limbs = [0u32; 8];
    limbs[0] = value as u32;
    limbs[1] = (value >> 32) as u32;
    let ty = match width {
        UintWidth::U32 => U32_TYPE,
        UintWidth::U64 => U64_TYPE,
        UintWidth::U128 => U128_TYPE,
        UintWidth::U256 => U256_TYPE,
    };
    (CheckedExprNode::Value(CheckedValueNode::Uint(limbs, width, location)), ty)
}

impl<F: Clone + From<u32> + ContextFelt, C> TypeChecker<F, C> {
    pub(crate) fn unwrap_const_type(&self, mut ty: TypeId, ctx: &TypeCheckerVisitorContext<F, C>) -> TypeId {
        while let Type::Const(const_node) = &ctx.symbols[ty] {
            ty = const_node.ty;
        }
        ty
    }

    pub(crate) fn effective_native_numeric_type(&self, ty: TypeId, ctx: &TypeCheckerVisitorContext<F, C>) -> Option<TypeId> {
        let ty = self.unwrap_const_type(ty, ctx);
        if is_native_numeric_type(ty) {
            return Some(ty);
        }
        if let Type::TypeVariable(tv) = &ctx.symbols[ty] {
            if tv.constraints.len() == 1 {
                let constraint = self.unwrap_const_type(tv.constraints[0], ctx);
                if is_native_numeric_type(constraint) {
                    return Some(constraint);
                }
            }
        }
        None
    }

    fn is_unconstrained_type_var(&self, ty: TypeId, ctx: &TypeCheckerVisitorContext<F, C>) -> bool {
        let ty = self.unwrap_const_type(ty, ctx);
        matches!(&ctx.symbols[ty], Type::TypeVariable(tv) if tv.constraints.is_empty())
    }

    /// Look up the canonical polymorphic `std::ops::{Add, Sub, Mul, Div}` `TypeId` directly
    /// from the `std` module hierarchy so user-defined traits/structs with the same name cannot shadow it.
    pub(crate) fn std_ops_trait_id(&self, op: BinaryOperator, ctx: &mut TypeCheckerVisitorContext<F, C>) -> Option<TypeId> {
        let (trait_name, _) = arithmetic_trait_and_method(op)?;
        let std_mod_id = ctx.program.std_module_id?;
        let prelude_ident = ctx.intern("prelude");
        let ops_ident = ctx.intern("ops");
        let trait_ident = ctx.intern(trait_name);

        let prelude_mod = ctx
            .symbols
            .modules()
            .iter()
            .find(|m| m.parent == Some(std_mod_id) && m.name.id == prelude_ident)?;
        let ops_mod = ctx
            .symbols
            .modules()
            .iter()
            .find(|m| m.parent == Some(prelude_mod.id) && m.name.id == ops_ident);

        if let Some(ops_mod) = ops_mod {
            if let Some(&ty) = ctx.symbols[ops_mod.scope_id].types.get::<TypeKey>(&trait_ident.into()) {
                return Some(ty);
            }
        }
        ctx.symbols[prelude_mod.scope_id]
            .types
            .get::<TypeKey>(&trait_ident.into())
            .copied()
    }

    pub(crate) fn std_ops_binary_operator(
        &self,
        trait_ty: TypeId,
        field_id: IdentId,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Option<BinaryOperator> {
        let trait_poly = self.poly_of(trait_ty, ctx)?;
        for op in [
            BinaryOperator::Add,
            BinaryOperator::Sub,
            BinaryOperator::Mul,
            BinaryOperator::Div,
        ] {
            let (_, method_name) = arithmetic_trait_and_method(op)?;
            if field_id == ctx.intern(method_name) && self.std_ops_trait_id(op, ctx) == Some(trait_poly) {
                return Some(op);
            }
        }
        None
    }

    fn expected_numeric_type(
        &mut self,
        ty: TypeId,
        location: Location,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<Option<TypeId>> {
        if let Some(native_ty) = self.effective_native_numeric_type(ty, ctx) {
            return Ok(Some(native_ty));
        }
        if self.is_storage_ref_type(ty, ctx)? {
            if let Some((_, val_ty)) = self.storage_ref_get_method(ty, location, ctx)? {
                if let Some(native_ty) = self.effective_native_numeric_type(val_ty, ctx) {
                    return Ok(Some(native_ty));
                }
            }
        }
        Ok(None)
    }

    /// Coerce a range-checked bare integer/Felt literal on the RHS to `u32`
    /// when `expected == U32_TYPE`; otherwise delegate to `visit_expected`.
    pub(crate) fn visit_u32_rhs_expected(
        &mut self,
        rhs: ExprId,
        expected: TypeId,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedExprNode<F>> {
        if expected == U32_TYPE {
            match ctx.expression(rhs).clone() {
                ExprNode::Value(ValueNode::IntLiteral(value, location)) if value <= u32::MAX as u64 => {
                    return Ok(int_literal_to_checked_uint(value, UintWidth::U32, location).0);
                }
                ExprNode::Value(ValueNode::Felt(value, location)) if ContextFelt::get_u64(&value) <= u32::MAX as u64 => {
                    return Ok(int_literal_to_checked_uint(ContextFelt::get_u64(&value), UintWidth::U32, location).0);
                }
                _ => {}
            }
        }
        self.visit_expected(rhs, expected, ctx)
    }

    fn try_trait_binary_call(
        &mut self,
        checked_lhs: &CheckedExprNode<F>,
        checked_rhs: &CheckedExprNode<F>,
        std_trait_ty: TypeId,
        op: BinaryOperator,
        location: Location,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedExprNode<F>> {
        let (_, method_name) = arithmetic_trait_and_method(op).expect("arithmetic operator checked");
        let method_ident = Identifier::new(ctx.intern(method_name), location);
        let lookup_lhs_ty = self.unwrap_const_type(checked_lhs.ty(), ctx);
        let lookup_rhs_ty = self.unwrap_const_type(checked_rhs.ty(), ctx);

        let method_ty = self.find_member(
            lookup_lhs_ty,
            Some(std_trait_ty),
            Some(location),
            method_ident,
            Some(&[lookup_lhs_ty, lookup_rhs_ty]),
            ctx,
        )?;
        let signature = ctx.symbols[method_ty].try_signature().ok_or_else(|| Error::InvalidFunctionArguments {
            location,
            method_name: method_ty,
            expected: format!("a callable {method_name} method"),
            found: "a non-callable member".to_string(),
        })?;
        if signature.parameters.len() != 2 {
            return Err(Error::InvalidFunctionArguments {
                location,
                method_name: method_ty,
                expected: "2 parameters".to_string(),
                found: format!("{}", signature.parameters.len()),
            });
        }

        // Resolve trait `Self`/method return substitution in a scratch scope so generic trait
        // type variables (such as `Add::Self`) never leak across calls in the same function body.
        self.infcx.enter_scope();
        let unified = self.unify(signature.parameters[0], lookup_lhs_ty, ctx)
            && self.unify(signature.parameters[1], lookup_rhs_ty, ctx);
        let return_ty = if unified {
            self.substitute_all(signature.return_type, ctx)
        } else {
            Ok(signature.return_type)
        };
        let generic_parameters = if unified {
            ctx.symbols[method_ty]
                .generic_parameters()
                .into_iter()
                .map(|generic_param| self.substitute_all(generic_param, ctx))
                .collect::<Result<Vec<TypeId>>>()
        } else {
            Ok(Vec::new())
        };
        self.infcx.exit_scope();

        if !unified {
            return Err(Error::TypeMismatch {
                location,
                expected: vec![signature.parameters[0], signature.parameters[1]],
                found: lookup_rhs_ty,
            });
        }
        let return_ty = return_ty?;
        let generic_parameters = generic_parameters?;

        let receiver_id = self.program.exprs.alloc_item(checked_lhs.clone());
        let callee = CheckedExprNode::MemberAccess(CheckedMemberAccessNode {
            target: receiver_id,
            field: method_ident,
            type_id: method_ty,
            trait_ty: Some(std_trait_ty),
            location,
        });
        Ok(CheckedExprNode::MemberCall(CheckedMemberCallNode {
            callee: self.program.exprs.alloc_item(callee),
            receiver: self.program.exprs.alloc_item(checked_lhs.clone()),
            generic_parameters,
            args: self.program.exprs.alloc_items(vec![checked_rhs.clone()]),
            type_id: return_ty,
            location,
        }))
    }

    fn resolve_trait_or_heterogeneous_literal(
        &mut self,
        checked_lhs: &CheckedExprNode<F>,
        checked_rhs: &CheckedExprNode<F>,
        lhs_int_literal: Option<(u64, Location)>,
        rhs_int_literal: Option<(u64, Location)>,
        std_trait_ty: TypeId,
        op: BinaryOperator,
        location: Location,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedExprNode<F>> {
        match self.try_trait_binary_call(checked_lhs, checked_rhs, std_trait_ty, op, location, ctx) {
            Ok(call) => return Ok(call),
            Err(Error::UnresolvedMember { .. }) => {}
            Err(err) => return Err(err),
        }

        // Heterogeneous literal fallback without mutating the unchecked AST (`dargo fmt`):
        // if an unsuffixed IntLiteral defaulted to Felt and failed, try wide uint widths.
        let mut matches: Vec<(TypeId, CheckedExprNode<F>)> = Vec::new();
        if let (None, Some((value, lit_loc))) = (lhs_int_literal, rhs_int_literal) {
            for width in [UintWidth::U64, UintWidth::U128, UintWidth::U256] {
                let (promoted_rhs, promoted_ty) = int_literal_to_checked_uint(value, width, lit_loc);
                match self.try_trait_binary_call(checked_lhs, &promoted_rhs, std_trait_ty, op, location, ctx) {
                    Ok(call) => matches.push((promoted_ty, call)),
                    Err(Error::UnresolvedMember { .. }) => {}
                    Err(err) => return Err(err),
                }
            }
        } else if let (Some((value, lit_loc)), None) = (lhs_int_literal, rhs_int_literal) {
            for width in [UintWidth::U64, UintWidth::U128, UintWidth::U256] {
                let (promoted_lhs, promoted_ty) = int_literal_to_checked_uint(value, width, lit_loc);
                match self.try_trait_binary_call(&promoted_lhs, checked_rhs, std_trait_ty, op, location, ctx) {
                    Ok(call) => matches.push((promoted_ty, call)),
                    Err(Error::UnresolvedMember { .. }) => {}
                    Err(err) => return Err(err),
                }
            }
        }

        if matches.len() > 1 {
            let (_, method_name) = arithmetic_trait_and_method(op).expect("arithmetic operator checked");
            return Err(Error::AmbiguousTraitMethod {
                location,
                method: ctx.intern(method_name),
                traits: matches.into_iter().map(|(ty, _)| ty).collect(),
            });
        }
        if let Some((_, call)) = matches.pop() {
            return Ok(call);
        }

        let (_, method_name) = arithmetic_trait_and_method(op).expect("arithmetic operator checked");
        Err(Error::UnresolvedMember {
            location,
            member_name: ctx.intern(method_name),
        })
    }

    pub(crate) fn lower_checked_arithmetic(
        &mut self,
        checked_lhs: CheckedExprNode<F>,
        checked_rhs: CheckedExprNode<F>,
        lhs_int_literal: Option<(u64, Location)>,
        rhs_int_literal: Option<(u64, Location)>,
        op: BinaryOperator,
        location: Location,
        allow_legacy_unconstrained_var: bool,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedExprNode<F>> {
        // Step 1: Native fast-path (zero overhead, preserves DPN gates and no recursion in std::ops).
        if let (Some(native_lhs), Some(native_rhs)) = (
            self.effective_native_numeric_type(checked_lhs.ty(), ctx),
            self.effective_native_numeric_type(checked_rhs.ty(), ctx),
        ) {
            if native_lhs == native_rhs {
                return Ok(CheckedExprNode::Binary(CheckedBinaryNode {
                    lhs: self.program.exprs.alloc_item(checked_lhs),
                    operator: op,
                    rhs: self.program.exprs.alloc_item(checked_rhs),
                    type_id: native_lhs,
                    location,
                }));
            }
        }

        let std_trait_ty = self.std_ops_trait_id(op, ctx);

        // Step 2: Direct std::ops trait lookup (immune to user shadowing & inherent methods).
        if let Some(trait_ty) = std_trait_ty {
            match self.resolve_trait_or_heterogeneous_literal(
                &checked_lhs,
                &checked_rhs,
                lhs_int_literal,
                rhs_int_literal,
                trait_ty,
                op,
                location,
                ctx,
            ) {
                Ok(expr) => return Ok(expr),
                Err(Error::UnresolvedMember { .. }) => {}
                Err(err) => return Err(err),
            }
        }

        // Step 3: StorageRef auto-deref fallback (single-param `.get()` only; rejects MapRef).
        let lhs_ty = checked_lhs.ty();
        let rhs_ty = checked_rhs.ty();
        let mut final_lhs = checked_lhs;
        let mut final_rhs = checked_rhs;
        let mut final_lhs_lit = lhs_int_literal;
        let mut final_rhs_lit = rhs_int_literal;

        let unwrapped_lhs = if self.is_storage_ref_type(lhs_ty, ctx)? {
            self.storage_ref_value_arg(lhs_ty, &final_lhs, ctx)?
        } else {
            None
        };
        let unwrapped_rhs = if self.is_storage_ref_type(rhs_ty, ctx)? {
            self.storage_ref_value_arg(rhs_ty, &final_rhs, ctx)?
        } else {
            None
        };

        if unwrapped_lhs.is_some() || unwrapped_rhs.is_some() {
            if let Some((_, expr)) = unwrapped_lhs {
                final_lhs = expr;
                final_lhs_lit = None;
            }
            if let Some((_, expr)) = unwrapped_rhs {
                final_rhs = expr;
                final_rhs_lit = None;
            }

            if let (Some(native_lhs), Some(native_rhs)) = (
                self.effective_native_numeric_type(final_lhs.ty(), ctx),
                self.effective_native_numeric_type(final_rhs.ty(), ctx),
            ) {
                if native_lhs == native_rhs {
                    return Ok(CheckedExprNode::Binary(CheckedBinaryNode {
                        lhs: self.program.exprs.alloc_item(final_lhs),
                        operator: op,
                        rhs: self.program.exprs.alloc_item(final_rhs),
                        type_id: native_lhs,
                        location,
                    }));
                }
            }

            if let Some(trait_ty) = std_trait_ty {
                match self.resolve_trait_or_heterogeneous_literal(
                    &final_lhs,
                    &final_rhs,
                    final_lhs_lit,
                    final_rhs_lit,
                    trait_ty,
                    op,
                    location,
                    ctx,
                ) {
                    Ok(expr) => return Ok(expr),
                    Err(Error::UnresolvedMember { .. }) => {}
                    Err(err) => return Err(err),
                }
            }
        }

        // Preserve unconstrained generic template arithmetic until monomorphization (`tests/path_test.psy`).
        if allow_legacy_unconstrained_var {
            let eff_lhs = self.unwrap_const_type(final_lhs.ty(), ctx);
            let eff_rhs = self.unwrap_const_type(final_rhs.ty(), ctx);
            let result_ty = if self.is_unconstrained_type_var(eff_lhs, ctx)
                && self.is_unconstrained_type_var(eff_rhs, ctx)
                && eff_lhs == eff_rhs
            {
                Some(eff_lhs)
            } else if self.is_unconstrained_type_var(eff_lhs, ctx) {
                self.effective_native_numeric_type(final_rhs.ty(), ctx)
            } else if self.is_unconstrained_type_var(eff_rhs, ctx) {
                self.effective_native_numeric_type(final_lhs.ty(), ctx)
            } else {
                None
            };
            if let Some(type_id) = result_ty {
                return Ok(CheckedExprNode::Binary(CheckedBinaryNode {
                    lhs: self.program.exprs.alloc_item(final_lhs),
                    operator: op,
                    rhs: self.program.exprs.alloc_item(final_rhs),
                    type_id,
                    location,
                }));
            }
        }

        // Surface concrete TypeMismatch for native/bool operands rather than a confusing UnresolvedMember.
        let eff_lhs = self.unwrap_const_type(final_lhs.ty(), ctx);
        let eff_rhs = self.unwrap_const_type(final_rhs.ty(), ctx);
        if eff_lhs == BOOL_TYPE {
            return Err(Error::TypeMismatch {
                location: final_lhs.location(),
                expected: vec![FELT_TYPE, U32_TYPE, U64_TYPE, U128_TYPE, U256_TYPE],
                found: final_lhs.ty(),
            });
        }
        if eff_rhs == BOOL_TYPE {
            return Err(Error::TypeMismatch {
                location: final_rhs.location(),
                expected: vec![FELT_TYPE, U32_TYPE, U64_TYPE, U128_TYPE, U256_TYPE],
                found: final_rhs.ty(),
            });
        }
        if let Some(native_lhs) = self.effective_native_numeric_type(final_lhs.ty(), ctx) {
            return Err(Error::TypeMismatch {
                location: final_rhs.location(),
                expected: vec![native_lhs],
                found: final_rhs.ty(),
            });
        }
        if let Some(native_rhs) = self.effective_native_numeric_type(final_rhs.ty(), ctx) {
            return Err(Error::TypeMismatch {
                location: final_lhs.location(),
                expected: vec![native_rhs],
                found: final_lhs.ty(),
            });
        }

        let (_, method_name) = arithmetic_trait_and_method(op).expect("arithmetic operator checked");
        Err(Error::UnresolvedMember {
            location,
            member_name: ctx.intern(method_name),
        })
    }

    pub(crate) fn visit_arithmetic_binary(
        &mut self,
        binary_node: &BinaryNode,
        ctx: &mut TypeCheckerVisitorContext<F, C>,
    ) -> Result<CheckedExprNode<F>> {
        let lhs_bare_literal = matches!(ctx.expression(binary_node.lhs), ExprNode::Value(ValueNode::Felt(..) | ValueNode::IntLiteral(..)));
        let rhs_bare_literal = matches!(ctx.expression(binary_node.rhs), ExprNode::Value(ValueNode::Felt(..) | ValueNode::IntLiteral(..)));
        let lhs_int_literal = match ctx.expression(binary_node.lhs) {
            ExprNode::Value(ValueNode::IntLiteral(value, location)) => Some((*value, *location)),
            _ => None,
        };
        let rhs_int_literal = match ctx.expression(binary_node.rhs) {
            ExprNode::Value(ValueNode::IntLiteral(value, location)) => Some((*value, *location)),
            _ => None,
        };

        let (checked_lhs, checked_rhs) = if lhs_bare_literal && !rhs_bare_literal {
            let rhs = self.visit_expr(binary_node.rhs, ctx)?;
            let lhs = if let Some(expected) = self.expected_numeric_type(rhs.ty(), rhs.location(), ctx)? {
                self.visit_expected(binary_node.lhs, expected, ctx)?
            } else {
                self.visit_expr(binary_node.lhs, ctx)?
            };
            (lhs, rhs)
        } else {
            let lhs = self.visit_expr(binary_node.lhs, ctx)?;
            let rhs = if let Some(expected) = self.expected_numeric_type(lhs.ty(), lhs.location(), ctx)? {
                self.visit_u32_rhs_expected(binary_node.rhs, expected, ctx)?
            } else {
                self.visit_expr(binary_node.rhs, ctx)?
            };
            (lhs, rhs)
        };

        let rhs_int_literal = if checked_rhs.ty() == U32_TYPE { None } else { rhs_int_literal };
        self.lower_checked_arithmetic(
            checked_lhs,
            checked_rhs,
            lhs_int_literal,
            rhs_int_literal,
            binary_node.operator,
            binary_node.location,
            true,
            ctx,
        )
    }
}
