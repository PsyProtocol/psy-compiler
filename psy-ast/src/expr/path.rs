use crate::{IdentId, Location, NodeInfo, NodeType, UncheckedType};

#[derive(Clone, Debug, PartialEq)]
pub struct PathNode {
    pub root: Option<UncheckedType>,
    pub segments: Vec<UncheckedType>,
    pub target: UncheckedType,
    pub is_ty: bool,
    pub location: Location,
}

impl PathNode {
    pub fn from_target(target: UncheckedType) -> Self {
        Self {
            root: None,
            segments: vec![],
            target: target.clone(),
            is_ty: false,
            location: target.location(),
        }
    }

    pub fn from_target_ty(target: UncheckedType) -> Self {
        Self {
            root: None,
            segments: vec![],
            target: target.clone(),
            is_ty: true,
            location: target.location(),
        }
    }

    pub fn is_receiver(&self) -> bool {
        self.root.is_none() && self.segments.is_empty() && self.target.is_basic() && self.target.as_basic().unwrap().id == IdentId::SELF
    }
}

impl NodeInfo for PathNode {
    fn node_type(&self) -> NodeType {
        NodeType::PathExpr
    }
}

#[cfg(test)]
mod tests {
    use psy_common::FileId;

    use super::*;
    use crate::Identifier;

    #[test]
    fn path_node_constructors_and_receiver_check() {
        let loc = Location::new(FileId(2), 5, 9);
        let self_ty = UncheckedType::Basic(Identifier::new(IdentId::SELF, loc));
        let other_ty = UncheckedType::Basic(Identifier::new(IdentId(99), loc));

        let recv = PathNode::from_target(self_ty.clone());
        assert!(!recv.is_ty);
        assert_eq!(recv.location, loc);
        assert!(recv.is_receiver());
        assert_eq!(recv.node_type(), NodeType::PathExpr);

        let as_ty = PathNode::from_target_ty(self_ty.clone());
        assert!(as_ty.is_ty);
        assert!(as_ty.is_receiver());

        let non_self = PathNode::from_target(other_ty.clone());
        assert!(!non_self.is_receiver());

        let qualified = PathNode {
            root: Some(other_ty),
            segments: vec![],
            target: self_ty.clone(),
            is_ty: false,
            location: loc,
        };
        assert!(!qualified.is_receiver());

        let segmented = PathNode {
            root: None,
            segments: vec![self_ty.clone()],
            target: self_ty,
            is_ty: false,
            location: loc,
        };
        assert!(!segmented.is_receiver());

        let generic = PathNode::from_target(UncheckedType::Generic(Identifier::new(IdentId::SELF, loc), vec![], loc));
        assert!(!generic.is_receiver());
    }
}
