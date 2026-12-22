use std::path::PathBuf;

use psy_ast::Location;
use thiserror::Error as ThisError;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, ThisError)]
pub enum Error {
    #[error("{0}")]
    CommonError(#[from] psy_common::Error),
    #[error("{0}")]
    IoError(#[from] std::io::Error),
    #[error("File could not be resolved")]
    FileUnresolved,
    #[error("File parsed multiple times: {0}")]
    FileParsedMultipleTimes(PathBuf),
    #[error("No entry module found in {0}")]
    NoEntryModule(PathBuf),
    #[error("Invalid module name")]
    InvalidModuleName,
    #[error("Extern function can only be defined in std")]
    ExternFnNotInStd,
    #[error("Missing function body")]
    FunctionBodyMissing,
    #[error("Invalid self parameter")]
    InvalidSelfParameter,
    #[error("unexpected end of file")]
    UnexpectedEof { expected: Vec<ExpectedToken>, location: Location },
    #[error("unexpected token {found}")]
    UnexpectedToken {
        found: String,
        expected: Vec<ExpectedToken>,
        location: Location,
    },
    #[error("unsupported syntax: {feature}")]
    UnsupportedSyntax { feature: String, location: Location },
    #[error("duplicate field `{name}`")]
    DuplicateField { name: String, location: Location },
    #[error("lexical error")]
    LexicalError { location: Location },
}

/// A displayable token expectation for error reporting.
#[derive(Debug, Clone, PartialEq)]
pub enum ExpectedToken {
    Keyword(&'static str),
    Symbol(String),
    Literal,
    Ident,
    Type,
    Expression,
    Statement,
    Eof,
}

impl std::fmt::Display for ExpectedToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Keyword(s) => write!(f, "{}", s),
            Self::Symbol(s) => write!(f, "{}", s),
            Self::Literal => write!(f, "literal"),
            Self::Ident => write!(f, "identifier"),
            Self::Type => write!(f, "type"),
            Self::Expression => write!(f, "expression"),
            Self::Statement => write!(f, "statement"),
            Self::Eof => write!(f, "end of file"),
        }
    }
}

impl ExpectedToken {
    /// Classify a concrete token for parser diagnostics.
    pub fn from_token<'src>(t: &psy_lexer::Token<'src>) -> Self {
        use psy_lexer::Token::*;
        match t {
            KeywordConst | KeywordLet | KeywordMut | KeywordFn | KeywordStruct | KeywordImpl | KeywordTrait | KeywordReturn
            | KeywordMatch | KeywordIf | KeywordElse | KeywordWhile | KeywordFor | KeywordIn | KeywordWhere | KeywordAs | KeywordType
            | KeywordExtern | KeywordMod | KeywordUse | KeywordSelf | KeywordCrate | KeywordSuper | KeywordPub => {
                Self::Keyword("keyword")
            }
            Ident(_) => Self::Ident,
            U64(_) | U32(_) | U128(_) | U256(_) | FeltLiteral(_) | Bool(_) | String(_) => Self::Literal,
            TypeBool | TypeFelt | TypeU64 | TypeU128 | TypeU256 | TypeU32 | TypeArray | TypeSelf => Self::Type,
            _ => Self::Symbol(format!("{t:?}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use psy_common::FileId;
    use psy_lexer::Token;

    use super::*;

    #[test]
    fn expected_token_display_and_classification_cover_all_variants() {
        assert_eq!(ExpectedToken::Keyword("fn").to_string(), "fn");
        assert_eq!(ExpectedToken::Symbol(";".into()).to_string(), ";");
        assert_eq!(ExpectedToken::Literal.to_string(), "literal");
        assert_eq!(ExpectedToken::Ident.to_string(), "identifier");
        assert_eq!(ExpectedToken::Type.to_string(), "type");
        assert_eq!(ExpectedToken::Expression.to_string(), "expression");
        assert_eq!(ExpectedToken::Statement.to_string(), "statement");
        assert_eq!(ExpectedToken::Eof.to_string(), "end of file");

        for kw in [
            Token::KeywordConst, Token::KeywordLet, Token::KeywordMut, Token::KeywordFn,
            Token::KeywordStruct, Token::KeywordImpl, Token::KeywordTrait, Token::KeywordReturn,
            Token::KeywordMatch, Token::KeywordIf, Token::KeywordElse, Token::KeywordWhile,
            Token::KeywordFor, Token::KeywordIn, Token::KeywordWhere, Token::KeywordAs,
            Token::KeywordType, Token::KeywordExtern, Token::KeywordMod, Token::KeywordUse,
            Token::KeywordSelf, Token::KeywordCrate, Token::KeywordSuper, Token::KeywordPub,
        ] {
            assert_eq!(ExpectedToken::from_token(&kw), ExpectedToken::Keyword("keyword"));
        }

        assert_eq!(ExpectedToken::from_token(&Token::Ident("x")), ExpectedToken::Ident);

        for lit in [
            Token::U64(1), Token::U32(1), Token::U128([0; 4]), Token::U256([0; 8]),
            Token::FeltLiteral(1), Token::Bool(true), Token::String("s"),
        ] {
            assert_eq!(ExpectedToken::from_token(&lit), ExpectedToken::Literal);
        }

        for ty in [
            Token::TypeBool, Token::TypeFelt, Token::TypeU64, Token::TypeU128,
            Token::TypeU256, Token::TypeU32, Token::TypeArray, Token::TypeSelf,
        ] {
            assert_eq!(ExpectedToken::from_token(&ty), ExpectedToken::Type);
        }

        assert_eq!(ExpectedToken::from_token(&Token::OperatorAdd), ExpectedToken::Symbol("OperatorAdd".into()));
    }

    #[test]
    fn error_display_formats_every_parser_variant() {
        let loc = Location::new(FileId(0), 1, 2);
        let cases = [
            (Error::FileUnresolved, "File could not be resolved"),
            (Error::FileParsedMultipleTimes(PathBuf::from("a.psy")), "File parsed multiple times: a.psy"),
            (Error::NoEntryModule(PathBuf::from("pkg")), "No entry module found in pkg"),
            (Error::InvalidModuleName, "Invalid module name"),
            (Error::ExternFnNotInStd, "Extern function can only be defined in std"),
            (Error::FunctionBodyMissing, "Missing function body"),
            (Error::InvalidSelfParameter, "Invalid self parameter"),
            (Error::UnexpectedEof { expected: vec![ExpectedToken::Eof], location: loc }, "unexpected end of file"),
            (Error::UnexpectedToken { found: "Plus".into(), expected: vec![ExpectedToken::Expression], location: loc }, "unexpected token Plus"),
            (Error::UnsupportedSyntax { feature: "empty".into(), location: loc }, "unsupported syntax: empty"),
            (Error::DuplicateField { name: "x".into(), location: loc }, "duplicate field `x`"),
            (Error::LexicalError { location: loc }, "lexical error"),
        ];
        for (err, expected) in cases {
            assert_eq!(err.to_string(), expected);
        }
    }
}
