//! What a host call can fail with.

use thiserror::Error;

/// What a host call can fail with: a kernel failure carries the kernel's own `(code, status)`; the rest are this shell's.
#[derive(Debug, Error)]
pub enum HostError {
    /// A kernel failure: it keeps the `(code, status)` and class the kernel's table names, the same on every host.
    #[error("{message}")]
    Refused { message: String, refusal: orbital_core::failure::Refusal, kind: orbital_core::failure::FailureKind },

    /// The shell was configured wrongly.
    #[error("Configuration error: {0}")]
    Configuration(String),

    /// The HTTP body is not JSON of the shape asked for.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

impl HostError {
    /// The `(code, status)` this error is answered with.
    pub fn refusal(&self) -> orbital_core::failure::Refusal {
        use orbital_core::failure::Refusal;
        match self {
            HostError::Refused { refusal, .. } => *refusal,
            HostError::Json(_) => Refusal::INVALID_REQUEST,
            HostError::Configuration(_) => Refusal::EVENT_PROCESSING_ERROR,
        }
    }

    /// The class of failure this is, as an answer's `kind` names it.
    pub fn kind(&self) -> orbital_core::failure::FailureKind {
        use orbital_core::failure::FailureKind;
        match self {
            HostError::Refused { kind, .. } => *kind,
            HostError::Json(_) => FailureKind::Invalid,
            HostError::Configuration(_) => FailureKind::Failed,
        }
    }
}
