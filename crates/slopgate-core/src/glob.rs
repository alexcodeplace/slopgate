//! Glob matching with the semantics of regex-engine.mjs pathMatchesGlobs EXACTLY.
use regex::Regex;

/// One part of a glob, in the order a path has to satisfy them.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Literal(String),
    /// `*`: any run without a separator.
    Component,
    /// `**`: any run.
    Anything,
    /// `**/`: nothing, or any run that ends in a separator.
    Directories,
}

/// A glob whose only wildcards are stars. Building one needs no regex engine, and
/// each step reads the path once, so no glob can make matching backtrack.
#[derive(Debug, Clone)]
pub struct StarGlob(Vec<Step>);

impl StarGlob {
    pub fn new(glob: &str) -> Self {
        let mut steps = Vec::new();
        // The substitution order of `glob_to_regex`: `**/` first, then `**`, then `*`.
        for (index, part) in glob.split("**/").enumerate() {
            if index > 0 {
                steps.push(Step::Directories);
            }
            for (index, part) in part.split("**").enumerate() {
                if index > 0 {
                    steps.push(Step::Anything);
                }
                for (index, part) in part.split('*').enumerate() {
                    if index > 0 {
                        steps.push(Step::Component);
                    }
                    if !part.is_empty() {
                        steps.push(Step::Literal(part.to_string()));
                    }
                }
            }
        }
        Self(steps)
    }

    /// The same glob for a tool whose single star also matches separators.
    pub fn crossing_separators(glob: &str) -> Self {
        let mut pattern = Self::new(glob);
        for step in &mut pattern.0 {
            if *step == Step::Component {
                *step = Step::Anything;
            }
        }
        pattern
    }

    pub fn is_match(&self, path: &str) -> bool {
        let bytes = path.as_bytes();
        // ends[i]: the steps so far can consume exactly the first i bytes. Literals
        // start on a character boundary, so byte positions decide like characters.
        let mut ends = vec![false; bytes.len() + 1];
        ends[0] = true;
        for step in &self.0 {
            match step {
                Step::Literal(text) => {
                    let text = text.as_bytes();
                    for end in (0..ends.len()).rev() {
                        ends[end] = end
                            .checked_sub(text.len())
                            .is_some_and(|start| ends[start] && bytes[start..end] == *text);
                    }
                }
                Step::Component | Step::Anything => {
                    let mut open = false;
                    for (end, reached) in ends.iter_mut().enumerate() {
                        if *step == Step::Component && end > 0 && bytes[end - 1] == b'/' {
                            open = false;
                        }
                        open |= *reached;
                        *reached = open;
                    }
                }
                Step::Directories => {
                    let mut entered = false;
                    for (end, reached) in ends.iter_mut().enumerate() {
                        let here = *reached;
                        *reached = here || (entered && bytes[end - 1] == b'/');
                        entered |= here;
                    }
                }
            }
        }
        ends[bytes.len()]
    }
}

#[derive(Debug)]
enum PathGlob {
    Stars(StarGlob),
    Regex(Regex),
}

#[derive(Debug)]
pub struct CompiledGlobs {
    patterns: Vec<PathGlob>,
}
impl CompiledGlobs {
    pub fn new(globs: &[String]) -> Result<Self, String> {
        let mut patterns = Vec::new();
        for glob in globs {
            if glob.contains(['\0', '\u{1}']) {
                return Err("glob contains reserved control characters".into());
            }
            // `?` reaches the regex translation unescaped and keeps that meaning.
            patterns.push(if glob.contains('?') {
                PathGlob::Regex(
                    regex::RegexBuilder::new(&glob_to_regex(glob))
                        .dot_matches_new_line(true)
                        .build()
                        .map_err(|error| format!("invalid glob {glob:?}: {error}"))?,
                )
            } else {
                PathGlob::Stars(StarGlob::new(glob))
            });
        }
        Ok(Self { patterns })
    }
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }
    pub fn is_match(&self, path: &str) -> bool {
        self.patterns.iter().any(|pattern| match pattern {
            PathGlob::Stars(glob) => glob.is_match(path),
            PathGlob::Regex(regex) => regex.is_match(path),
        })
    }
}

const META: &[char] = &['.', '+', '^', '$', '{', '}', '(', ')', '|', '[', ']', '\\'];

