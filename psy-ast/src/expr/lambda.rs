use crate::{ExprId, FunctionParameter, Location, NodeInfo, NodeType, UncheckedType};

#[derive(Debug, Clone, PartialEq)]
pub struct LambdaFunctionNode {
    pub parameters: Vec<FunctionParameter>,
    pub body: ExprId,
    pub return_type: Option<UncheckedType>,
    pub location: Location,
}

impl NodeInfo for LambdaFunctionNode {
    fn node_type(&self) -> NodeType {
        NodeType::LambdaFunctionExpr
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lambda_node_reports_lambda_node_type() {
        let node = LambdaFunctionNode {
            parameters: vec![],
            body: ExprId(1),
            return_type: None,
            location: Location::default(),
        };
        assert_eq!(node.node_type(), NodeType::LambdaFunctionExpr);
    }
}
