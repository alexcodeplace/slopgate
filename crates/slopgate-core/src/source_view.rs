//! Files whose code the structural engine cannot parse as they are (SG-ARCH-002).
//!
//! ast-grep skips a file it has no parser for, and says nothing about it. Such a file often
//! still holds code in a language it does parse. An adapter knows how to find that code; the
//! core only knows that a file name ending belongs to a view.

/// Reads the code out of one kind of file.
#[derive(Debug, Clone, Copy)]
pub struct SourceView {
    /// The ending of the file names, with its dot.
    pub suffix: &'static str,
    /// What the structural engine calls the language of the code.
    pub language: &'static str,
    /// The code alone. Everything stays on its line, so that findings keep their location.
    pub code: fn(&str) -> String,
}

impl PartialEq for SourceView {
    fn eq(&self, other: &Self) -> bool {
        (self.suffix, self.language) == (other.suffix, other.language)
    }
}

impl Eq for SourceView {}
