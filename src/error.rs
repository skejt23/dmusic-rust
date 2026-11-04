//! Contextual errors and nonfatal diagnostics for binary parsing.
use crate::riff::FourCc;
use std::fmt;

/// A rejected binary asset, including its identity and absolute byte offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub asset: String,
    pub offset: u64,
    /// Container identifiers followed by the offending chunk identifier.
    pub context: Vec<FourCc>,
    pub kind: ParseErrorKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParseErrorKind {
    Truncated {
        needed: usize,
        remaining: usize,
    },
    InvalidSize(String),
    InvalidValue(String),
    LimitExceeded {
        limit: String,
        value: usize,
        maximum: usize,
    },
    InvalidUtf16,
    InvalidUtf8,
    MissingRequired(String),
    Unsupported(String),
}

impl fmt::Display for ParseErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated { needed, remaining } => {
                write!(f, "need {needed} bytes, only {remaining} remain")
            }
            Self::InvalidSize(why) => write!(f, "invalid size: {why}"),
            Self::InvalidValue(why) => write!(f, "invalid value: {why}"),
            Self::LimitExceeded {
                limit,
                value,
                maximum,
            } => write!(f, "{limit} limit exceeded: {value} > {maximum}"),
            Self::InvalidUtf16 => f.write_str("invalid UTF-16 string"),
            Self::InvalidUtf8 => f.write_str("invalid UTF-8 string"),
            Self::MissingRequired(what) => write!(f, "missing required {what}"),
            Self::Unsupported(what) => write!(f, "unsupported {what}"),
        }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at byte {}", self.asset, self.offset)?;
        for chunk in &self.context {
            write!(f, " / {chunk}")?;
        }
        write!(f, ": {}", self.kind)
    }
}
impl std::error::Error for ParseError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub offset: u64,
    pub context: Vec<FourCc>,
    pub kind: DiagnosticKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DiagnosticKind {
    LegacyEncoding(&'static str),
    UnknownChunk { id: FourCc, form: Option<FourCc> },
    Unsupported(String),
    TrailingBytes(usize),
}
