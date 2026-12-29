use std::fmt::Debug;

use psy_ast::{BlockExprNode, IfExprNode, *};
use psy_vm::dpn::ops::context_trait::{ContextFelt, DPNContext};

#[derive(Debug)]
pub struct Formatter<'a, F: Clone + From<u32>, C> {
    output: String,
    indent: usize,
    _marker: std::marker::PhantomData<(&'a (), F, C)>,
}

impl<'a, F: Clone + From<u32> + Debug, C> Formatter<'a, F, C> {
    pub fn new() -> Self {
        Formatter {
            output: String::new(),
            indent: 0,
            _marker: std::marker::PhantomData,
        }
    }

    fn indent(&mut self) {
        self.indent += 1;
    }

    fn dedent(&mut self) {
        if self.indent > 0 {
            self.indent -= 1;
        }
    }

    fn write_indent(&mut self) {
        for _ in 0..self.indent {
            self.output.push_str("    ");
        }
    }

    fn read_indent(&self, extra: usize) -> String {
        let mut result = String::new();
        for _ in 0..self.indent + extra {
            result.push_str("    ");
        }
        result
    }


    fn write_line(&mut self, s: &str) {
        self.write_indent();
        self.output.push_str(s);
        self.output.push('\n');
    }

    pub fn format_type(&self, node: &UncheckedType, ctx: &impl VisitorContext<F, C>) -> String {
        self.visit_unchecked_type(node, false, ctx)
    }

