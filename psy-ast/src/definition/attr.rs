use crate::{IdentId, Identifier, Location};

#[derive(Clone, Debug, PartialEq)]
pub struct AttrNode {
    pub path: Vec<Identifier>,
    pub name: Identifier,
    pub properties: Vec<Identifier>,
    pub location: Location,
}

impl AttrNode {
    fn is_bare_contract_method(&self) -> bool {
        self.path.is_empty() && self.name == IdentId::CONTRACT_METHOD
    }

    pub fn is_derive(&self) -> bool {
        self.name == IdentId::DERIVE && self.path.is_empty()
    }

    pub fn is_test(&self) -> bool {
        self.name == IdentId::TEST && self.path.is_empty()
    }

    pub fn is_should_panic(&self) -> bool {
        self.name == IdentId::SHOULD_PANIC && self.path.is_empty()
    }

    pub fn is_contract_view_method(&self) -> bool {
        self.name == IdentId::VIEW_METHOD && self.path.len() == 1 && self.path[0] == IdentId::CONTRACT
    }

    pub fn is_contract_write_method(&self) -> bool {
        self.name == IdentId::WRITE_METHOD && self.path.len() == 1 && self.path[0] == IdentId::CONTRACT
    }

    pub fn is_contract_api_method(&self) -> bool {
        self.is_contract_write_method() || self.is_contract_view_method() || self.is_bare_contract_method()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attr(path: Vec<IdentId>, name: IdentId) -> AttrNode {
        let loc = Location::default();
        AttrNode {
            path: path.into_iter().map(|id| Identifier::new(id, loc)).collect(),
            name: Identifier::new(name, loc),
            properties: vec![],
            location: loc,
        }
    }

    #[test]
    fn attr_predicates_enforce_name_and_path_shape() {
        assert!(attr(vec![], IdentId::DERIVE).is_derive());
        assert!(!attr(vec![IdentId::CONTRACT], IdentId::DERIVE).is_derive());

        assert!(attr(vec![], IdentId::TEST).is_test());
        assert!(!attr(vec![IdentId::CONTRACT], IdentId::TEST).is_test());

        assert!(attr(vec![], IdentId::SHOULD_PANIC).is_should_panic());
        assert!(!attr(vec![IdentId::CONTRACT], IdentId::SHOULD_PANIC).is_should_panic());

        let view = attr(vec![IdentId::CONTRACT], IdentId::VIEW_METHOD);
        assert!(view.is_contract_view_method());
        assert!(!view.is_contract_write_method());
        assert!(view.is_contract_api_method());
        assert!(!attr(vec![], IdentId::VIEW_METHOD).is_contract_view_method());
        assert!(!attr(vec![IdentId(999)], IdentId::VIEW_METHOD).is_contract_view_method());
        assert!(!attr(vec![IdentId::CONTRACT, IdentId::CONTRACT], IdentId::VIEW_METHOD).is_contract_view_method());

        let write = attr(vec![IdentId::CONTRACT], IdentId::WRITE_METHOD);
        assert!(write.is_contract_write_method());
        assert!(!write.is_contract_view_method());
        assert!(write.is_contract_api_method());
        assert!(!attr(vec![], IdentId::WRITE_METHOD).is_contract_write_method());

        let bare = attr(vec![], IdentId::CONTRACT_METHOD);
        assert!(bare.is_contract_api_method());
        assert!(!attr(vec![IdentId::CONTRACT], IdentId::CONTRACT_METHOD).is_contract_api_method());
        assert!(!attr(vec![], IdentId::TEST).is_contract_api_method());
    }
}
