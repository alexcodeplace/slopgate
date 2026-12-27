//! Language-neutral checker contracts (SG-ARCH-001).
//! The composition root supplies concrete implementations to the coordinator.
use crate::config::ResolvedConfig;
use crate::report::Violation;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectResult {
    pub available: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CheckerRunResult {
    pub violations: Vec<Violation>,
    /// Infrastructure failures, never policy findings or provenance warnings.
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CheckerScope {
    Files,
    #[default]
    Project,
    Repository,
}

#[derive(Debug, Clone, Copy)]
pub struct CheckerRunOpts<'a> {
    /// The selected files, or nothing when the checker has to find its whole scope itself.
    pub files: Option<&'a [String]>,
    pub mode: &'a str,
    /// The fast tier, where a checker must not load a project.
    pub fast: bool,
}

/// Takes the checker's own findings and those of the shared engines, and returns the shared
/// ones that the checker does not report itself. Called only after a complete run.
pub type KeepShared = fn(&[Violation], Vec<Violation>) -> Vec<Violation>;

#[derive(Clone, Copy)]
pub struct Checker {
    pub id: &'static str,
    pub scope: CheckerScope,
    /// Whether the selected files alone are enough for it when one file or a commit is
    /// checked. It then also runs in the fast tier. A scan of the repository in the commit
    /// tier always reads the whole scope.
    pub selected: bool,
    pub detect: fn(&ResolvedConfig, &Value) -> DetectResult,
    pub run: fn(&ResolvedConfig, &Value, CheckerRunOpts<'_>) -> CheckerRunResult,
    pub keep_shared: Option<KeepShared>,
}
