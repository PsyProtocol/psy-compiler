use std::fmt::Display;

use crate::{ExprId, Location, NodeInfo, NodeType};

#[derive(Copy, Debug, Clone, PartialEq)]
pub enum BinaryOperator {
    Add,
    Sub,
    Mul,
    Div,
    Pow,

    Mod,

    BitShr,
    BitShl,

    BitAnd,
    BitOr,
    BitXor,

    And,
    Or,

    Eq,
    Neq,
    Lt,
    Lte,
    Gt,
    Gte,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BinaryNode {
    pub lhs: ExprId,
    pub operator: BinaryOperator,
    pub rhs: ExprId,
    pub location: Location,
}

impl Display for BinaryOperator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BinaryOperator::Add => write!(f, "+"),
            BinaryOperator::Sub => write!(f, "-"),
            BinaryOperator::Mul => write!(f, "*"),
            BinaryOperator::Div => write!(f, "/"),
            BinaryOperator::Pow => write!(f, "**"),
            BinaryOperator::Mod => write!(f, "%"),
            BinaryOperator::BitShr => write!(f, ">>"),
            BinaryOperator::BitShl => write!(f, "<<"),
            BinaryOperator::BitAnd => write!(f, "&"),
            BinaryOperator::BitOr => write!(f, "|"),
            BinaryOperator::BitXor => write!(f, "^"),
            BinaryOperator::And => write!(f, "&&"),
            BinaryOperator::Or => write!(f, "||"),
            BinaryOperator::Eq => write!(f, "=="),
            BinaryOperator::Neq => write!(f, "!="),
            BinaryOperator::Lt => write!(f, "<"),
            BinaryOperator::Lte => write!(f, "<="),
            BinaryOperator::Gt => write!(f, ">"),
            BinaryOperator::Gte => write!(f, ">="),
        }
    }
}

impl BinaryNode {
    pub fn new(lhs: ExprId, operator: BinaryOperator, rhs: ExprId, location: Location) -> Self {
        Self {
            lhs,
            operator,
            rhs,
            location,
        }
    }
}

impl NodeInfo for BinaryNode {
    fn node_type(&self) -> NodeType {
        NodeType::BinaryExpr
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_operator_display_and_node_info_cover_all_variants() {
        let cases = [
            (BinaryOperator::Add, "+"),
            (BinaryOperator::Sub, "-"),
            (BinaryOperator::Mul, "*"),
            (BinaryOperator::Div, "/"),
            (BinaryOperator::Pow, "**"),
            (BinaryOperator::Mod, "%"),
            (BinaryOperator::BitShr, ">>"),
            (BinaryOperator::BitShl, "<<"),
            (BinaryOperator::BitAnd, "&"),
            (BinaryOperator::BitOr, "|"),
            (BinaryOperator::BitXor, "^"),
            (BinaryOperator::And, "&&"),
            (BinaryOperator::Or, "||"),
            (BinaryOperator::Eq, "=="),
            (BinaryOperator::Neq, "!="),
            (BinaryOperator::Lt, "<"),
            (BinaryOperator::Lte, "<="),
            (BinaryOperator::Gt, ">"),
            (BinaryOperator::Gte, ">="),
        ];
        for (op, expected) in cases {
            assert_eq!(op.to_string(), expected);
        }
        let node = BinaryNode::new(ExprId(3), BinaryOperator::Pow, ExprId(4), Location::default());
        assert_eq!(node.lhs, ExprId(3));
        assert_eq!(node.rhs, ExprId(4));
        assert_eq!(node.operator, BinaryOperator::Pow);
        assert_eq!(node.node_type(), NodeType::BinaryExpr);
    }
}
