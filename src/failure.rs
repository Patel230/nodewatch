//! Errors a person can act on and a program can tell apart.

use serde::Serialize;
use std::io::ErrorKind;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Failure {
    pub code: &'static str,
    pub message: String,
    pub hint: Option<String>,
    #[serde(rename = "exit_code")]
    pub exit: u8,
}

impl Failure {
    fn new(code: &'static str, exit: u8, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            hint: None,
            exit,
        }
    }
    pub fn usage(message: impl Into<String>) -> Self {
        Self::new("usage", 64, message)
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("not_found", 66, message)
    }
    #[allow(dead_code)] // not used on every platform
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new("unavailable", 69, message)
    }
    pub fn failed(message: impl Into<String>) -> Self {
        Self::new("failed", 70, message)
    }
    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

impl From<anyhow::Error> for Failure {
    fn from(e: anyhow::Error) -> Self {
        let kind = e
            .chain()
            .find_map(|c| c.downcast_ref::<std::io::Error>())
            .map(std::io::Error::kind);
        let message = format!("{e:#}");
        match kind {
            Some(ErrorKind::NotFound) => Self::not_found(message),
            Some(ErrorKind::PermissionDenied) => {
                Self::new("permission_denied", 77, message).hint("try again with sudo")
            }
            _ => Self::failed(message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    #[test]
    fn io_errors_keep_their_kind() {
        let e = std::fs::read("/nonexistent/x").context("reading x");
        let f = Failure::from(e.unwrap_err());
        assert_eq!((f.code, f.exit), ("not_found", 66));
        assert!(f.message.starts_with("reading x: "));
        assert_eq!(Failure::from(anyhow::anyhow!("x")).exit, 70);
    }
}
