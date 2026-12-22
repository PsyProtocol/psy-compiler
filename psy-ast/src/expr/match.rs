use enum_as_inner::EnumAsInner;

use crate::{ExprId, Location, NodeInfo, NodeType};

#[derive(Debug, Clone, PartialEq)]
pub struct MatchNode {
    pub scrutinee: ExprId,
    pub arms: Vec<MatchArm>,
    pub location: Location,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MatchArm {
    pub pattern: MatchPattern,
    pub body: ExprId,
    pub location: Location,
}

#[derive(Debug, Clone, PartialEq, EnumAsInner)]
pub enum MatchPattern {
    Value(ExprId, Location),
    PlaceHolder(Location),
}

impl MatchPattern {
    pub fn location(&self) -> Location {
        match self {
            MatchPattern::Value(_, location) => location.clone(),
            MatchPattern::PlaceHolder(location) => location.clone(),
        }
    }
}
impl NodeInfo for MatchNode {
    fn node_type(&self) -> NodeType {
        NodeType::MatchExpr
    }
}

#[cfg(test)]
mod tests {
    use psy_common::FileId;

    use super::*;

    #[test]
    fn match_node_and_patterns_report_type_and_location() {
        let val_loc = Location::new(FileId(1), 4, 8);
        let ph_loc = Location::new(FileId(1), 10, 11);
        let val = MatchPattern::Value(ExprId(2), val_loc);
        let ph = MatchPattern::PlaceHolder(ph_loc);
        assert_eq!(val.location(), val_loc);
        assert_eq!(ph.location(), ph_loc);
        assert!(val.is_value());
        assert!(ph.is_place_holder());
        let node = MatchNode {
            scrutinee: ExprId(0),
            arms: vec![MatchArm { pattern: val, body: ExprId(3), location: val_loc }],
            location: val_loc,
        };
        assert_eq!(node.node_type(), NodeType::MatchExpr);
    }
}
