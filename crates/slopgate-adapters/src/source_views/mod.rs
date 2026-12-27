//! Code in files that the structural engine has no parser for.
mod astro;

use slopgate_core::source_view::SourceView;

pub static SOURCE_VIEWS: &[SourceView] = &[SourceView {
    suffix: ".astro",
    language: "typescript",
    code: astro::code,
}];