pub fn path_matches_globs(path: &str, globs: &[String]) -> bool {
    if globs.is_empty() {
        return false;
    }
    globs.iter().any(|g| {
        let re = glob_to_regex(g);
        Regex::new(&re).map(|r| r.is_match(path)).unwrap_or(false)
    })
}

fn glob_to_regex(glob: &str) -> String {
    // 1. escape regex metachars (note: '*' is NOT escaped — handled next)
    let mut s = String::with_capacity(glob.len() * 2);
    for c in glob.chars() {
        if META.contains(&c) {
            s.push('\\');
        }
        s.push(c);
    }
    // 2. sentinel substitutions in the SAME order as the JS chain
    let s = s.replace("**/", "\u{0}").replace("**", "\u{1}");
    let s = s.replace('*', "[^/]*");
    let s = s.replace('\u{0}', "(?:.*/)?").replace('\u{1}', ".*");
    format!("^{s}$")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn glob_matches_js_oracle() {
        let p = format!(
            "{}/tests/parity_vectors/glob.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let cases: Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        for c in cases.as_array().unwrap() {
            let g = c["glob"].as_str().unwrap();
            let path = c["path"].as_str().unwrap();
            assert_eq!(
                path_matches_globs(path, &[g.to_string()]),
                c["match"].as_bool().unwrap(),
                "glob={g} path={path}"
            );
        }
    }

    /// Every short glob over stars, separators and a letter decides every short path
    /// exactly as the regex translation it replaces.
    #[test]
    fn star_globs_equal_the_regex_translation() {
        fn words(alphabet: &[&str], length: usize) -> Vec<String> {
            let mut all = vec![String::new()];
            let mut last = all.clone();
            for _ in 0..length {
                last = last
                    .iter()
                    .flat_map(|word| alphabet.iter().map(move |part| format!("{word}{part}")))
                    .collect();
                all.extend(last.iter().cloned());
            }
            all
        }
        let mut globs = words(&["*", "/", "a"], 4);
        globs.extend(
            [
                "**/*.test.*",
                "src/**/[id]/*.x",
                "a+(b)/{c}/**",
                "***/x",
                "**/**",
                "*/**/*",
                "**/**/x",
                "é*é",
                "**é/*",
                "x/**/",
                "\\*",
            ]
            .map(String::from),
        );
        let mut paths = words(&["/", "a", "é"], 4);
        paths.extend(
            [
                "src/a.test.x",
                "src/p/[id]/v.x",
                "a+(b)/{c}/d/e",
                "x",
                "a/x",
                "x/y/",
                "line\nbreak/a",
                "\\a",
            ]
            .map(String::from),
        );
        for glob in &globs {
            let translated = regex::RegexBuilder::new(&glob_to_regex(glob))
                .dot_matches_new_line(true)
                .build()
                .unwrap();
            let stars = StarGlob::new(glob);
            for path in &paths {
                assert_eq!(
                    stars.is_match(path),
                    translated.is_match(path),
                    "glob={glob:?} path={path:?}"
                );
            }
        }
    }

    #[test]
    fn crossing_stars_match_nested_paths() {
        let glob = StarGlob::crossing_separators("src/*Row.x");
        assert!(glob.is_match("src/TableRow.x"));
        assert!(glob.is_match("src/deep/er/TableRow.x"));
        assert!(!glob.is_match("lib/TableRow.x"));
    }

    #[test]
    fn many_stars_do_not_backtrack() {
        let started = std::time::Instant::now();
        assert!(!StarGlob::new(&"*a".repeat(40)).is_match(&"a".repeat(4_000).replace('a', "ab")));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn question_marks_keep_their_regex_meaning() {
        let globs = CompiledGlobs::new(&["src/ab?.x".into()]).unwrap();
        assert!(globs.is_match("src/a.x"));
        assert!(globs.is_match("src/ab.x"));
        assert!(!globs.is_match("src/abc.x"));
    }

    #[test]
    fn empty_globs_never_match() {
        assert!(!path_matches_globs("a.ts", &[]));
    }

    #[test]
    fn single_star_does_not_cross_slash() {
        assert!(path_matches_globs("src/x.ts", &["src/*.ts".into()]));
        assert!(!path_matches_globs("src/x/y.ts", &["src/*.ts".into()])); // unhappy
    }
}
