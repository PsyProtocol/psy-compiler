use std::{borrow::Cow, path::PathBuf};

use thiserror::Error;

#[derive(Error, Debug)]
pub enum QLspError {
    #[error("Invalid URI: {0}")]
    InvalidUri(String),

    #[error("Failed to convert URI to file path: {0}")]
    UriToPathError(String),

    #[error("Failed to resolve file_id for path: {0:?}")]
    FileIdNotFound(PathBuf),

    #[error("Internal error: {0}")]
    Internal(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Other error: {0}")]
    Other(#[from] Box<dyn std::error::Error + Send + Sync>),
}

impl From<QLspError> for tower_lsp::jsonrpc::Error {
    fn from(err: QLspError) -> Self {
        use tower_lsp::jsonrpc::Error as LspError;
        match &err {
            QLspError::InvalidUri(_) | QLspError::UriToPathError(_) | QLspError::FileIdNotFound(_) => LspError::invalid_params(err.to_string()),
            _ => LspError {
                code: tower_lsp::jsonrpc::ErrorCode::InternalError,
                message: Cow::from(err.to_string()),
                data: None,
            },
        }
    }
}

pub type QLspResult<T> = Result<T, QLspError>;

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tower_lsp::jsonrpc::{Error as LspError, ErrorCode};

    use super::QLspError;

    #[test]
    fn invalid_input_errors_map_to_invalid_params() {
        let cases = [
            QLspError::InvalidUri("bad".into()),
            QLspError::UriToPathError("https://example.com".into()),
            QLspError::FileIdNotFound(PathBuf::from("/missing.psy")),
        ];
        for err in cases {
            let expected = err.to_string();
            let rpc: LspError = err.into();
            assert_eq!(rpc.code, ErrorCode::InvalidParams);
            assert_eq!(rpc.message, expected);
        }
    }

    #[test]
    fn internal_io_and_other_errors_map_to_internal_error() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "gone");
        let other_err: Box<dyn std::error::Error + Send + Sync> = Box::new(std::io::Error::other("other"));
        let cases = [
            QLspError::Internal("boom".into()),
            QLspError::from(io_err),
            QLspError::from(other_err),
        ];
        for err in cases {
            let expected = err.to_string();
            let rpc: LspError = err.into();
            assert_eq!(rpc.code, ErrorCode::InternalError);
            assert_eq!(rpc.message, expected);
            assert!(rpc.data.is_none());
        }
    }
}
