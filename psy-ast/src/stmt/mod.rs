mod assignment;
mod block;
mod r#for;
mod intrinsic;
mod r#return;
mod variable;
mod r#while;

pub use assignment::*;
use enum_as_inner::EnumAsInner;
pub use intrinsic::*;
pub use r#for::*;
pub use r#return::*;
pub use r#while::*;
pub use variable::*;

use crate::{DefId, ExprId, NodeInfo, NodeType};

#[derive(Debug, Clone, PartialEq, EnumAsInner)]
pub enum StmtNode {
    While(WhileNode),
    For(ForNode),
    Assignment(AssignmentNode),
    Variable(VariableNode),
    Definition(DefId),
    Expression(ExprId),
    Return(ReturnNode),
    Intrinsic(IntrinsicStmtNode),
}

impl NodeInfo for StmtNode {
    fn node_type(&self) -> NodeType {
        match self {
            StmtNode::While(node) => node.node_type(),
            StmtNode::For(node) => node.node_type(),
            StmtNode::Assignment(node) => node.node_type(),
            StmtNode::Variable(node) => node.node_type(),
            StmtNode::Definition(_) => NodeType::DefinitionStmt,
            StmtNode::Expression(_) => NodeType::ExpressionStmt,
            StmtNode::Return(node) => node.node_type(),
            StmtNode::Intrinsic(node) => node.node_type(),
        }
    }

    fn as_expression(&self) -> Option<ExprId> {
        match self {
            StmtNode::Expression(expr) => Some(*expr),
            _ => None,
        }
    }

    fn as_definition(&self) -> Option<DefId> {
        match self {
            StmtNode::Definition(def) => Some(*def),
            _ => None,
        }
    }
}

impl From<ExprId> for StmtNode {
    fn from(value: ExprId) -> Self {
        Self::Expression(value)
    }
}

impl From<DefId> for StmtNode {
    fn from(value: DefId) -> Self {
        Self::Definition(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IdentId, Identifier, Location, TypeQualifier, UncheckedType};

    #[test]
    fn stmt_node_reports_node_type_and_conversions_for_all_variants() {
        let loc = Location::default();
        let ident = Identifier::new(IdentId(1), loc);
        let cases = [
            (StmtNode::While(WhileNode { predicate: ExprId(0), body: ExprId(1), comments: vec![], location: loc }), NodeType::WhileStmt),
            (StmtNode::For(ForNode { variable: ident, start: ExprId(0), end: ExprId(1), body: ExprId(2), comments: vec![], location: loc }), NodeType::ForStmt),
            (StmtNode::Assignment(AssignmentNode::new(ExprId(0), AssignmentOperator::Eq, ExprId(1), vec![], loc)), NodeType::AssignmentStmt),
            (StmtNode::Variable(VariableNode { name: ident, ty: UncheckedType::Unknown, qualifier: TypeQualifier::new(false, loc), value: ExprId(0), comments: vec![], location: loc }), NodeType::VariableStmt),
            (StmtNode::from(DefId(3)), NodeType::DefinitionStmt),
            (StmtNode::from(ExprId(4)), NodeType::ExpressionStmt),
            (StmtNode::Return(ReturnNode { expr_id: None, comments: vec![], location: loc }), NodeType::ReturnStmt),
            (StmtNode::Intrinsic(IntrinsicStmtNode::ClearEntireTree { comments: vec![], location: loc }), NodeType::IntrinsicStmt),
        ];
        for (stmt, expected) in cases {
            assert_eq!(stmt.node_type(), expected);
            assert_eq!(stmt.as_definition().is_some(), expected == NodeType::DefinitionStmt);
            assert_eq!(stmt.as_expression().is_some(), expected == NodeType::ExpressionStmt);
        }
    }
}