    fn visit_unchecked_type(&self, node: &UncheckedType, is_generic: bool, ctx: &impl VisitorContext<F, C>) -> String {
        match node {
            UncheckedType::Basic(name) => format!("{}", ctx.ident(name)),
            UncheckedType::Path(name) => self.visit_path_node(name, ctx),
            UncheckedType::Const(value, _) => match value {
                ConstValue::U32(v) => format!("{v}u32"),
                _ => value.to_string(),
            },
            UncheckedType::Generic(name, generic_parameters, _) => {
                if name == &IdentId::TYPE_ARRAY {
                    assert!(generic_parameters.len() == 2);
                    if is_generic {
                        return format!(
                            "<[{}; {}]>",
                            self.visit_unchecked_type(&generic_parameters[0], is_generic, ctx),
                            self.visit_unchecked_type(&generic_parameters[1], is_generic, ctx)
                        );
                    }
                    return format!(
                        "[{}; {}]",
                        self.visit_unchecked_type(&generic_parameters[0], is_generic, ctx),
                        self.visit_unchecked_type(&generic_parameters[1], is_generic, ctx)
                    );
                }
                if is_generic {
                    return format!(
                        "<{}{}>",
                        &ctx.ident(name),
                        self.visit_unchecked_generic_parameters(generic_parameters, ctx)
                    );
                }
                format!("{}{}", &ctx.ident(name), self.visit_unchecked_generic_parameters(generic_parameters, ctx))
            }
            UncheckedType::Array(ty, size, _) => {
                if is_generic {
                    return format!("<[{}; {}]>", self.visit_unchecked_type(ty, is_generic, ctx), size);
                }
                format!("[{}; {}]", self.visit_unchecked_type(ty, is_generic, ctx), size)
            }
            UncheckedType::Tuple(tys, _) => format!(
                "({})",
                tys.iter()
                    .map(|ty| self.visit_unchecked_type(ty, is_generic, ctx))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            UncheckedType::Unknown => "unknown".to_string(),
            UncheckedType::FunctionSignature(sig, _) => {
                let parameters = sig
                    .parameters
                    .iter()
                    .map(|p| format!("{}", self.visit_unchecked_type(&p, is_generic, ctx)))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("fn({}){}", parameters, self.visit_return_type(&sig.return_type, ctx),)
            }
            UncheckedType::TraitCast(type_path, trait_path, _) => {
                format!(
                    "<{} as {}>",
                    self.visit_unchecked_type(type_path, false, ctx),
                    self.visit_unchecked_type(trait_path, false, ctx),
                )
            }
        }
    }

    fn visit_unchecked_generic_parameters(&self, generic_parameters: &[UncheckedType], ctx: &impl VisitorContext<F, C>) -> String {
        let generic_parameters = generic_parameters
            .iter()
            .map(|p| self.visit_unchecked_type(p, false, ctx))
            .collect::<Vec<_>>();
        if generic_parameters.is_empty() {
            "".to_string()
        } else {
            format!("<{}>", generic_parameters.join(", "))
        }
    }

    fn visit_generic_parameters(&self, generic_parameters: &[GenericParameter], ctx: &impl VisitorContext<F, C>) -> String {
        let generic_parameters = generic_parameters
            .iter()
            .map(|p| {
                if p.constraints.is_empty() {
                    ctx.ident(p.name.clone()).to_string()
                } else {
                    let constraints_content = p
                        .constraints
                        .iter()
                        .map(|constraint| self.visit_unchecked_type(&constraint, false, ctx))
                        .collect::<Vec<_>>()
                        .join(" + ");
                    format!("{}: {}", ctx.ident(p.name.clone()), constraints_content)
                }
            })
            .collect::<Vec<_>>();
        if generic_parameters.is_empty() {
            "".to_string()
        } else {
            format!("<{}>", generic_parameters.join(", "))
        }
    }

    fn visit_path_node(&self, node: &PathNode, ctx: &impl VisitorContext<F, C>) -> String {
        // Non-terminal path components (root, segments) that carry generic
        // args must emit turbofish `name::<T>` in type paths so the
        // formatter round-trips through parse_path_ty. In expression paths
        // (!is_ty) they render as `<name<T>>` trait-cast segments via
        // visit_unchecked_type(is_generic=true).
        let render_segment = |ty: &UncheckedType| -> String {
            match ty {
                UncheckedType::Generic(name, params, _) if node.is_ty => {
                    format!("{}::{}", ctx.ident(name), self.visit_unchecked_generic_parameters(params, ctx))
                }
                _ => self.visit_unchecked_type(ty, !node.is_ty, ctx),
            }
        };

        let mut path = node.root.as_ref().map(|r| vec![render_segment(r)]).unwrap_or_default();
        path.extend(node.segments.iter().map(|s| render_segment(s)));
        path.extend_from_slice(&[self.visit_unchecked_type(&node.target, !node.is_ty, ctx)]);

        format!("{}", path.join("::"))
    }

    fn visit_comments(&self, comments: &[Comment]) -> String {
        comments
            .iter()
            .map(|comment| format!("{}\n{}", comment.content(), self.read_indent(0)))
            .collect::<String>()
    }

    fn visit_visibility(&self, visibility: &Visibility) -> String {
        match visibility {
            Visibility::Public => "pub ".to_string(),
            Visibility::Private => "".to_string(),
        }
    }

    fn visit_qualifier(&self, qualifier: &Qualifier) -> String {
        format!(
            "{}{}",
            if qualifier.is_extern { "extern " } else { "" },
            if qualifier.is_const { "const " } else { "" }
        )
    }

    fn visit_type_qualifier(&self, qualifier: &TypeQualifier) -> String {
        format!("{}", if qualifier.is_mutable { "mut " } else { "" })
    }

    fn visit_return_type(&self, return_type: &Option<UncheckedType>, ctx: &impl VisitorContext<F, C>) -> String {
        if let Some(ret) = return_type {
            format!(" -> {}", self.visit_unchecked_type(&ret, false, ctx))
        } else {
            "".to_string()
        }
    }

    fn visit_attr(&self, attrs: &[AttrNode], ctx: &impl VisitorContext<F, C>) -> String {
        attrs
            .iter()
            .map(|attr| {
                let attr_name = attr
                    .path
                    .iter()
                    .chain(std::iter::once(&attr.name))
                    .map(|segment| ctx.ident(segment).to_string())
                    .collect::<Vec<_>>()
                    .join("::");
                if !attr.properties.is_empty() {
                    format!(
                        "#[{}({})]\n{}",
                        attr_name,
                        attr.properties.iter().map(|p| ctx.ident(p).to_string()).collect::<Vec<_>>().join(", "),
                        self.read_indent(0)
                    )
                } else {
                    format!("#[{}]\n{}", attr_name, self.read_indent(0))
                }
            })
            .collect::<String>()
    }

    pub fn get_output(&self) -> &str {
        &self.output
    }
}

impl<'a, F: ContextFelt + From<u32> + Debug + 'static, C: DPNContext<F>> AstVisitor<F, C> for Formatter<'a, F, C> {
    type ExprResult = String;
    type StmtResult = String;
    type Context = DefaultVisitorContext<'a, F, C>;
    type Error = psy_common::Error;
    type Expr = ExprNode<F>;
    type Stmt = StmtNode;
    type Definition = DefinitionNode;
    type DefinitionResult = String;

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
                let definition_result = self.visit_definition(def_id, ctx)?;
                if definition_result.is_empty() {
                    String::new()
                } else {
                    format!("{}\n", definition_result)
                }
            }
            NodeType::ExpressionStmt => {
                let expr_id = ctx.statement(stmt_id).as_expression().unwrap().clone();
                format!("{};", Self::StmtResult::from(self.visit_expr(expr_id, ctx)?))
            }
            NodeType::IntrinsicStmt => self.visit_intrinsic_stmt(stmt_id, ctx)?,
            _ => unreachable!(),
        };
        ctx.pop_node_id();
        Ok(res)
    }

    fn visit_use(&mut self, def_id: DefId, ctx: &mut Self::Context) -> Result<Self::DefinitionResult, Self::Error> {
        let u = ctx.definition(def_id).as_use().cloned().unwrap();

        let mut path = vec![ctx.ident(u.kind).to_string()];
        let segments = u.segments.iter().map(|&s| ctx.ident(s).to_string()).collect::<Vec<_>>();
        path.extend(segments);
        let target = u.target.map(|t| ctx.ident(t).to_string()).unwrap_or("*".to_string());

        Ok(format!(
            "{}{}use {}::{};",
            self.visit_comments(&u.comments),
            self.visit_visibility(&u.visibility),
            path.join("::"),
            target
        ))
    }

    fn visit_path(&mut self, expr_id: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error> {
        let node = ctx.expression(expr_id).as_path().unwrap();
        Ok(self.visit_path_node(node, ctx))
    }

    fn visit_index_access(&mut self, expr_id: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error> {
        let &IndexAccessNode {
            target: value,
            index,
            location: ref _location,
        } = ctx.expression(expr_id).as_index_access().unwrap();
        Ok(format!("{}[{}]", self.visit_expr(value, ctx)?, self.visit_expr(index, ctx)?))
    }

    fn visit_member_access(&mut self, expr_id: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error> {
        let &MemberAccessNode {
            target: value,
            field,
            ref generic_parameters,
            location: ref _location,
        } = ctx.expression(expr_id).as_member_access().unwrap();
        let generics = if generic_parameters.is_empty() {
            String::new()
        } else {
            format!("::{}", self.visit_unchecked_generic_parameters(generic_parameters, ctx))
        };
        Ok(format!("{}.{}{}", self.visit_expr(value, ctx)?, ctx.ident(field), generics))
    }

    fn visit_value(&mut self, expr_id: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error> {
        // TODO: remove clone
        let node = ctx.expression(expr_id).as_value().unwrap().clone();
        Ok(match node {
            ValueNode::Felt(f, _) => format!("{:?}", f),
            ValueNode::IntLiteral(n, _) => n.to_string(),
            ValueNode::Bool(b, _) => format!("{:?}", b),
            // Narrow widths zero-pad the high limbs, so the 8-limb display is
            // value-preserving for every width.
            ValueNode::Uint(u, width, _) => {
                let words: [u64; 4] = std::array::from_fn(|index| u64::from(u[2 * index]) | (u64::from(u[2 * index + 1]) << 32));
                format!("{}{}", ruint::Uint::<256, 4>::from_limbs(words), width.name())
            }
            ValueNode::Array(_, values, _) => format!(
                "[{}]",
                values
                    // TODO: remove clone
                    .clone()
                    .into_iter()
                    .map(|v| {
                        self.indent();
                        let res = self.visit_expr(v, ctx);
                        self.dedent();
                        res
                    })
                    .collect::<Result<Vec<_>, Self::Error>>()?
                    .join(", ")
            ),
            ValueNode::ArrayRepeat(value, size, _) => format!("[{}; {}]", self.visit_expr(value, ctx)?, size),
            ValueNode::Struct(name, generic_parameters, field_values, _location) => {
                let name = self.visit_path(name, ctx)?;

                self.indent();
                let field_names = field_values
                    .iter()
                    .map(|(field_name, _)| ctx.ident(field_name).to_string())
                    .collect::<Vec<_>>();
                let field_values = field_values
                    .iter()
                    .map(|(_, field_expr)| -> Result<Self::ExprResult, Self::Error> { self.visit_expr(*field_expr, ctx) })
                    .collect::<Result<Vec<String>, Self::Error>>()?;
                let fiels_content = field_names
                    .iter()
                    .zip(field_values.iter())
                    .map(|(field_name, field_value)| format!("{}{}: {},\n", self.read_indent(0), field_name, field_value))
                    .collect::<String>();
                self.dedent();
                let generic_parameters = self.visit_unchecked_generic_parameters(&generic_parameters, ctx);

                format!("{}{} {{\n{}{}}}", name, generic_parameters, fiels_content, self.read_indent(0),)
            }
        })
    }

    fn visit_binary(&mut self, expr_id: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error> {
        let &BinaryNode {
            lhs,
            operator,
            rhs,
            location: ref _location,
        } = ctx.expression(expr_id).as_binary().unwrap();
        Ok(format!("{} {} {}", self.visit_expr(lhs, ctx)?, operator, self.visit_expr(rhs, ctx)?))
    }

    fn visit_unary(&mut self, expr_id: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error> {
        let &UnaryNode {
            operator,
            rhs,
            location: ref _location,
        } = ctx.expression(expr_id).as_unary().unwrap();
        Ok(format!("{}{}", operator, self.visit_expr(rhs, ctx)?))
    }

    fn visit_call(&mut self, expr_id: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error> {
        let &CallNode {
            callee: variable,
            ref args,
            ref generic_parameters,
            location: ref _location,
        } = ctx.expression(expr_id).as_call().unwrap();

        let generic_parameters_content = self.visit_unchecked_generic_parameters(generic_parameters, ctx);
        let args = args
            // TOOD: remove clone
            .clone()
            .iter()
            .map(|&arg| self.visit_expr(arg, ctx))
            .collect::<Result<Vec<_>, Self::Error>>()?
            .join(", ");
        Ok(format!(
            "{}{}({})",
            self.visit_expr(variable, ctx)?,
            if generic_parameters_content.is_empty() {
                "".to_string()
            } else {
                format!("::{}", generic_parameters_content)
            },
            args
        ))
    }

    fn visit_member_call(&mut self, expr_id: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error> {
        let &MemberCallNode {
            callee: variable,
            ref args,
            ref generic_parameters,
            ..
        } = ctx.expression(expr_id).as_member_call().unwrap();
        let generic_parameters_content = self.visit_unchecked_generic_parameters(generic_parameters, ctx);
        let generic_parameters_content = if generic_parameters_content.is_empty() {
            String::new()
        } else {
            format!("::{generic_parameters_content}")
        };
        let args = args
            // TOOD: remove clone
            .clone()
            .iter()
            .map(|&arg| self.visit_expr(arg, ctx))
            .collect::<Result<Vec<_>, Self::Error>>()?
            .join(", ");
        Ok(format!(
            "{}{}({})",
            self.visit_expr(variable, ctx)?,
            if generic_parameters_content.is_empty() {
                "".to_string()
            } else {
                generic_parameters_content
            },
            args
        ))
    }

    fn visit_cast(&mut self, expr_id: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error> {
        let &CastNode {
            value,
            ref target_type,
            location: ref _location,
        } = ctx.expression(expr_id).as_cast().unwrap();
        // TODO: remove clone
        let target_type = target_type.clone();
        Ok(format!(
            "{} as {}",
            self.visit_expr(value, ctx)?,
            self.visit_unchecked_type(&target_type, false, ctx)
        ))
    }

    fn visit_while(&mut self, stmt_id: StmtId, ctx: &mut Self::Context) -> Result<Self::StmtResult, Self::Error> {
        let &WhileNode {
            predicate,
            body,
            ref comments,
            location: ref _location,
        } = ctx.statement(stmt_id).as_while().unwrap();
        let comments_content = self.visit_comments(comments);
        let s = format!("while {} ", self.visit_expr(predicate, ctx)?);
        let block = self.visit_block_expr(body, ctx)?;
        Ok(format!("{}{}{}", comments_content, s, block))
    }

    fn visit_assignment(&mut self, stmt_id: StmtId, ctx: &mut Self::Context) -> Result<Self::StmtResult, Self::Error> {
        let &AssignmentNode {
            target,
            operator,
            value,
            ref comments,
            location: ref _location,
        } = ctx.statement(stmt_id).as_assignment().unwrap();
        let s = format!(
            "{}{} {} {};",
            self.visit_comments(comments),
            self.visit_expr(target, ctx)?,
            operator,
            self.visit_expr(value, ctx)?
        );
        Ok(s)
    }

    fn visit_variable(&mut self, stmt_id: StmtId, ctx: &mut Self::Context) -> Result<Self::StmtResult, Self::Error> {
        let comments_content = self.visit_comments(&ctx.statement(stmt_id).as_variable().unwrap().comments);
        let var_type = self.visit_unchecked_type(&ctx.statement(stmt_id).as_variable().unwrap().ty.clone(), false, ctx);

        let type_content = if var_type == "unknown" {
            "".to_string()
        } else {
            format!(": {}", var_type)
        };

        let s = format!(
            "{}let {}{}{} = {};",
            comments_content,
            self.visit_type_qualifier(&ctx.statement(stmt_id).as_variable().unwrap().qualifier),
            // TODO: remove to_owned
            ctx.ident(ctx.statement(stmt_id).as_variable().unwrap().name.id).to_owned(),
            type_content,
            self.visit_expr(ctx.statement(stmt_id).as_variable().unwrap().value, ctx)?
        );
        Ok(s)
    }

    fn visit_return(&mut self, stmt_id: StmtId, ctx: &mut Self::Context) -> Result<Self::StmtResult, Self::Error> {
        let ReturnNode {
            expr_id,
            comments,
            location: ref _location,
        } = ctx.statement(stmt_id).as_return().unwrap();

        Ok(format!(
            "{}return{};",
            self.visit_comments(&comments),
            if let Some(ret) = expr_id {
                format!(" {}", self.visit_expr(ret.clone(), ctx)?)
            } else {
                "".to_string()
            }
        ))
    }

    fn visit_impl(&mut self, def_id: DefId, ctx: &mut Self::Context) -> Result<Self::StmtResult, Self::Error> {
        let ImplNode {
            associated_types,
            generic_parameters,
            ty,
            body,
            attrs,
            comments,
            location: _location,
            is_generated,
        } = ctx.definition(def_id).as_impl().unwrap();
        // skip #[derive(Storage)]
        if *is_generated {
            return Ok(Default::default());
        }
        let comments_content = self.visit_comments(&comments);
        let attrs_content = self.visit_attr(&attrs, ctx);

        let generic_parameters = self.visit_generic_parameters(&generic_parameters, ctx);
        let struct_name = self.visit_unchecked_type(&ty, false, ctx);
        self.indent();
        let associated_types = associated_types
            .iter()
            .map(|(name, ty)| {
                format!(
                    "{}{}{}type {} = {};\n",
                    self.read_indent(0),
                    self.visit_comments(&ty.comments),
                    self.visit_visibility(&ty.visibility),
                    ctx.ident(name.clone()),
                    self.visit_unchecked_type(&ty.ty, false, ctx)
                )
            })
            .collect::<String>();
        // TODO: remove clone
        let mut funcs_content = String::new();
        for func in body.clone() {
            let func_content = self.visit_function(func, ctx)?;
            funcs_content.push_str(&format!("{}{}\n", self.read_indent(0), func_content));
        }
        self.dedent();

        Ok(format!(
            "{}{}impl{} {} {{\n{}{}{}}}",
            comments_content,
            attrs_content,
            generic_parameters,
            struct_name,
            associated_types,
            funcs_content,
            self.read_indent(0),
        ))
    }

    fn visit_function(&mut self, def_id: DefId, ctx: &mut Self::Context) -> Result<Self::DefinitionResult, Self::Error> {
        let FunctionNode {
            name,
            parameters,
            generic_parameters,
            body,
            return_type,
            qualifier,
            visibility,
            comments,
            attrs,
            location: _location,
        } = ctx.definition(def_id).as_function().unwrap();
        let comments_content = self.visit_comments(&comments);
        let attrs_content = self.visit_attr(&attrs, ctx);
        let parameters = parameters
            .iter()
            .map(|p| {
                format!(
                    "{}{}: {}",
                    self.visit_type_qualifier(&p.qualifier),
                    &ctx.ident(p.name),
                    self.visit_unchecked_type(&p.ty, false, ctx)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let s = format!(
            "{}{}fn {}{}({}){} ",
            self.visit_visibility(&visibility),
            self.visit_qualifier(&qualifier),
            ctx.ident(name),
            self.visit_generic_parameters(&generic_parameters, ctx),
            parameters,
            self.visit_return_type(&return_type, ctx),
        );
        let block = match body {
            Some(body) => self.visit_block_expr(body.clone(), ctx)?,
            None => "{ }".to_string(),
        };
        Ok(format!("{}{}{}{}", comments_content, attrs_content, s, block))
    }

    fn visit_struct(&mut self, def_id: DefId, ctx: &mut Self::Context) -> Result<Self::DefinitionResult, Self::Error> {
        let StructNode {
            name,
            fields,
            generic_parameters,
            attrs,
            visibility,
            comments,
            location: _location,
            is_generated,
        } = ctx.definition(def_id).as_struct().unwrap();
        if *is_generated {
            return Ok(Default::default());
        }
        let comments_content = self.visit_comments(&comments);

        let attrs_content = self.visit_attr(&attrs, ctx);
        self.indent();
        let fiels_content = fields
            .iter()
            .map(|(field_name, field)| {
                format!(
                    "{}{}{}{}{}: {},\n",
                    self.read_indent(0),
                    self.visit_comments(&field.comments),
                    self.visit_attr(&field.attrs, ctx),
                    self.visit_visibility(&field.visibility),
                    ctx.ident(field_name),
                    self.visit_unchecked_type(&field.ty, false, ctx)
                )
            })
            .collect::<String>();
        self.dedent();

        let generic_parameter_content = self.visit_generic_parameters(&generic_parameters, ctx);
        Ok(format!(
            "{}{}{}struct {}{} {{\n{}{}}}",
            comments_content,
            attrs_content,
            self.visit_visibility(&visibility),
            &ctx.ident(name),
            generic_parameter_content,
            fiels_content,
            self.read_indent(0),
        ))
    }

    fn visit_trait(&mut self, def_id: DefId, ctx: &mut Self::Context) -> Result<Self::DefinitionResult, Self::Error> {
        let TraitNode {
            associated_types,
            name,
            generic_parameters,
            body,
            visibility,
            comments,
            location: _location,
        } = ctx.definition(def_id).as_trait().cloned().unwrap();
        let comments_content = self.visit_comments(&comments);

        let trait_name = ctx.ident(name).to_string();

        let generic_parameters = self.visit_generic_parameters(&generic_parameters, ctx);

        self.indent();
        let associated_types = associated_types
            .iter()
            .map(|(name, ty)| {
                let comments_content = self.visit_comments(&ty.comments);
                if ty.constraints.is_empty() {
                    format!(
                        "{}{}{}type {};\n",
                        self.read_indent(0),
                        comments_content,
                        self.visit_visibility(&ty.visibility),
                        ctx.ident(name.clone()),
                    )
                } else {
                    let constraints_content = ty
                        .constraints
                        .iter()
                        .map(|constraint| self.visit_unchecked_type(&constraint, false, ctx))
                        .collect::<Vec<_>>()
                        .join(" + ");

                    format!(
                        "{}{}{}type {}: {};\n",
                        self.read_indent(0),
                        comments_content,
                        self.visit_visibility(&ty.visibility),
                        ctx.ident(name.clone()),
                        constraints_content
                    )
                }
            })
            .collect::<Vec<_>>()
            .join("");

        let body_content = body
            .iter()
            .map(|func| -> Result<String, Self::Error> {
                let func = ctx.definition(func.clone()).as_function().cloned().unwrap();
                let func_comments_content = self.visit_comments(&func.comments);
                let func_attrs_content = self.visit_attr(&func.attrs, ctx);
                let func_name = ctx.ident(func.name).to_string();
                let func_generics = self.visit_generic_parameters(&func.generic_parameters, ctx);
                let parameters = func
                    .parameters
                    .iter()
                    .map(|p| {
                        format!(
                            "{}{}: {}",
                            self.visit_type_qualifier(&p.qualifier),
                            &ctx.ident(p.name),
                            self.visit_unchecked_type(&p.ty, false, ctx)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let func_body_content = match func.body {
                    Some(body) => format!(" {}", self.visit_block_expr(body.clone(), ctx)?),
                    None => ";".to_string(),
                };
                let func_content = format!(
                    "{}{}{}{}{}fn {}{}({}){}{}\n",
                    self.read_indent(0),
                    func_comments_content,
                    func_attrs_content,
                    self.visit_visibility(&func.visibility),
                    self.visit_qualifier(&func.qualifier),
                    func_name,
                    func_generics,
                    parameters,
                    self.visit_return_type(&func.return_type, ctx),
                    func_body_content,
                );
                Ok(func_content)
            })
            .collect::<Result<String, Self::Error>>()?;
        self.dedent();

        Ok(format!(
            "{}{}trait {}{} {{\n{}{}{}}}",
            comments_content,
            self.visit_visibility(&visibility),
            trait_name,
            generic_parameters,
            if associated_types.is_empty() {
                "".to_string()
            } else {
                format!("{}\n", associated_types)
            },
            body_content,
            self.read_indent(0),
        ))
    }

    fn visit_intrinsic_expr(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error> {
        let node = ctx.expression(node).as_intrinsic().cloned().unwrap();
        match node {
            IntrinsicExprNode::GetUserId { .. } => Ok("__ctx_get_user_id()".to_string()),
            IntrinsicExprNode::GetContractId { .. } => Ok("__ctx_get_contract_id()".to_string()),
            IntrinsicExprNode::GetContractDeployer { contract_id, .. } => {
                Ok(format!("__ctx_get_contract_deployer({})", self.visit_expr(contract_id.clone(), ctx)?))
            }
            IntrinsicExprNode::GetContractStateTreeHeight { contract_id, .. } => Ok(format!(
                "__ctx_get_contract_state_tree_height({})",
                self.visit_expr(contract_id.clone(), ctx)?
            )),
            IntrinsicExprNode::GetCallerContractId { .. } => Ok("__ctx_get_caller_contract_id()".to_string()),
            IntrinsicExprNode::GetUserBalance { .. } => Ok("__ctx_get_user_balance()".to_string()),
            IntrinsicExprNode::GetLastNonce { .. } => Ok("__ctx_get_last_nonce()".to_string()),
            IntrinsicExprNode::GetCheckpointId { .. } => Ok("__ctx_get_checkpoint_id()".to_string()),
            IntrinsicExprNode::GetUserPublicKeyHash { .. } => Ok("__ctx_get_user_public_key_hash()".to_string()),
            IntrinsicExprNode::GetSessionProofTreeRoot { .. } => Ok("__ctx_get_session_proof_tree_root()".to_string()),
            IntrinsicExprNode::GetStateHashAt { slot_index, .. } => {
                Ok(format!("__ctx_get_state_hash_at({})", self.visit_expr(slot_index.clone(), ctx)?))
            }
            IntrinsicExprNode::ImtGet {
                key, base_offset, capacity, ..
            } => Ok(format!(
                "__imt_get({}, {}, {})",
                self.visit_expr(key.clone(), ctx)?,
                self.visit_expr(base_offset.clone(), ctx)?,
                self.visit_expr(capacity.clone(), ctx)?
            )),
            IntrinsicExprNode::ImtGetOtherUser {
                contract_state_tree_height,
                user_id,
                contract_id,
                key,
                base_offset,
                capacity,
                ..
            } => Ok(format!(
                "__imt_get_other_user({}, {}, {}, {}, {}, {})",
                self.visit_expr(contract_state_tree_height.clone(), ctx)?,
                self.visit_expr(user_id.clone(), ctx)?,
                self.visit_expr(contract_id.clone(), ctx)?,
                self.visit_expr(key.clone(), ctx)?,
                self.visit_expr(base_offset.clone(), ctx)?,
                self.visit_expr(capacity.clone(), ctx)?,
            )),
            IntrinsicExprNode::GetOtherContractStateHashAt {
                contract_state_tree_height,
                contract_id,
                slot_index,
                ..
            } => Ok(format!(
                "__ctx_get_other_contract_state_hash_at({}, {}, {})",
                self.visit_expr(contract_state_tree_height.clone(), ctx)?,
                self.visit_expr(contract_id.clone(), ctx)?,
                self.visit_expr(slot_index.clone(), ctx)?
            )),
            IntrinsicExprNode::GetOtherUserContractStateHashAt {
                contract_state_tree_height,
                user_id,
                contract_id,
                slot_index,
                ..
            } => Ok(format!(
                "__ctx_get_other_user_contract_state_hash_at({}, {}, {}, {})",
                self.visit_expr(contract_state_tree_height.clone(), ctx)?,
                self.visit_expr(user_id.clone(), ctx)?,
                self.visit_expr(contract_id.clone(), ctx)?,
                self.visit_expr(slot_index.clone(), ctx)?
            )),
            IntrinsicExprNode::GetOtherUserContractStateHashAtCheckpoint {
                checkpoint_id,
                contract_state_tree_height,
                user_id,
                contract_id,
                slot_index,
                ..
            } => Ok(format!(
                "__ctx_get_other_user_contract_state_hash_at_checkpoint({}, {}, {}, {}, {})",
                self.visit_expr(checkpoint_id.clone(), ctx)?,
                self.visit_expr(contract_state_tree_height.clone(), ctx)?,
                self.visit_expr(user_id.clone(), ctx)?,
                self.visit_expr(contract_id.clone(), ctx)?,
                self.visit_expr(slot_index.clone(), ctx)?
            )),
            IntrinsicExprNode::CSetStateHashAt { slot_index, new_value, .. } => Ok(format!(
                "__ctx_set_state_hash_at({}, {})",
                self.visit_expr(slot_index.clone(), ctx)?,
                self.visit_expr(new_value.clone(), ctx)?
            )),
            IntrinsicExprNode::ImtSet {
                key,
                new_value,
                base_offset,
                capacity,
                ..
            } => Ok(format!(
                "__imt_set({}, {}, {}, {})",
                self.visit_expr(key.clone(), ctx)?,
                self.visit_expr(new_value.clone(), ctx)?,
                self.visit_expr(base_offset.clone(), ctx)?,
                self.visit_expr(capacity.clone(), ctx)?
            )),
            IntrinsicExprNode::ImtContains {
                key, base_offset, capacity, ..
            } => Ok(format!(
                "__imt_contains({}, {}, {})",
                self.visit_expr(key.clone(), ctx)?,
                self.visit_expr(base_offset.clone(), ctx)?,
                self.visit_expr(capacity.clone(), ctx)?
            )),
            IntrinsicExprNode::ImtContainsOtherUser {
                contract_state_tree_height,
                user_id,
                contract_id,
                key,
                base_offset,
                capacity,
                ..
            } => Ok(format!(
                "__imt_contains_other_user({}, {}, {}, {}, {}, {})",
                self.visit_expr(contract_state_tree_height.clone(), ctx)?,
                self.visit_expr(user_id.clone(), ctx)?,
                self.visit_expr(contract_id.clone(), ctx)?,
                self.visit_expr(key.clone(), ctx)?,
                self.visit_expr(base_offset.clone(), ctx)?,
                self.visit_expr(capacity.clone(), ctx)?
            )),
            IntrinsicExprNode::MemTransmute { data, target_type, .. } => Ok(format!(
                "__mem_transmute::<{}>({})",
                self.visit_unchecked_type(&target_type, false, ctx),
                self.visit_expr(data, ctx)?,
            )),
            IntrinsicExprNode::MemSizeOf { query_type: ty, .. } => Ok(format!("__mem_size_of::<{}>()", self.visit_unchecked_type(&ty, false, ctx))),
            IntrinsicExprNode::StorageRead {
                contract_state_tree_height,
                user_id,
                contract_id,
                offset,
                ..
            } => Ok(format!(
                "__storage_read({}, {}, {}, {})",
                self.visit_expr(contract_state_tree_height, ctx)?,
                self.visit_expr(user_id, ctx)?,
                self.visit_expr(contract_id, ctx)?,
                self.visit_expr(offset, ctx)?
            )),
            IntrinsicExprNode::StorageReadRange {
                contract_state_tree_height,
                user_id,
                contract_id,
                offset,
                length,
                ..
            } => Ok(format!(
                "__storage_read_range({}, {}, {}, {}, {})",
                self.visit_expr(contract_state_tree_height, ctx)?,
                self.visit_expr(user_id, ctx)?,
                self.visit_expr(contract_id, ctx)?,
                self.visit_expr(offset, ctx)?,
                self.visit_expr(length, ctx)?
            )),
            IntrinsicExprNode::StorageWrite { offset, value, .. } => Ok(format!(
                "__storage_write({}, {})",
                self.visit_expr(offset, ctx)?,
                self.visit_expr(value, ctx)?
            )),
            IntrinsicExprNode::StorageWriteRange { offset, values, .. } => Ok(format!(
                "__storage_write_range({}, {})",
                self.visit_expr(offset, ctx)?,
                self.visit_expr(values, ctx)?
            )),
            IntrinsicExprNode::Hash { data, .. } => Ok(format!("hash({})", self.visit_expr(data, ctx)?,)),
            IntrinsicExprNode::Keccak256 { data, .. } => Ok(format!("keccak256({})", self.visit_expr(data, ctx)?,)),
            IntrinsicExprNode::HashTwoToOne { left, right, .. } => Ok(format!(
                "hash_two_to_one({}, {})",
                self.visit_expr(left, ctx)?,
                self.visit_expr(right, ctx)?
            )),
            IntrinsicExprNode::InvokeSync {
                contract_id,
                method_id,
                inputs,
                return_type,
                ..
            } => Ok(format!(
                "__invoke_sync::<{}>({}, {}, {})",
                self.visit_unchecked_type(&return_type, false, ctx),
                self.visit_expr(contract_id, ctx)?,
                self.visit_expr(method_id, ctx)?,
                self.visit_expr(inputs, ctx)?,
            )),
            IntrinsicExprNode::InvokeDeferred {
                contract_id,
                method_id,
                inputs,
                ..
            } => Ok(format!(
                "__invoke_deferred({}, {}, {})",
                self.visit_expr(contract_id, ctx)?,
                self.visit_expr(method_id, ctx)?,
                self.visit_expr(inputs, ctx)?,
            )),
            IntrinsicExprNode::Secp256k1Verify { pub_key, msg, sig, .. } => Ok(format!(
                "__secp256k1_verify({}, {}, {})",
                self.visit_expr(pub_key, ctx)?,
                self.visit_expr(msg, ctx)?,
                self.visit_expr(sig, ctx)?,
            )),
            IntrinsicExprNode::GetCheckpointStats { checkpoint_id, .. } => {
                Ok(format!("__ctx_get_checkpoint_stats({})", self.visit_expr(checkpoint_id, ctx)?))
            }
            IntrinsicExprNode::GetRegisterUsersRoot { checkpoint_id, .. } => {
                Ok(format!("__ctx_get_register_users_root({})", self.visit_expr(checkpoint_id, ctx)?))
            }
            IntrinsicExprNode::GetGutasRoot { checkpoint_id, .. } => Ok(format!("__ctx_get_gutas_root({})", self.visit_expr(checkpoint_id, ctx)?)),
            IntrinsicExprNode::GetCheckpointUserTreeRoot { checkpoint_id, .. } => {
                Ok(format!("__ctx_get_checkpoint_user_tree_root({})", self.visit_expr(checkpoint_id, ctx)?))
            }
            IntrinsicExprNode::GetCheckpointContractTreeRoot { checkpoint_id, .. } => Ok(format!(
                "__ctx_get_checkpoint_contract_tree_root({})",
                self.visit_expr(checkpoint_id, ctx)?
            )),
            IntrinsicExprNode::GetCheckpointDepositTreeRoot { checkpoint_id, .. } => Ok(format!(
                "__ctx_get_checkpoint_deposit_tree_root({})",
                self.visit_expr(checkpoint_id, ctx)?
            )),
            IntrinsicExprNode::GetCheckpointWithdrawalTreeRoot { checkpoint_id, .. } => Ok(format!(
                "__ctx_get_checkpoint_withdrawal_tree_root({})",
                self.visit_expr(checkpoint_id, ctx)?
            )),
            IntrinsicExprNode::GetCheckpointUserRegistrationTreeRoot { checkpoint_id, .. } => Ok(format!(
                "__ctx_get_checkpoint_user_registration_tree_root({})",
                self.visit_expr(checkpoint_id, ctx)?
            )),
            IntrinsicExprNode::GetDeployContractsRoot { checkpoint_id, .. } => {
                Ok(format!("__ctx_get_deploy_contracts_root({})", self.visit_expr(checkpoint_id, ctx)?))
            }
            IntrinsicExprNode::GetGutaFeesCollected { checkpoint_id, .. } => {
                Ok(format!("__ctx_get_guta_fees_collected({})", self.visit_expr(checkpoint_id, ctx)?))
            }
            IntrinsicExprNode::GetDaFeesCollected { checkpoint_id, .. } => {
                Ok(format!("__ctx_get_da_fees_collected({})", self.visit_expr(checkpoint_id, ctx)?))
            }
            IntrinsicExprNode::GetUserOpsProcessed { checkpoint_id, .. } => {
                Ok(format!("__ctx_get_user_ops_processed({})", self.visit_expr(checkpoint_id, ctx)?))
            }
            IntrinsicExprNode::GetTotalTransactions { checkpoint_id, .. } => {
                Ok(format!("__ctx_get_total_transactions({})", self.visit_expr(checkpoint_id, ctx)?))
            }
            IntrinsicExprNode::GetSlotsModified { checkpoint_id, .. } => {
                Ok(format!("__ctx_get_slots_modified({})", self.visit_expr(checkpoint_id, ctx)?))
            }
            IntrinsicExprNode::GetRegisterUsersCompleted { checkpoint_id, .. } => {
                Ok(format!("__ctx_get_register_users_completed({})", self.visit_expr(checkpoint_id, ctx)?))
            }
            IntrinsicExprNode::GetGutasCompleted { checkpoint_id, .. } => {
                Ok(format!("__ctx_get_gutas_completed({})", self.visit_expr(checkpoint_id, ctx)?))
            }
            IntrinsicExprNode::GetDeployContractsCompleted { checkpoint_id, .. } => {
                Ok(format!("__ctx_get_deploy_contracts_completed({})", self.visit_expr(checkpoint_id, ctx)?))
            }
            IntrinsicExprNode::SumBits { bits, .. } => Ok(format!("__sum_bits({})", self.visit_expr(bits, ctx)?,)),
            IntrinsicExprNode::SplitBits { target, num_bits, .. } => Ok(format!(
                "__split_bits({}, {})",
                self.visit_expr(target, ctx)?,
                self.visit_expr(num_bits, ctx)?,
            )),
            IntrinsicExprNode::Emit { event_data, .. } => Ok(format!("__emit({})", self.visit_expr(event_data, ctx)?,)),
        }
    }

    fn visit_intrinsic_stmt(&mut self, node: StmtId, ctx: &mut Self::Context) -> Result<Self::StmtResult, Self::Error> {
        let node = ctx.statement(node).as_intrinsic().cloned().unwrap();
        let s = match node {
            IntrinsicStmtNode::Assert {
                left,
                message,
                comments,
                location: _location,
            } => {
                let expr = self.visit_expr(left, ctx)?;
                let comments_content = self.visit_comments(&comments);
                match message {
                    Some(msg) => format!("{}assert({}, \"{}\");", comments_content, expr, escape_string_literal(&msg)),
                    None => format!("{}assert({});", comments_content, expr),
                }
            }
            IntrinsicStmtNode::AssertEq {
                left,
                right,
                message,
                comments,
                location: _location,
            } => {
                let left = self.visit_expr(left, ctx)?;
                let right = self.visit_expr(right, ctx)?;
                let comments_content = self.visit_comments(&comments);
                match message {
                    Some(msg) => format!("{}assert_eq({}, {}, \"{}\");", comments_content, left, right, escape_string_literal(&msg)),
                    None => format!("{}assert_eq({}, {});", comments_content, left, right),
                }
            }
            psy_ast::IntrinsicStmtNode::ClearEntireTree { comments, .. } => {
                let comments_content = self.visit_comments(&comments);
                format!("{}__ctx_clear_entire_tree();", comments_content,)
            }
        };
        Ok(s)
    }
    fn visit_module(&mut self, module_id: ModuleId, ctx: &mut Self::Context) -> Result<(), Self::Error> {
        let module = ctx.module(module_id).clone();

        if module.is_std() {
            return Ok(());
        }

        ctx.push_node_id(NodeId::from(module_id));

        for comment in &module.comments {
            self.write_line(comment.content());
        }

        self.write_line(&format!(
            "{}mod {} {{",
            self.visit_visibility(&module.visibility),
            &ctx.ident(module.name)
        ));
        self.indent();

        for &child_module in ctx.program().modules.nodes().clone()[module_id].children() {
            // let child_module = ctx.module(child_module).clone();
            self.visit_module(child_module, ctx)?;
        }

        // TODO: remove clone
        for &definition in &module.definitions {
            let definition_content = self.visit_definition(definition, ctx)?;
            self.write_line(&definition_content);
        }

        self.dedent();
        self.write_line(&format!("}}"));

        ctx.pop_node_id();
        Ok(())
    }

    fn visit_program(&mut self, ctx: &mut Self::Context) -> Result<(), Self::Error> {
        self.visit_module(ModuleId::root(), ctx)?;
        Ok(())
    }

    fn visit_type_alias(&mut self, node: DefId, ctx: &mut Self::Context) -> Result<Self::DefinitionResult, Self::Error> {
        let node = ctx.definition(node).as_type_alias().cloned().unwrap();
        let comments_content = self.visit_comments(&node.comments);
        Ok(format!(
            "{}{}type {} = {};",
            comments_content,
            self.visit_visibility(&node.visibility),
            ctx.ident(node.name),
            self.visit_unchecked_type(&node.ty, false, ctx)
        ))
    }

    fn visit_const(&mut self, node: DefId, ctx: &mut Self::Context) -> Result<Self::DefinitionResult, Self::Error> {
        let node = ctx.definition(node).as_const().cloned().unwrap();
        let value = self.visit_expr(node.value, ctx)?;

        Ok(format!(
            "{}{}const {}: {} = {};",
            self.visit_comments(&node.comments),
            if node.visibility.is_public() { "pub " } else { "" },
            ctx.ident(node.name),
            self.visit_unchecked_type(&node.ty, false, ctx),
            value
        ))
    }

    fn visit_for(&mut self, node: StmtId, ctx: &mut Self::Context) -> Result<Self::StmtResult, Self::Error> {
        let &ForNode {
            variable,
            start,
            end,
            body,
            ref comments,
            location: ref _location,
        } = ctx.statement(node).as_for().unwrap();
        let comments_content = self.visit_comments(comments);

        let s = format!(
            "for {} in {}..{} ",
            ctx.ident(variable).to_string(),
            self.visit_expr(start, ctx)?,
            self.visit_expr(end, ctx)?
        );
        let block = self.visit_block_expr(body, ctx)?;
        Ok(format!("{}{}{}", comments_content, s, block))
    }

    fn visit_match(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::StmtResult, Self::Error> {
        let MatchNode {
            scrutinee,
            arms,
            location: _location,
        } = ctx.expression(node).as_match().cloned().unwrap();

        let mut m = format!("match {} {{", self.visit_expr(scrutinee.clone(), ctx)?);
        self.indent();
        let current_indent = self.read_indent(0);
        for arm in arms {
            let s = format!(
                "\n{}{} => ",
                current_indent,
                if arm.pattern.is_place_holder() {
                    "_".to_string()
                } else {
                    let (pattern_expr, _) = arm.pattern.as_value().unwrap();
                    self.visit_expr(pattern_expr.clone(), ctx)?
                }
            );
            let expr = self.visit_expr(arm.body, ctx)?;
            m.push_str(&format!("{}{},", s, expr));
        }
        self.dedent();
        m.push_str(&format!("\n{}}}", self.read_indent(0)));
        Ok(m)
    }

    fn visit_parentheses(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error> {
        let inner_expr_id = ctx.expression(node).as_parentheses().unwrap().clone();
        Ok(format!("({})", self.visit_expr(inner_expr_id, ctx)?))
    }

    fn visit_lambda_function(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error> {
        let LambdaFunctionNode {
            parameters,
            return_type,
            body,
            ..
        } = ctx.expression(node).as_lambda_function().cloned().unwrap();
        let parameters = parameters
            .iter()
            .map(|p| {
                format!(
                    "{}{}: {}",
                    self.visit_type_qualifier(&p.qualifier),
                    &ctx.ident(p.name),
                    self.visit_unchecked_type(&p.ty, false, ctx)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");

        let lambda_function_body_content = self.visit_expr(body, ctx)?;

        let result = format!(
            "|{}|{} {}",
            parameters,
            self.visit_return_type(&return_type, ctx),
            lambda_function_body_content,
        );

        Ok(result)
    }

    fn visit_trait_impl(&mut self, def_id: DefId, ctx: &mut Self::Context) -> Result<Self::StmtResult, Self::Error> {
        let TraitImplNode {
            associated_types,
            generic_parameters,
            trait_ty,
            ty,
            body,
            attrs,
            comments,
            location: _location,
            is_generated,
        } = ctx.definition(def_id).as_trait_impl().unwrap();
        // skip #[derive(Storage)]
        if *is_generated {
            return Ok(Default::default());
        }
        let generic_parameters = self.visit_generic_parameters(&generic_parameters, ctx);

        let comments_content = self.visit_comments(&comments);
        let attrs_content = self.visit_attr(&attrs, ctx);
        let trait_name = self.visit_unchecked_type(&trait_ty, false, ctx);
        let struct_name = self.visit_unchecked_type(&ty, false, ctx);

        self.indent();
        let associated_types = associated_types
            .iter()
            .map(|(name, ty)| {
                let comments_content = self.visit_comments(&ty.comments);

                format!(
                    "{}{}{}type {} = {};\n",
                    self.read_indent(0),
                    comments_content,
                    if ty.visibility.is_public() { "pub " } else { "" },
                    ctx.ident(name.clone()),
                    self.visit_unchecked_type(&ty.ty, false, ctx)
                )
            })
            .collect::<Vec<_>>()
            .join("");
        let mut funcs_content = String::new();
        for func in body.clone() {
            let func_content = self.visit_function(func, ctx)?;
            funcs_content.push_str(&format!("{}{}\n", self.read_indent(0), func_content));
        }
        self.dedent();

        Ok(format!(
            "{}{}impl{} {} for {} {{\n{}{}{}}}",
            comments_content,
            attrs_content,
            generic_parameters,
            trait_name,
            struct_name,
            associated_types,
            funcs_content,
            self.read_indent(0),
        ))
    }

    fn visit_block_expr(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error> {
        let BlockExprNode {
            stmts,
            expr: return_expr,
            expr_comments,
            location: _location,
        } = ctx.expression(node).as_block_expr().unwrap().clone();

        let mut block_expr_result = String::new();
        block_expr_result.push_str(format!("{{\n").as_str());

        self.indent();
        let current_indent = self.read_indent(0);

        for stmt in stmts.iter() {
            let stmt_result = self.visit_stmt(*stmt, ctx)?;
            if !stmt_result.is_empty() {
                block_expr_result.push_str(&format!("{}{}\n", current_indent, stmt_result));
            }
        }

        expr_comments
            .iter()
            .for_each(|comment| block_expr_result.push_str(&format!("{}{}\n", current_indent, comment.content())));
        //add return expr
        match return_expr {
            Some(expr) => {
                let return_expr_result = self.visit_expr(expr, ctx)?;
                block_expr_result.push_str(&format!("{}{}\n", current_indent, return_expr_result));
            }
            None => {}
        }

        self.dedent();
        block_expr_result.push_str(&self.read_indent(0));
        block_expr_result.push_str("}");

        Ok(block_expr_result)
    }

    fn visit_if_expr(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error> {
        let IfExprNode {
            if_branch,
            elseif_branches,
            else_branch,
            ..
        } = ctx.expression(node).as_if_expr().unwrap().clone();

        let current_indent = self.read_indent(0);
        let mut result = format!("if {} {}", self.visit_expr(if_branch.predicate, ctx)?, self.visit_expr(if_branch.body, ctx)?);

        for branch in elseif_branches.into_iter() {
            result.push_str(&format!(
                "\n{}else if {} {}",
                current_indent,
                self.visit_expr(branch.predicate, ctx)?,
                self.visit_expr(branch.body, ctx)?
            ));
        }

        if let Some(else_branch) = else_branch {
            result.push_str(&format!("\n{}else {}", current_indent, self.visit_expr(else_branch, ctx)?));
        }
        Ok(result)
    }

    fn visit_tuple(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error> {
        let tuple_node = ctx.expression(node).as_tuple().unwrap();
        let elements = tuple_node.elements.clone();

        let formatted_elements = elements
            .iter()
            .map(|&expr_id| self.visit_expr(expr_id, ctx))
            .collect::<Result<Vec<_>, Self::Error>>()?
            .join(", ");

        let trailing_comma = if elements.len() == 1 { "," } else { "" };
        Ok(format!("({formatted_elements}{trailing_comma})"))
    }

    fn visit_tuple_access(&mut self, node: ExprId, ctx: &mut Self::Context) -> Result<Self::ExprResult, Self::Error> {
        // get tuple access node, avoid borrowing ctx twice in closure
        let tuple_access_node = ctx.expression(node).as_tuple_access().unwrap();
        let target_expr_id = tuple_access_node.target;

        let index = tuple_access_node.index;

        let tuple_expr = self.visit_expr(target_expr_id, ctx)?;

        Ok(format!("{}.{}", tuple_expr, index))
    }
}

fn escape_string_literal(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some(next) if next != '\n' && next != '\r' => {
                    out.push('\\');
                    out.push(next);
                }
                Some(next) => {
                    out.push_str("\\\\");
                    out.push(next);
                }
                None => out.push_str("\\\\"),
            },
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    out
}

impl<'a, F: ContextFelt + From<u32> + Debug + 'static, C: DPNContext<F>> Formatter<'a, F, C> {
    fn is_inline_module(ctx: &DefaultVisitorContext<'a, F, C>, module_id: ModuleId) -> bool {
        let Some(parent_id) = ctx.program().modules[module_id].parent() else {
            return false;
        };
        let target = ctx.module(module_id);
        let parent = ctx.module(parent_id);
        parent.inline_modules.iter().any(|inline_module| {
            inline_module.name.id == target.name.id
                && inline_module.file_id == target.file_id
                && inline_module.location == target.location
        })
    }

    pub fn format_module_helper(
        &mut self,
        module_id: ModuleId,
        is_first: bool,
        ctx: &mut DefaultVisitorContext<'a, F, C>,
    ) -> Result<(), psy_common::Error> {
        let module = ctx.module(module_id).clone();

        if module.is_std() {
            return Ok(());
        }

        for comment in &module.comments {
            self.write_line(comment.content());
        }

        if !is_first && !Self::is_inline_module(ctx, module_id) {
            self.write_line(&format!("{}mod {};", self.visit_visibility(&module.visibility), &ctx.ident(module.name)));
            return Ok(());
        }

        if Self::is_inline_module(ctx, module_id) {
            self.write_line(&format!(
                "{}mod {} {{",
                self.visit_visibility(&module.visibility),
                &ctx.ident(module.name)
            ));
            self.indent();
        }

        let child_modules = ctx.program().modules.nodes().clone()[module_id]
            .children()
            .iter()
            .filter(|&child_module_id| !ctx.module(*child_module_id).is_std())
            .cloned()
            .collect::<Vec<_>>();

        let module_definitions = module
            .definitions
            .iter()
            .filter(|&def_id| {
                let Some(use_node) = ctx.definition(*def_id).as_use() else {
                    return true;
                };
                // Only omit the compiler-injected synthetic `use std::prelude::*;`
                // (zero-span Private import); preserve user-written `use std::...;` statements.
                let is_synthetic_std_prelude = use_node.kind.id == IdentId::STD
                    && use_node.segments.len() == 1
                    && use_node.segments[0].id == IdentId::PRELUDE
                    && use_node.target.is_none()
                    && !use_node.visibility.is_public()
                    && use_node.location.start == 0
                    && use_node.location.end == 0;
                !is_synthetic_std_prelude
            })
            .cloned()
            .collect::<Vec<_>>();

        if let Some((last_child_module, rest_child_modules)) = child_modules.split_last() {
            for child_module in rest_child_modules {
                self.format_module_helper(*child_module, false, ctx)?;
                self.write_line("");
            }

            self.format_module_helper(*last_child_module, false, ctx)?;
            if module_definitions.len() > 0 {
                self.write_line("");
            }
        }

        if let Some((last_definition, rest_definitions)) = module_definitions.split_last() {
            for &definition in rest_definitions {
                let definition_content = self.visit_definition(definition, ctx)?;
                if !definition_content.is_empty() {
                    self.write_line(&definition_content);
                    self.write_line("");
                }
            }
            let last_definition_content = self.visit_definition(*last_definition, ctx)?;
            self.write_line(&last_definition_content);
        }

        if Self::is_inline_module(ctx, module_id) {
            self.dedent();
            self.write_line(&format!("}}"));
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, sync::Arc};

    use indexmap::IndexMap;
    use psy_common::{FileId, Graph};
    use psy_parser::Parser;
    use psy_vm::dpn::ops::{exec_context::QExecContext, sym_felt::SymFeltRef};

    use super::*;

    fn parse_program(files: &[(&str, &str)], entry: &str) -> Program<SymFeltRef> {
        let mut program = Program::new();
        for (path, source) in files {
            program.file_resolver.add_file(PathBuf::from(path), Arc::from(*source));
        }
        let mut graph = Graph::new();
        graph.add_node(PathBuf::from(entry));
        let mut exec_ctx = QExecContext::new();
        let mut parser = Parser::new(&mut program, &mut exec_ctx, graph);
        parser.parse().unwrap_or_else(|err| panic!("source must parse: {err:#}"));
        program
    }

    fn format_entry(files: &[(&str, &str)], entry: &str) -> String {
        let mut program = parse_program(files, entry);
        let mut vctx: DefaultVisitorContext<'_, SymFeltRef, QExecContext> = DefaultVisitorContext::new(&mut program);
        let mut formatter = Formatter::new();
        formatter
            .format_module_helper(ModuleId::root(), true, &mut vctx)
            .expect("format_module_helper must succeed");
        formatter.get_output().to_owned()
    }

    fn format_whole_program(src: &str) -> String {
        let mut program = parse_program(&[("/virtual/src/main.psy", src)], "/virtual/src/main.psy");
        let mut vctx: DefaultVisitorContext<'_, SymFeltRef, QExecContext> = DefaultVisitorContext::new(&mut program);
        let mut formatter = Formatter::new();
        formatter.visit_program(&mut vctx).expect("visit_program must succeed");
        formatter.get_output().to_owned()
    }

    fn assert_no_trailing_whitespace(text: &str) {
        for (idx, line) in text.lines().enumerate() {
            assert!(
                !line.ends_with(' ') && !line.ends_with('\t'),
                "line {} has trailing whitespace: {:?}\nfull output:\n{}",
                idx + 1,
                line,
                text
            );
        }
    }

    fn assert_roundtrip(src: &str) -> String {
        let entry = "/virtual/src/main.psy";
        let first = format_entry(&[(entry, src)], entry);
        assert_no_trailing_whitespace(&first);
        let second = format_entry(&[(entry, &first)], entry);
        assert_no_trailing_whitespace(&second);
        assert_eq!(second, first, "formatting must be idempotent\nfirst:\n{first}\nsecond:\n{second}");
        first
    }

    fn format_program_and_check_reparse(src: &str) -> String {
        let out = format_whole_program(src);
        assert_no_trailing_whitespace(&out);
        parse_single_module(&out);
        out
    }

    fn parse_single_module(src: &str) {
        let _ = parse_program(&[("/virtual/check.psy", src)], "/virtual/check.psy");
    }

    fn loc() -> Location {
        Location::new(FileId(0), 0, 0)
    }

    fn mk_ident(program: &mut Program<SymFeltRef>, name: &str) -> Identifier {
        let id = program.interner.intern_ident(name);
        Identifier::new(id, loc())
    }

    #[test]
    fn formatter_dedent_at_zero_and_helpers() {
        let mut formatter = Formatter::<SymFeltRef, QExecContext>::new();
        formatter.dedent();
        assert_eq!(formatter.read_indent(0), "");
        formatter.indent();
        assert_eq!(formatter.read_indent(1), "        ");
        formatter.write_line("hello");
        formatter.dedent();
        assert_eq!(formatter.get_output(), "    hello\n");
    }

    #[test]
    fn functions_generics_attrs_and_comments_roundtrip() {
        let src = r#"// leading fn comment
#[attr_one]
#[attr_two(a, b)]
#[ns::attr_three]
#[ns::attr_four(x, y)]
pub extern const fn compute<T: Copy + Clone, U>(mut a: T, b: U, c: fn(Felt, u32) -> Felt) -> [Felt; 4] {
    let mut x: Felt = 1;
    x = 2;
    return [x, x, x, x];
}

fn plain() {
    type Local = Felt;
    return;
}
"#;
        let out = assert_roundtrip(src);
        assert!(out.contains("// leading fn comment\n"), "{out}");
        assert!(out.contains("#[attr_one]\n"), "{out}");
        assert!(out.contains("#[attr_two(a, b)]\n"), "{out}");
        assert!(out.contains("#[ns::attr_three]\n"), "{out}");
        assert!(out.contains("#[ns::attr_four(x, y)]\n"), "{out}");
        assert!(out.contains("pub extern const fn compute<T: Copy + Clone, U>(mut a: T, b: U, c: fn(Felt, u32) -> Felt) -> [Felt; 4] {"), "{out}");
        assert!(out.contains("return;"), "{out}");
    }

    #[test]
    fn structs_literals_and_generic_paths_roundtrip() {
        let src = r#"pub mod inner {
    // inner struct comment
    #[derive(Storage)]
    pub struct Boxed<T> {
        // field comment
        #[field_attr]
        pub value: T,
        secret: Felt,
    }
}

struct Pair<A, B> {
    first: A,
    second: B,
}

fn build() -> Felt {
    let a = inner::Boxed<Felt> { value: 1, secret: 2 };
    let b = inner::Boxed::<Felt> { value: 3, secret: 4 };
    let c = Pair<Felt, u32> { first: a.value, second: 5u32 };
    let d = Pair::<Felt, u32> { first: b.value, second: 6u32 };
    return c.first + d.first;
}
"#;
        let out = assert_roundtrip(src);
        assert!(out.contains("// field comment\n"), "{out}");
        assert!(out.contains("    #[field_attr]\n"), "{out}");
        assert!(out.contains("inner::Boxed<Felt> {"), "{out}");
        assert!(out.contains("Pair<Felt, u32> {"), "{out}");
    }

    #[test]
    fn traits_impls_consts_aliases_and_uses_roundtrip() {
        let src = r#"// use comment
pub use std::prelude::get_user_id;
use std::prelude::get_contract_id;
use std::prelude::*;
use crate::inner::Alpha;
pub use super::outer::*;

// alias comment
pub type MyArray = [Felt; 2];
type PlainAlias = (Felt, u32);

// const comment
pub const MAX: Felt = 10;
const LIMIT: u32 = 4u32;

pub trait Empty {
    fn ping();
}

// trait comment
pub trait Runner<T> {
    // assoc comment
    pub type Output: Storage + Copy;
    type Plain;

    // method comment
    #[inline]
    pub fn run<U>(mut self: Self, val: T, extra: U) -> Self::Output;

    fn default_val(self: Self) -> Felt {
        return 7;
    }
}

pub struct Host {
    pub val: Felt,
}

// impl comment
#[impl_attr]
impl<T> Host {
    pub fn read(mut self: Self) -> Felt {
        return self.val;
    }
}

// trait impl comment
#[trait_impl_attr]
impl Runner<Felt> for Host {
    // impl assoc comment
    pub type Output = Felt;
    type Plain = u32;

    fn run<U>(mut self: Self, val: Felt, extra: U) -> <Self as Runner<Felt>>::Output {
        return self.val + val;
    }
}
"#;
        let out = assert_roundtrip(src);
        assert!(out.contains("pub use std::prelude::get_user_id;"), "{out}");
        assert!(out.contains("use std::prelude::get_contract_id;"), "{out}");
        assert!(out.contains("use std::prelude::*;"), "{out}");
        assert!(out.contains("pub const MAX: Felt = 10;"), "{out}");
        assert!(out.contains("const LIMIT: u32 = 4u32;"), "{out}");
        assert!(out.contains("    // assoc comment\n    pub type Output: Storage + Copy;"), "{out}");
        assert!(out.contains("    // method comment\n    #[inline]\n    pub fn run<U>"), "{out}");
        assert!(out.contains("    // impl assoc comment\n    pub type Output = Felt;"), "{out}");
        assert!(out.contains("<Self as Runner<Felt>>::Output"), "{out}");
        assert!(out.contains("pub type MyArray = [Felt; 2];"), "{out}");
    }

    #[test]
    fn statements_expressions_literals_and_control_flow_roundtrip() {
        let src = r#"fn helper<T>(x: T) -> T {
    return x;
}

fn ops(a: Felt, mut b: Felt) -> Felt {
    let f: Felt = 42;
    let h: Felt = 0x2a;
    let v32: u32 = 7u32;
    let v64: u64 = 9u64;
    let v128: u128 = 11u128;
    let v256: u256 = 13u256;
    let flag: bool = true;
    let off: bool = false;
    let empty_arr = [];
    let arr = [1, 2, 3];
    let rep = [0; 4];
    let single = (7,);
    let pair = (7, 8);
    let idx = arr[0];
    let elem = pair.0 + single.0;
    let wrapped = (a + b) * (a - b);
    let negated = -a;
    let flipped = !off;
    let casted = v32 as Felt;
    let called = helper::<Felt>(f);
    let closure = |mut p: Felt, q: u32| -> Felt {
        return p + q as Felt;
    };
    let bare_closure = || {
        return 1;
    };

    // assign comment
    b += 1;
    b -= 1;
    b *= 2;
    b /= 2;
    b %= 3;
    let bits = v32 & v32 | v32 ^ v32 << 1u32 >> 1u32;
    let cmp = (a == b) || (a != b) && (a < b) && (a <= b) && (a > b) && (a >= b);

    // if comment
    let branch = if flag {
        1
    } else if off {
        2
    } else {
        3
    };

    if flag {
        b = 9;
    };

    // match comment
    let matched = match a {
        0 => 10,
        1 => 20,
        _ => 30,
    };

    // while comment
    while b < 10 {
        b = b + 1;
    }

    // for comment
    for i in 0..4 {
        b = b + i;
    }

    // assert comments
    assert(flag);
    assert(flag, "plain ok");
    assert(flag, "");
    assert(flag, "quote \"here\" and slash \\ end");
    assert_eq(a, b);
    assert_eq(a, b, "eq \"quote\" \\ ok");
    __ctx_clear_entire_tree();

    return {
        let local = h + v64 as Felt + v128 as Felt + v256 as Felt + idx + elem + wrapped + negated + casted + called + branch + matched + bits as Felt;
        // trailing block comment
        local + closure(1, 2u32) + bare_closure() + rep[0] + empty_arr[0] + flipped as Felt + cmp as Felt
    };
}
"#;
        let out = assert_roundtrip(src);
        assert!(out.contains("(7,)"), "{out}");
        assert!(out.contains("(7, 8)"), "{out}");
        assert!(out.contains("assert(flag);"), "{out}");
        assert!(out.contains("assert(flag, \"\");"), "{out}");
        assert!(out.contains("assert(flag, \"quote \\\"here\\\" and slash \\\\ end\");"), "{out}");
        assert!(out.contains("assert_eq(a, b);"), "{out}");
        assert!(out.contains("assert_eq(a, b, \"eq \\\"quote\\\" \\\\ ok\");"), "{out}");
        assert!(out.contains("__ctx_clear_entire_tree();"), "{out}");
        assert!(out.contains("match a {\n"), "{out}");
        assert!(out.contains("    0 => 10,\n"), "{out}");
        assert!(out.contains("    _ => 30,\n"), "{out}");
        assert!(out.contains("if flag {\n"), "{out}");
        assert!(out.contains("}\n    else if off {\n"), "{out}");
        assert!(out.contains("}\n    else {\n"), "{out}");
    }

    #[test]
    fn member_calls_turbofish_and_expr_paths_roundtrip() {
        let src = r#"struct Holder {
    pub v: Felt,
}

impl Holder {
    pub fn set<S>(self: Self, x: S) -> Felt {
        return 1;
    }

    pub fn get(self: Self) -> Felt {
        return self.v;
    }
}

fn call_methods(h: Holder) -> Felt {
    let r = h.set::<u32>(2u32);
    let v = h.get();
    let m = h.set::<Felt>;
    return r + v;
}
"#;
        let out = assert_roundtrip(src);
        assert!(out.contains("h.set::<u32>(2u32)"), "{out}");
        assert!(out.contains("h.set::<Felt>"), "{out}");
    }

    #[test]
    fn all_intrinsic_expressions_roundtrip_and_fix_storage_read_range_spacing() {
        let src = r#"fn all_intrinsics(a: Felt, b: Felt, c: Felt, d: Felt, e: Felt, f: Felt, h: Hash) -> Felt {
    let r0 = __ctx_get_user_id();
    let r1 = __ctx_get_contract_id();
    let r2 = __ctx_get_contract_deployer(a);
    let r3 = __ctx_get_contract_state_tree_height(a);
    let r4 = __ctx_get_caller_contract_id();
    let r5 = __ctx_get_user_balance();
    let r6 = __ctx_get_last_nonce();
    let r7 = __ctx_get_checkpoint_id();
    let r8 = __ctx_get_user_public_key_hash();
    let r9 = __ctx_get_session_proof_tree_root();
    let r10 = __ctx_get_state_hash_at(a);
    let r11 = __imt_get(a, b, c);
    let r12 = __imt_get_other_user(a, b, c, d, e, f);
    let r13 = __ctx_get_other_contract_state_hash_at(a, b, c);
    let r14 = __ctx_get_other_user_contract_state_hash_at(a, b, c, d);
    let r15 = __ctx_set_state_hash_at(a, b);
    let r16 = __imt_set(a, b, c, d);
    let r17 = __imt_contains(a, b, c);
    let r18 = __imt_contains_other_user(a, b, c, d, e, f);
    let r19 = __mem_transmute::<u32>(a);
    let r20 = __mem_size_of::<Hash>();
    let r21 = __storage_read(a, b, c, d);
    let r22 = __storage_read_range(a, b, c, d, e);
    let r23 = __storage_write(a, b);
    let r24 = __storage_write_range(a, b);
    let r25 = hash(h);
    let r26 = keccak256(h);
    let r27 = hash_two_to_one(h, h);
    let r28 = __invoke_sync::<Felt>(a, b, c);
    let r29 = __invoke_deferred(a, b, c);
    let r30 = __secp256k1_verify(a, b, c);
    let r31 = __ctx_get_checkpoint_stats(a);
    let r32 = __ctx_get_register_users_root(a);
    let r33 = __ctx_get_gutas_root(a);
    let r34 = __ctx_get_checkpoint_user_tree_root(a);
    let r35 = __ctx_get_checkpoint_contract_tree_root(a);
    let r36 = __ctx_get_checkpoint_deposit_tree_root(a);
    let r37 = __ctx_get_checkpoint_withdrawal_tree_root(a);
    let r38 = __ctx_get_checkpoint_user_registration_tree_root(a);
    let r39 = __ctx_get_deploy_contracts_root(a);
    let r40 = __ctx_get_guta_fees_collected(a);
    let r41 = __ctx_get_da_fees_collected(a);
    let r42 = __ctx_get_user_ops_processed(a);
    let r43 = __ctx_get_total_transactions(a);
    let r44 = __ctx_get_slots_modified(a);
    let r45 = __ctx_get_register_users_completed(a);
    let r46 = __ctx_get_gutas_completed(a);
    let r47 = __ctx_get_deploy_contracts_completed(a);
    let r48 = __sum_bits(a);
    let r49 = __split_bits(a, b);
    let r50 = __emit(a);
    return r0;
}
"#;
        let out = assert_roundtrip(src);
        assert!(out.contains("__storage_read_range(a, b, c, d, e)"), "{out}");
        assert!(out.contains("__mem_transmute::<u32>(a)"), "{out}");
        assert!(out.contains("__mem_size_of::<Hash>()"), "{out}");
        assert!(out.contains("__invoke_sync::<Felt>(a, b, c)"), "{out}");
        assert!(out.contains("__emit(a)"), "{out}");
    }

    #[test]
    fn inline_and_file_backed_same_name_modules_do_not_collide() {
        let mut program = Program::<SymFeltRef>::new();
        let root_name = mk_ident(&mut program, "root");
        let alpha_name = mk_ident(&mut program, "alpha");
        let beta_name = mk_ident(&mut program, "beta");
        let shared_name = mk_ident(&mut program, "shared");
        let alpha_fn_name = mk_ident(&mut program, "from_alpha");
        let felt_name = mk_ident(&mut program, "Felt");

        let body_expr = program.exprs.alloc_item(ExprNode::Value(ValueNode::IntLiteral(1, loc())));
        let block_expr = program.exprs.alloc_item(ExprNode::BlockExpr(BlockExprNode {
            stmts: vec![],
            expr: Some(body_expr),
            expr_comments: vec![],
            location: loc(),
        }));
        let alpha_fn = program.defs.alloc_item(DefinitionNode::Function(FunctionNode {
            name: alpha_fn_name,
            parameters: vec![],
            generic_parameters: vec![],
            body: Some(block_expr),
            return_type: Some(UncheckedType::Basic(felt_name)),
            qualifier: Qualifier::default(),
            visibility: Visibility::Public,
            comments: vec![],
            attrs: vec![],
            location: loc(),
        }));
        let alpha_shared = ModuleNode {
            name: shared_name,
            file_id: FileId(1),
            modules: vec![],
            inline_modules: vec![],
            definitions: vec![alpha_fn],
            visibility: Visibility::Public,
            comments: vec![],
            location: Location::new(FileId(1), 0, 60),
        };
        let beta_shared = ModuleNode {
            name: shared_name,
            file_id: FileId(3),
            modules: vec![],
            inline_modules: vec![],
            definitions: vec![],
            visibility: Visibility::Private,
            comments: vec![],
            location: Location::new(FileId(3), 0, 10),
        };
        let alpha_node = ModuleNode {
            name: alpha_name,
            file_id: FileId(1),
            modules: vec![],
            inline_modules: vec![alpha_shared.clone()],
            definitions: vec![],
            visibility: Visibility::Private,
            comments: vec![],
            location: Location::new(FileId(1), 0, 60),
        };
        let beta_node = ModuleNode {
            name: beta_name,
            file_id: FileId(2),
            modules: vec![(shared_name, Visibility::Private, Location::new(FileId(2), 0, 12))],
            inline_modules: vec![],
            definitions: vec![],
            visibility: Visibility::Private,
            comments: vec![],
            location: Location::new(FileId(2), 0, 12),
        };
        let root_node = ModuleNode {
            name: root_name,
            file_id: FileId(0),
            modules: vec![
                (alpha_name, Visibility::Private, Location::new(FileId(0), 0, 10)),
                (beta_name, Visibility::Private, Location::new(FileId(0), 11, 20)),
            ],
            inline_modules: vec![],
            definitions: vec![],
            visibility: Visibility::Public,
            comments: vec![],
            location: Location::new(FileId(0), 0, 20),
        };

        let root_id = program.modules.add_node(root_node);
        let alpha_id = program.modules.add_node(alpha_node);
        let alpha_shared_id = program.modules.add_node(alpha_shared);
        let beta_id = program.modules.add_node(beta_node);
        let beta_shared_id = program.modules.add_node(beta_shared);
        program.add_module_child(Some(root_id), alpha_id);
        program.add_module_child(Some(alpha_id), alpha_shared_id);
        program.add_module_child(Some(root_id), beta_id);
        program.add_module_child(Some(beta_id), beta_shared_id);

        let vctx: DefaultVisitorContext<'_, SymFeltRef, QExecContext> = DefaultVisitorContext::new(&mut program);
        assert!(!Formatter::is_inline_module(&vctx, root_id));
        assert!(Formatter::is_inline_module(&vctx, alpha_shared_id));
        assert!(!Formatter::is_inline_module(&vctx, beta_shared_id));
        let mut vctx = vctx;

        let mut alpha_fmt = Formatter::new();
        alpha_fmt.format_module_helper(alpha_id, true, &mut vctx).unwrap();
        let alpha_out = alpha_fmt.get_output();
        assert_no_trailing_whitespace(alpha_out);
        assert!(alpha_out.contains("pub mod shared {\n"), "{alpha_out}");
        assert!(alpha_out.contains("pub fn from_alpha() -> Felt"), "{alpha_out}");
        parse_single_module(alpha_out);

        let mut beta_fmt = Formatter::new();
        beta_fmt.format_module_helper(beta_id, true, &mut vctx).unwrap();
        let beta_out = beta_fmt.get_output();
        assert_no_trailing_whitespace(beta_out);
        assert_eq!(beta_out, "mod shared;\n");

        let files = [
            ("/virtual/src/main.psy", "mod ext;\nmod other;\nfn root_fn() -> Felt {\n    return 0;\n}\n"),
            ("/virtual/src/ext.psy", "pub fn from_ext() -> Felt { return 1; }\n"),
            ("/virtual/src/other.psy", "pub fn from_other() -> Felt { return 2; }\n"),
        ];
        let main_out = format_entry(&files, "/virtual/src/main.psy");
        assert_no_trailing_whitespace(&main_out);
        assert!(main_out.contains("mod ext;\n\nmod other;\n\nfn root_fn()"), "{main_out}");

        let program_out = format_program_and_check_reparse(
            r#"// root comment
mod shared {
    pub fn inner() -> Felt {
        return 1;
    }
}
fn main() -> Felt {
    return 0;
}
"#,
        );
        assert!(program_out.contains("pub mod virtual {"), "{program_out}");
        assert!(program_out.contains("mod shared {"), "{program_out}");
    }

    #[test]
    fn format_module_helper_omits_only_synthetic_std_prelude() {
        let src = r#"use std::prelude::*;
fn f() -> Felt {
    return 1;
}
"#;
        let mut program = parse_program(&[("/virtual/src/main.psy", src)], "/virtual/src/main.psy");
        let root_id = ModuleId::root();
        let synthetic_count = program.modules[root_id]
            .data()
            .definitions
            .iter()
            .filter(|def_id| {
                program[**def_id]
                    .as_use()
                    .is_some_and(|u| u.location.start == 0 && u.location.end == 0 && u.segments.len() == 1)
            })
            .count();
        assert_eq!(synthetic_count, 1);

        let mut vctx: DefaultVisitorContext<'_, SymFeltRef, QExecContext> = DefaultVisitorContext::new(&mut program);
        let mut formatter = Formatter::new();
        formatter.format_module_helper(root_id, true, &mut vctx).unwrap();
        let out = formatter.get_output();
        assert_no_trailing_whitespace(out);
        assert_eq!(out.matches("use std::prelude::*;").count(), 1, "{out}");
    }

    #[test]
    fn format_module_helper_skips_std_and_handles_root_same_name_child() {
        let mut program = Program::<SymFeltRef>::new();
        let root_ident = mk_ident(&mut program, "same");
        let std_ident = Identifier::new(IdentId::STD, loc());
        let child_inline = ModuleNode {
            name: root_ident,
            file_id: FileId(0),
            modules: vec![],
            inline_modules: vec![],
            definitions: vec![],
            visibility: Visibility::Public,
            comments: vec![],
            location: Location::new(FileId(0), 10, 20),
        };
        let root_node = ModuleNode {
            name: root_ident,
            file_id: FileId(0),
            modules: vec![],
            inline_modules: vec![child_inline.clone()],
            definitions: vec![],
            visibility: Visibility::Public,
            comments: vec![],
            location: Location::new(FileId(0), 0, 50),
        };
        let std_node = ModuleNode {
            name: std_ident,
            file_id: FileId(1),
            modules: vec![],
            inline_modules: vec![],
            definitions: vec![],
            visibility: Visibility::Public,
            comments: vec![],
            location: loc(),
        };
        let root_id = program.modules.add_node(root_node);
        let child_id = program.modules.add_node(child_inline);
        let std_id = program.modules.add_node(std_node);
        program.add_module_child(Some(root_id), child_id);
        program.add_module_child(Some(root_id), std_id);

        let mut vctx: DefaultVisitorContext<'_, SymFeltRef, QExecContext> = DefaultVisitorContext::new(&mut program);
        let mut formatter = Formatter::new();
        formatter.format_module_helper(std_id, true, &mut vctx).unwrap();
        assert_eq!(formatter.get_output(), "");
        formatter.format_module_helper(root_id, true, &mut vctx).unwrap();
        assert_eq!(formatter.get_output(), "pub mod same {\n}\n");

        let mut program_formatter = Formatter::new();
        program_formatter.visit_module(std_id, &mut vctx).unwrap();
        assert_eq!(program_formatter.get_output(), "");
    }

    #[test]
    fn direct_ast_branches_cover_remaining_formatter_arms() {
        let mut program = Program::<SymFeltRef>::new();
        let felt_node = program.exprs.alloc_item(ExprNode::Value(ValueNode::Felt(SymFeltRef::from(5u32), loc())));
        let ty_ident = mk_ident(&mut program, "Box");
        let seg_ident = mk_ident(&mut program, "Sub");
        let trait_ident = mk_ident(&mut program, "Tr");
        let assoc_ident = mk_ident(&mut program, "Out");
        let fn_ident = mk_ident(&mut program, "f");

        let const_felt_ty = UncheckedType::Const(ConstValue::Felt(3), loc());
        let arr_generic_ty = UncheckedType::Generic(
            Identifier::new(IdentId::TYPE_ARRAY, loc()),
            vec![UncheckedType::Basic(mk_ident(&mut program, "Felt")), const_felt_ty.clone()],
            loc(),
        );
        let non_arr_generic_ty = UncheckedType::Generic(
            ty_ident,
            vec![UncheckedType::Basic(mk_ident(&mut program, "Felt"))],
            loc(),
        );
        let const_u32_ty = UncheckedType::Const(ConstValue::U32(4), loc());
        let arr_ty = UncheckedType::Array(Box::new(UncheckedType::Basic(mk_ident(&mut program, "Felt"))), ConstValue::Felt(2), loc());
        let expr_path = PathNode {
            root: Some(UncheckedType::Generic(
                seg_ident,
                vec![UncheckedType::Basic(mk_ident(&mut program, "Felt"))],
                loc(),
            )),
            segments: vec![arr_ty.clone(), arr_generic_ty.clone()],
            target: UncheckedType::Basic(fn_ident),
            is_ty: false,
            location: loc(),
        };
        let ty_path = PathNode {
            root: Some(non_arr_generic_ty.clone()),
            segments: vec![],
            target: UncheckedType::Basic(assoc_ident),
            is_ty: true,
            location: loc(),
        };
        let trait_cast_ty = UncheckedType::TraitCast(
            Box::new(UncheckedType::Basic(ty_ident)),
            Box::new(UncheckedType::Basic(trait_ident)),
            loc(),
        );
        let empty_tuple_expr = program.exprs.alloc_item(ExprNode::Tuple(TupleExprNode {
            elements: vec![],
            location: loc(),
        }));
        let struct_path_expr = program.exprs.alloc_item(ExprNode::Path(PathNode::from_target(UncheckedType::Basic(ty_ident))));
        let felt_ident = mk_ident(&mut program, "Felt");
        let mut struct_fields = IndexMap::new();
        struct_fields.insert(mk_ident(&mut program, "x"), felt_node);
        let generic_struct_expr = program.exprs.alloc_item(ExprNode::Value(ValueNode::Struct(
            struct_path_expr,
            vec![UncheckedType::Basic(felt_ident)],
            struct_fields,
            loc(),
        )));
        let empty_match_expr = program.exprs.alloc_item(ExprNode::Match(MatchNode {
            scrutinee: felt_node,
            arms: vec![],
            location: loc(),
        }));
        let raw_assert = program.stmts.alloc_item(StmtNode::Intrinsic(IntrinsicStmtNode::Assert {
            left: felt_node,
            message: Some("raw \"quote\" and \\\nline\\".to_string()),
            comments: vec![],
            location: loc(),
        }));
        let raw_assert_eq = program.stmts.alloc_item(StmtNode::Intrinsic(IntrinsicStmtNode::AssertEq {
            left: felt_node,
            right: felt_node,
            message: Some("eq \"q\" \\".to_string()),
            comments: vec![],
            location: loc(),
        }));
        let bodyless_fn = program.defs.alloc_item(DefinitionNode::Function(FunctionNode {
            name: fn_ident,
            parameters: vec![],
            generic_parameters: vec![],
            body: None,
            return_type: None,
            qualifier: Qualifier::default(),
            visibility: Visibility::Private,
            comments: vec![],
            attrs: vec![],
            location: loc(),
        }));
        let mut assoc_map = IndexMap::new();
        assoc_map.insert(
            assoc_ident,
            AssociatedTypeValue {
                visibility: Visibility::Private,
                ty: UncheckedType::Basic(mk_ident(&mut program, "Felt")),
                comments: vec![Comment::new_line("// assoc".to_string(), loc())],
                location: loc(),
            },
        );
        let impl_with_assoc = program.defs.alloc_item(DefinitionNode::Impl(ImplNode {
            associated_types: assoc_map,
            generic_parameters: vec![],
            ty: UncheckedType::Basic(ty_ident),
            body: vec![bodyless_fn],
            attrs: vec![],
            comments: vec![],
            location: loc(),
            is_generated: false,
        }));
        let gen_impl = program.defs.alloc_item(DefinitionNode::Impl(ImplNode {
            associated_types: IndexMap::new(),
            generic_parameters: vec![],
            ty: UncheckedType::Basic(ty_ident),
            body: vec![],
            attrs: vec![],
            comments: vec![],
            location: loc(),
            is_generated: true,
        }));
        let gen_struct = program.defs.alloc_item(DefinitionNode::Struct(StructNode {
            name: ty_ident,
            fields: IndexMap::new(),
            generic_parameters: vec![],
            attrs: vec![],
            visibility: Visibility::Private,
            comments: vec![],
            location: loc(),
            is_generated: true,
        }));
        let gen_trait_impl = program.defs.alloc_item(DefinitionNode::TraitImpl(TraitImplNode {
            associated_types: IndexMap::new(),
            generic_parameters: vec![],
            trait_ty: UncheckedType::Basic(trait_ident),
            ty: UncheckedType::Basic(ty_ident),
            body: vec![],
            attrs: vec![],
            comments: vec![],
            location: loc(),
            is_generated: true,
        }));
        let gen_def_stmt = program.stmts.alloc_item(StmtNode::Definition(gen_struct));
        let block_with_gen_stmt = program.exprs.alloc_item(ExprNode::BlockExpr(BlockExprNode {
            stmts: vec![gen_def_stmt],
            expr: None,
            expr_comments: vec![],
            location: loc(),
        }));
        let root_node = ModuleNode {
            name: mk_ident(&mut program, "root"),
            file_id: FileId(0),
            modules: vec![],
            inline_modules: vec![],
            definitions: vec![gen_struct, impl_with_assoc, gen_impl, gen_trait_impl, bodyless_fn],
            visibility: Visibility::Public,
            comments: vec![],
            location: loc(),
        };
        let root_id = program.modules.add_node(root_node);

        let mut vctx: DefaultVisitorContext<'_, SymFeltRef, QExecContext> = DefaultVisitorContext::new(&mut program);
        let mut formatter = Formatter::new();
        assert_eq!(formatter.visit_unchecked_type(&const_u32_ty, false, &vctx), "4u32");
        assert_eq!(formatter.visit_unchecked_type(&const_felt_ty, false, &vctx), "3");
        assert_eq!(formatter.visit_unchecked_type(&arr_generic_ty, false, &vctx), "[Felt; 3]");
        assert_eq!(formatter.visit_unchecked_type(&arr_generic_ty, true, &vctx), "<[Felt; 3]>");
        assert_eq!(formatter.visit_unchecked_type(&non_arr_generic_ty, true, &vctx), "<Box<Felt>>");
        assert_eq!(formatter.visit_unchecked_type(&arr_ty, true, &vctx), "<[Felt; 2]>");
        assert_eq!(formatter.visit_unchecked_type(&UncheckedType::Unknown, false, &vctx), "unknown");
        assert_eq!(formatter.format_type(&trait_cast_ty, &vctx), "<Box as Tr>");
        assert_eq!(formatter.visit_path_node(&expr_path, &vctx), "<Sub<Felt>>::<[Felt; 2]>::<[Felt; 3]>::f");
        assert_eq!(formatter.visit_path_node(&ty_path, &vctx), "Box::<Felt>::Out");
        assert_eq!(formatter.visit_expr(empty_tuple_expr, &mut vctx).unwrap(), "()");
        let struct_out = formatter.visit_expr(generic_struct_expr, &mut vctx).unwrap();
        assert!(struct_out.starts_with("Box<Felt> {\n    x: "), "{struct_out}");
        parse_single_module(&format!("fn check() {{ let s = {struct_out}; }}"));
        let match_out = formatter.visit_expr(empty_match_expr, &mut vctx).unwrap();
        assert_eq!(match_out, "match 5 {\n}");
        assert_no_trailing_whitespace(&match_out);
        let assert_out = formatter.visit_stmt(raw_assert, &mut vctx).unwrap();
        assert_eq!(assert_out, "assert(5, \"raw \\\"quote\\\" and \\\\\nline\\\\\");");
        parse_single_module(&format!("fn check() {{ {assert_out} }}"));
        let assert_eq_out = formatter.visit_stmt(raw_assert_eq, &mut vctx).unwrap();
        assert_eq!(assert_eq_out, "assert_eq(5, 5, \"eq \\\"q\\\" \\\\\");");
        parse_single_module(&format!("fn check() {{ {assert_eq_out} }}"));
        assert_eq!(formatter.visit_expr(block_with_gen_stmt, &mut vctx).unwrap(), "{\n}");
        let impl_out = formatter.visit_definition(impl_with_assoc, &mut vctx).unwrap();
        assert_eq!(impl_out, "impl Box {\n    // assoc\n    type Out = Felt;\n    fn f() { }\n}");
        assert_no_trailing_whitespace(&impl_out);
        assert_eq!(formatter.visit_definition(gen_impl, &mut vctx).unwrap(), "");
        assert_eq!(formatter.visit_definition(gen_struct, &mut vctx).unwrap(), "");
        assert_eq!(formatter.visit_definition(gen_trait_impl, &mut vctx).unwrap(), "");
        formatter.format_module_helper(root_id, true, &mut vctx).unwrap();
        assert!(formatter.get_output().contains("impl Box {\n    // assoc\n    type Out = Felt;\n    fn f() { }\n}"), "{}", formatter.get_output());
        assert_no_trailing_whitespace(formatter.get_output());
    }
}
