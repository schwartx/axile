use std::fmt;

use serde::Serialize;

/// Public error envelope shared with the Python process bridge.
#[derive(Debug, Serialize)]
pub struct AnalysisError {
    pub code: String,
    pub error: String,
    #[serde(skip)]
    source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl AnalysisError {
    pub fn new(code: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            error: error.into(),
            source: None,
        }
    }

    pub fn caused_by(
        code: impl Into<String>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            code: code.into(),
            error: source.to_string(),
            source: Some(Box::new(source)),
        }
    }
}

// Compatibility boundary for readers/codecs that still return legacy messages.
impl From<String> for AnalysisError {
    fn from(error: String) -> Self {
        let code = error
            .split_once(':')
            .map(|(prefix, _)| prefix)
            .filter(|prefix| {
                !prefix.is_empty()
                    && prefix.len() <= 64
                    && prefix.bytes().all(|c| c.is_ascii_uppercase() || c == b'_')
            })
            .unwrap_or("ANALYSIS_ERROR")
            .to_owned();
        Self::new(code, error)
    }
}

impl fmt::Display for AnalysisError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.error)
    }
}

impl std::error::Error for AnalysisError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_deref().map(|source| source as _)
    }
}
