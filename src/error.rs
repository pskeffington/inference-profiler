use std::fmt;
use std::io;

use crate::json::JsonError;

#[derive(Debug)]
pub enum ProfilerError {
    Configuration(String),
    Database(String),
    Execution(String),
    Io { context: String, source: io::Error },
    Json(JsonError),
    Usage(String),
}

impl fmt::Display for ProfilerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProfilerError::Configuration(detail) => {
                write!(formatter, "configuration error: {detail}")
            }
            ProfilerError::Database(detail) => write!(formatter, "database error: {detail}"),
            ProfilerError::Execution(detail) => write!(formatter, "execution error: {detail}"),
            ProfilerError::Io { context, source } => write!(formatter, "{context}: {source}"),
            ProfilerError::Json(source) => write!(formatter, "{source}"),
            ProfilerError::Usage(detail) => write!(formatter, "usage error: {detail}"),
        }
    }
}

impl std::error::Error for ProfilerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ProfilerError::Io { source, .. } => Some(source),
            ProfilerError::Json(source) => Some(source),
            _ => None,
        }
    }
}

impl From<JsonError> for ProfilerError {
    fn from(source: JsonError) -> Self {
        ProfilerError::Json(source)
    }
}
