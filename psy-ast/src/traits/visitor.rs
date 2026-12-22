use std::collections::HashMap;

use crate::*;

pub trait AstVisitor<F: Clone + From<u32>, C> {
    type Expr: NodeInfo;
    type Stmt: NodeInfo;
    type Definition: NodeInfo;
    type ExprResult;
    type StmtResult: From<Self::ExprResult> + From<Self::DefinitionResult>;
    type DefinitionResult;
    type Context: VisitorContext<F, C, Expr = Self::Expr, Stmt = Self::Stmt, Definition = Self::Definition>;
    type Error: std::fmt::Debug + From<psy_common::Error>;

    fn visit_expr(&mut self, expr_id: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error> {
        ctx.push_node_id(NodeId::from(expr_id));
        let res = match ctx.expression(expr_id).node_type() {
            NodeType::PathExpr => self.visit_path(expr_id, ctx)?,
            NodeType::ValueExpr => self.visit_value(expr_id, ctx)?,
            NodeType::BinaryExpr => self.visit_binary(expr_id, ctx)?,
            NodeType::UnaryExpr => self.visit_unary(expr_id, ctx)?,
            NodeType::CallExpr => self.visit_call(expr_id, ctx)?,
            NodeType::MemberCallExpr => self.visit_member_call(expr_id, ctx)?,
            NodeType::CastExpr => self.visit_cast(expr_id, ctx)?,
            NodeType::IndexAccessExpr => self.visit_index_access(expr_id, ctx)?,
            NodeType::MemberAccessExpr => self.visit_member_access(expr_id, ctx)?,
            NodeType::IntrinsicExpr => self.visit_intrinsic_expr(expr_id, ctx)?,
            NodeType::LambdaFunctionExpr => self.visit_lambda_function(expr_id, ctx)?,
            NodeType::BlockExpr => self.visit_block_expr(expr_id, ctx)?,
            NodeType::IfExpr => self.visit_if_expr(expr_id, ctx)?,
            NodeType::TupleExpr => self.visit_tuple(expr_id, ctx)?,
            NodeType::TupleAccessExpr => self.visit_tuple_access(expr_id, ctx)?,
            NodeType::MatchExpr => self.visit_match(expr_id, ctx)?,
            NodeType::ParenthesesExpr => self.visit_parentheses(expr_id, ctx)?,
            _ => unreachable!(),
        };
        ctx.pop_node_id();
        Ok(res)
    }

    fn visit_definition(&mut self, def_id: DefId, ctx: &mut Self::Context) -> Result<Self::DefinitionResult, Self::Error> {
        ctx.push_node_id(NodeId::from(def_id));
        let res = match ctx.definition(def_id).node_type() {
            NodeType::FunctionDef => self.visit_function(def_id, ctx)?,
            NodeType::StructDef => self.visit_struct(def_id, ctx)?,
            NodeType::ImplDef => self.visit_impl(def_id, ctx)?,
            NodeType::TraitImplDef => self.visit_trait_impl(def_id, ctx)?,
            NodeType::TraitDef => self.visit_trait(def_id, ctx)?,
            NodeType::TypeAliasDef => self.visit_type_alias(def_id, ctx)?,
            NodeType::ConstDef => self.visit_const(def_id, ctx)?,
            NodeType::UseDef => self.visit_use(def_id, ctx)?,
            _ => unreachable!(),
        };
        ctx.pop_node_id();
        Ok(res)
    }

    fn visit_stmt(&mut self, stmt_id: StmtId, ctx: &mut Self::Context) -> Result<Self::StmtResult, Self::Error> {
        ctx.push_node_id(NodeId::from(stmt_id));
        let res = match ctx.statement(stmt_id).node_type() {
            NodeType::WhileStmt => self.visit_while(stmt_id, ctx)?,
            NodeType::ForStmt => self.visit_for(stmt_id, ctx)?,
            NodeType::AssignmentStmt => self.visit_assignment(stmt_id, ctx)?,
            NodeType::VariableStmt => self.visit_variable(stmt_id, ctx)?,
            NodeType::ReturnStmt => self.visit_return(stmt_id, ctx)?,
            NodeType::DefinitionStmt => {
                let def_id = ctx.statement(stmt_id).as_definition().unwrap().clone();
                Self::StmtResult::from(self.visit_definition(def_id, ctx)?)
            }
            NodeType::ExpressionStmt => {
                let expr_id = ctx.statement(stmt_id).as_expression().unwrap().clone();
                Self::StmtResult::from(self.visit_expr(expr_id, ctx)?)
            }
            NodeType::IntrinsicStmt => self.visit_intrinsic_stmt(stmt_id, ctx)?,
            _ => unreachable!(),
        };
        ctx.pop_node_id();
        Ok(res)
    }

    fn visit_use(&mut self, def_id: DefId, ctx: &mut Self::Context) -> Result<Self::DefinitionResult, Self::Error>;

    fn visit_module(&mut self, module_id: ModuleId, ctx: &mut Self::Context) -> Result<(), Self::Error> {
        ctx.push_node_id(NodeId::from(module_id));
        // Avoid clone
        let len = ctx.module(module_id).definitions.len();
        for i in 0..len {
            let definition = ctx.module(module_id).definitions[i];
            let _ = self.visit_definition(definition, ctx)?;
        }
        ctx.pop_node_id();

        Ok(())
    }

    fn visit_program(&mut self, ctx: &mut Self::Context) -> Result<(), Self::Error> {
        ctx.dependency_graph()
            .ts::<Self::Error>(&mut |&crate_id| self.visit_crate(crate_id, ctx))?;

        Ok(())
    }

    fn visit_crate(&mut self, crate_id: CrateId, ctx: &mut Self::Context) -> Result<(), Self::Error> {
        let entry_module_id = ModuleId::from(crate_id);
        self.visit_module_tree(entry_module_id, ctx)
    }

    fn visit_module_tree(&mut self, module_id: ModuleId, ctx: &mut Self::Context) -> Result<(), Self::Error> {
        // Visit all child modules recursively
        let children = ctx.module_children(module_id).to_vec();
        for child_id in children {
            self.visit_module_tree(child_id, ctx)?;
        }

        self.visit_module(module_id, ctx)?;

        Ok(())
    }

    fn visit_path(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error>;
    fn visit_index_access(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error>;
    fn visit_member_access(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error>;
    fn visit_intrinsic_expr(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error>;
    fn visit_value(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error>;
    fn visit_binary(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error>;
    fn visit_unary(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error>;
    fn visit_call(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error>;
    fn visit_member_call(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error>;
    fn visit_cast(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error>;
    fn visit_lambda_function(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error>;

    fn visit_block_expr(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error>;

    fn visit_while(&mut self, node: StmtId, ctx: &mut Self::Context) -> Result<Self::StmtResult, Self::Error>;
    fn visit_for(&mut self, node: StmtId, ctx: &mut Self::Context) -> Result<Self::StmtResult, Self::Error>;
    fn visit_assignment(&mut self, node: StmtId, ctx: &mut Self::Context) -> Result<Self::StmtResult, Self::Error>;
    fn visit_variable(&mut self, node: StmtId, ctx: &mut Self::Context) -> Result<Self::StmtResult, Self::Error>;
    fn visit_return(&mut self, expr: StmtId, ctx: &mut Self::Context) -> Result<Self::StmtResult, Self::Error>;
    fn visit_intrinsic_stmt(&mut self, node: StmtId, ctx: &mut Self::Context) -> Result<Self::StmtResult, Self::Error>;
    fn visit_match(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error>;
    fn visit_parentheses(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error>;

    fn visit_impl(&mut self, node: DefId, ctx: &mut Self::Context) -> Result<Self::DefinitionResult, Self::Error>;
    fn visit_trait_impl(&mut self, node: DefId, ctx: &mut Self::Context) -> Result<Self::DefinitionResult, Self::Error>;
    fn visit_trait(&mut self, node: DefId, ctx: &mut Self::Context) -> Result<Self::DefinitionResult, Self::Error>;
    fn visit_function(&mut self, node: DefId, ctx: &mut Self::Context) -> Result<Self::DefinitionResult, Self::Error>;
    fn visit_struct(&mut self, node: DefId, ctx: &mut Self::Context) -> Result<Self::DefinitionResult, Self::Error>;
    fn visit_if_expr(&mut self, node: ExprId, ctx: &mut Self::Context) -> std::result::Result<Self::ExprResult, Self::Error>;
    fn visit_type_alias(&mut self, node: DefId, ctx: &mut Self::Context) -> Result<Self::DefinitionResult, Self::Error>;
    fn visit_const(&mut self, node: DefId, ctx: &mut Self::Context) -> Result<Self::DefinitionResult, Self::Error>;
    fn visit_tuple(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error>;
    fn visit_tuple_access(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error>;
}

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;
    use psy_common::FileId;

    use super::*;

    #[derive(Default)]
    struct RecordingVisitor {
        visited: Vec<&'static str>,
    }

    impl AstVisitor<u32, ()> for RecordingVisitor {
        type Expr = ExprNode<u32>;
        type Stmt = StmtNode;
        type Definition = DefinitionNode;
        type ExprResult = ();
        type StmtResult = ();
        type DefinitionResult = ();
        type Context = DefaultVisitorContext<'static, u32, ()>;
        type Error = psy_common::Error;

        fn visit_use(&mut self, _: DefId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("use"); Ok(()) }
        fn visit_path(&mut self, _: ExprId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("path"); Ok(()) }
        fn visit_index_access(&mut self, _: ExprId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("index"); Ok(()) }
        fn visit_member_access(&mut self, _: ExprId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("member"); Ok(()) }
        fn visit_intrinsic_expr(&mut self, _: ExprId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("intrinsic_expr"); Ok(()) }
        fn visit_value(&mut self, _: ExprId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("value"); Ok(()) }
        fn visit_binary(&mut self, _: ExprId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("binary"); Ok(()) }
        fn visit_unary(&mut self, _: ExprId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("unary"); Ok(()) }
        fn visit_call(&mut self, _: ExprId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("call"); Ok(()) }
        fn visit_member_call(&mut self, _: ExprId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("member_call"); Ok(()) }
        fn visit_cast(&mut self, _: ExprId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("cast"); Ok(()) }
        fn visit_lambda_function(&mut self, _: ExprId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("lambda"); Ok(()) }
        fn visit_block_expr(&mut self, _: ExprId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("block"); Ok(()) }
        fn visit_while(&mut self, _: StmtId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("while"); Ok(()) }
        fn visit_for(&mut self, _: StmtId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("for"); Ok(()) }
        fn visit_assignment(&mut self, _: StmtId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("assign"); Ok(()) }
        fn visit_variable(&mut self, _: StmtId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("var"); Ok(()) }
        fn visit_return(&mut self, _: StmtId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("return"); Ok(()) }
        fn visit_intrinsic_stmt(&mut self, _: StmtId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("intrinsic_stmt"); Ok(()) }
        fn visit_match(&mut self, _: ExprId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("match"); Ok(()) }
        fn visit_parentheses(&mut self, _: ExprId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("parens"); Ok(()) }
        fn visit_impl(&mut self, _: DefId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("impl"); Ok(()) }
        fn visit_trait_impl(&mut self, _: DefId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("trait_impl"); Ok(()) }
        fn visit_trait(&mut self, _: DefId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("trait"); Ok(()) }
        fn visit_function(&mut self, _: DefId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("fn"); Ok(()) }
        fn visit_struct(&mut self, _: DefId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("struct"); Ok(()) }
        fn visit_if_expr(&mut self, _: ExprId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("if"); Ok(()) }
        fn visit_type_alias(&mut self, _: DefId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("type_alias"); Ok(()) }
        fn visit_const(&mut self, _: DefId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("const"); Ok(()) }
        fn visit_tuple(&mut self, _: ExprId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("tuple"); Ok(()) }
        fn visit_tuple_access(&mut self, _: ExprId, _: &mut Self::Context) -> Result<(), Self::Error> { self.visited.push("tuple_access"); Ok(()) }
    }

    #[test]
    fn visitor_dispatches_every_program_definition_stmt_and_expr_variant() {
        let loc = Location::default();
        let ident = Identifier::new(IdentId(1), loc);
        let program = Box::leak(Box::new(Program::<u32>::new()));

        let e0 = program.exprs.alloc_item(ExprNode::Value(ValueNode::Felt(1, loc)));
        let expr_ids = vec![
            program.exprs.alloc_item(ExprNode::Path(PathNode::from_target(UncheckedType::Unknown))),
            e0,
            program.exprs.alloc_item(ExprNode::Binary(BinaryNode::new(e0, BinaryOperator::Add, e0, loc))),
            program.exprs.alloc_item(ExprNode::Unary(UnaryNode { operator: UnaryOperator::Not, rhs: e0, location: loc })),
            program.exprs.alloc_item(ExprNode::Call(CallNode { callee: e0, generic_parameters: vec![], args: vec![], location: loc })),
            program.exprs.alloc_item(ExprNode::MemberCall(MemberCallNode { receiver: e0, callee: e0, generic_parameters: vec![], args: vec![], location: loc })),
            program.exprs.alloc_item(ExprNode::Cast(CastNode::new(e0, UncheckedType::Unknown, loc))),
            program.exprs.alloc_item(ExprNode::IndexAccess(IndexAccessNode { target: e0, index: e0, location: loc })),
            program.exprs.alloc_item(ExprNode::MemberAccess(MemberAccessNode { target: e0, field: ident, generic_parameters: vec![], location: loc })),
            program.exprs.alloc_item(ExprNode::Intrinsic(IntrinsicExprNode::GetUserId { location: loc })),
            program.exprs.alloc_item(ExprNode::LambdaFunction(LambdaFunctionNode { parameters: vec![], body: e0, return_type: None, location: loc })),
            program.exprs.alloc_item(ExprNode::BlockExpr(BlockExprNode { stmts: vec![], expr: None, expr_comments: vec![], location: loc })),
            program.exprs.alloc_item(ExprNode::IfExpr(IfExprNode { if_branch: Case::new(e0, e0, loc), elseif_branches: vec![], else_branch: None, location: loc })),
            program.exprs.alloc_item(ExprNode::Tuple(TupleExprNode { elements: vec![], location: loc })),
            program.exprs.alloc_item(ExprNode::TupleAccess(TupleAccessNode { target: e0, index: 0, location: loc })),
            program.exprs.alloc_item(ExprNode::Match(MatchNode { scrutinee: e0, arms: vec![], location: loc })),
            program.exprs.alloc_item(ExprNode::Parentheses(e0)),
        ];

        let use_def = program.defs.alloc_item(DefinitionNode::Use(UseNode {
            visibility: Visibility::Private, kind: ident, segments: vec![], target: None, comments: vec![], location: loc,
        }));
        let def_ids = vec![
            program.defs.alloc_item(DefinitionNode::Function(FunctionNode {
                name: ident, parameters: vec![], generic_parameters: vec![], body: None, return_type: None,
                qualifier: Qualifier { is_extern: false, is_const: false, location: loc }, visibility: Visibility::Private,
                attrs: vec![], comments: vec![], location: loc,
            })),
            program.defs.alloc_item(DefinitionNode::Struct(StructNode {
                name: ident, generic_parameters: vec![], fields: IndexMap::new(), attrs: vec![],
                visibility: Visibility::Private, comments: vec![], location: loc, is_generated: false,
            })),
            program.defs.alloc_item(DefinitionNode::Impl(ImplNode {
                generic_parameters: vec![], associated_types: IndexMap::new(), ty: UncheckedType::Unknown,
                body: vec![], attrs: vec![], comments: vec![], location: loc, is_generated: false,
            })),
            program.defs.alloc_item(DefinitionNode::TraitImpl(TraitImplNode {
                generic_parameters: vec![], associated_types: IndexMap::new(), trait_ty: UncheckedType::Unknown,
                ty: UncheckedType::Unknown, body: vec![], attrs: vec![], comments: vec![], location: loc, is_generated: false,
            })),
            program.defs.alloc_item(DefinitionNode::Trait(TraitNode {
                name: ident, associated_types: IndexMap::new(), generic_parameters: vec![], body: vec![],
                visibility: Visibility::Private, comments: vec![], location: loc,
            })),
            program.defs.alloc_item(DefinitionNode::TypeAlias(TypeAliasNode {
                name: ident, ty: UncheckedType::Unknown, visibility: Visibility::Private, comments: vec![], location: loc,
            })),
            program.defs.alloc_item(DefinitionNode::Const(ConstNode {
                name: ident, ty: UncheckedType::Unknown, value: e0, visibility: Visibility::Private, comments: vec![], location: loc,
            })),
            use_def,
        ];

        let stmt_ids = vec![
            program.stmts.alloc_item(StmtNode::While(WhileNode { predicate: e0, body: e0, comments: vec![], location: loc })),
            program.stmts.alloc_item(StmtNode::For(ForNode { variable: ident, start: e0, end: e0, body: e0, comments: vec![], location: loc })),
            program.stmts.alloc_item(StmtNode::Assignment(AssignmentNode::new(e0, AssignmentOperator::Eq, e0, vec![], loc))),
            program.stmts.alloc_item(StmtNode::Variable(VariableNode {
                name: ident, ty: UncheckedType::Unknown, qualifier: TypeQualifier::new(false, loc), value: e0, comments: vec![], location: loc,
            })),
            program.stmts.alloc_item(StmtNode::Return(ReturnNode { expr_id: None, comments: vec![], location: loc })),
            program.stmts.alloc_item(StmtNode::Definition(use_def)),
            program.stmts.alloc_item(StmtNode::Expression(e0)),
            program.stmts.alloc_item(StmtNode::Intrinsic(IntrinsicStmtNode::ClearEntireTree { comments: vec![], location: loc })),
        ];

        let child = program.modules.add_node(ModuleNode {
            name: ident, file_id: FileId(0), modules: vec![], inline_modules: vec![],
            definitions: vec![use_def], visibility: Visibility::Public, comments: vec![], location: loc,
        });
        let root = program.modules.add_node(ModuleNode {
            name: ident, file_id: FileId(0), modules: vec![], inline_modules: vec![],
            definitions: def_ids, visibility: Visibility::Public, comments: vec![], location: loc,
        });
        program.add_module_child(Some(root), child);
        program.dependency_graph.add_node(CrateId::from_module_id(root));

        let mut ctx = DefaultVisitorContext::new(program);
        let mut visitor = RecordingVisitor::default();
        visitor.visit_program(&mut ctx).unwrap();
        assert_eq!(
            visitor.visited,
            vec!["use", "fn", "struct", "impl", "trait_impl", "trait", "type_alias", "const", "use"]
        );
        assert!(ctx.node_path().is_empty());

        visitor.visited.clear();
        for stmt_id in stmt_ids {
            visitor.visit_stmt(stmt_id, &mut ctx).unwrap();
        }
        assert_eq!(visitor.visited, vec!["while", "for", "assign", "var", "return", "use", "value", "intrinsic_stmt"]);

        visitor.visited.clear();
        for expr_id in expr_ids {
            visitor.visit_expr(expr_id, &mut ctx).unwrap();
        }
        assert_eq!(
            visitor.visited,
            vec![
                "path", "value", "binary", "unary", "call", "member_call", "cast", "index", "member",
                "intrinsic_expr", "lambda", "block", "if", "tuple", "tuple_access", "match", "parens"
            ]
        );
        assert!(ctx.node_path().is_empty());
    }
}
