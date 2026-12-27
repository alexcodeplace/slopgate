//! Composition of concrete checker adapters.
use crate::checkers::actionlint;
use crate::checkers::depcruise;
use crate::checkers::diff_shape;
use crate::checkers::jscpd;
use crate::checkers::knip;
use crate::checkers::leakscan;
use crate::checkers::oxlint;
use crate::checkers::shellcheck;
use crate::checkers::tsc;
use crate::checkers::type_coverage;
use crate::checkers::typos;
pub use slopgate_core::checkers::index::*;

/// Built-in checkers, in execution order (mirrors `src/checkers/index.mjs`). They run in the
/// commit tier; those marked `selected` also run in the fast tier.
pub static CHECKERS: &[Checker] = &[
    Checker {
        id: "cargo-check",
        scope: CheckerScope::Project,
        selected: false,
        detect: crate::checkers::cargo_check::detect,
        run: crate::checkers::cargo_check::run,
        keep_shared: None,
    },
    Checker {
        id: "tsc",
        scope: CheckerScope::Project,
        selected: false,
        detect: tsc::detect,
        run: tsc::run,
        keep_shared: None,
    },
    Checker {
        id: "knip",
        scope: CheckerScope::Repository,
        selected: false,
        detect: knip::detect,
        run: knip::run,
        keep_shared: None,
    },
    Checker {
        id: "oxlint",
        scope: CheckerScope::Project,
        selected: true,
        detect: oxlint::detect,
        run: oxlint::run,
        keep_shared: Some(oxlint::keep_shared),
    },
    Checker {
        id: "jscpd",
        scope: CheckerScope::Repository,
        selected: false,
        detect: jscpd::detect,
        run: jscpd::run,
        keep_shared: None,
    },
    Checker {
        id: "depcruise",
        scope: CheckerScope::Repository,
        selected: false,
        detect: depcruise::detect,
        run: depcruise::run,
        keep_shared: None,
    },
    Checker {
        id: "leakscan",
        scope: CheckerScope::Project,
        selected: false,
        detect: leakscan::detect,
        run: leakscan::run,
        keep_shared: None,
    },
    Checker {
        id: "type-coverage",
        scope: CheckerScope::Project,
        selected: false,
        detect: type_coverage::detect,
        run: type_coverage::run,
        keep_shared: None,
    },
    Checker {
        id: "shellcheck",
        scope: CheckerScope::Project,
        selected: false,
        detect: shellcheck::detect,
        run: shellcheck::run,
        keep_shared: None,
    },
    Checker {
        id: "actionlint",
        scope: CheckerScope::Project,
        selected: false,
        detect: actionlint::detect,
        run: actionlint::run,
        keep_shared: None,
    },
    Checker {
        id: "typos",
        scope: CheckerScope::Project,
        selected: false,
        detect: typos::detect,
        run: typos::run,
        keep_shared: None,
    },
    Checker {
        id: "diff-shape",
        scope: CheckerScope::Files,
        selected: false,
        detect: diff_shape::detect,
        run: diff_shape::run,
        keep_shared: None,
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkers_registry_order_matches_js() {
        let ids: Vec<&str> = CHECKERS.iter().map(|c| c.id).collect();
        assert_eq!(
            ids,
            vec![
                "cargo-check",
                "tsc",
                "knip",
                "oxlint",
                "jscpd",
                "depcruise",
                "leakscan",
                "type-coverage",
                "shellcheck",
                "actionlint",
                "typos",
                "diff-shape"
            ]
        );
    }
}
