//! The TypeScript in an Astro component: the frontmatter, the expressions in the markup and
//! the scripts. Markup, text, styles and HTML comments are left out, so no rule can take a
//! sentence for code, and no rule about markup applies here.
//!
//! The markup becomes one array. Each expression in it is an element and each script a
//! function: `<p class={a}>text {b}</p>` reads `[a,b,]`. Markup inside an expression
//! becomes an array of its own. Every line break stays, so lines keep their numbers.

/// Nothing people write is nested this deeply. Deeper markup is skipped, not followed.
const MAX_DEPTH: usize = 100;

const VOID_ELEMENTS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track",
    "wbr",
];

/// Words that an operand follows, so that a slash behind them starts an expression and a
/// smaller-than sign starts markup.
const BEFORE_OPERAND: &[&str] = &[
    "return", "case", "default", "typeof", "else", "do", "in", "of", "await", "yield", "void",
    "delete", "new",
];

pub fn code(source: &str) -> String {
    let mut reader = Reader {
        source,
        at: 0,
        depth: 0,
        code: String::with_capacity(source.len()),
    };
    reader.frontmatter();
    reader.code.push_str(";[");
    reader.markup(false);
    reader.code.push_str("];");
    reader.code
}

struct Reader<'a> {
    source: &'a str,
    /// Always at the start of a character.
    at: usize,
    depth: usize,
    code: String,
}

impl Reader<'_> {
    fn rest(&self) -> &str {
        &self.source[self.at..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    /// Moves to a byte position and keeps only the line breaks before it.
    fn skip_to(&mut self, end: usize) {
        let breaks = self.source[self.at..end].matches('\n').count();
        self.code.extend(std::iter::repeat_n('\n', breaks));
        self.at = end;
    }

    fn copy_to(&mut self, end: usize) {
        self.code.push_str(&self.source[self.at..end]);
        self.at = end;
    }

    /// The position behind the next occurrence of `text`, or the end of the file.
    fn behind(&self, text: &str) -> usize {
        self.rest()
            .find(text)
            .map_or(self.source.len(), |found| self.at + found + text.len())
    }

    fn skip_character(&mut self) {
        if let Some(character) = self.peek() {
            self.skip_to(self.at + character.len_utf8());
        }
    }

    /// The fences stand at the start of a line, and only white space comes before the first.
    fn frontmatter(&mut self) {
        let text = self.source.trim_start_matches('\u{feff}').trim_start();
        if !text.starts_with("---") {
            return;
        }
        self.skip_to(self.source.len() - text.len() + 3);
        let mut end = self.at;
        for (index, line) in self.source[self.at..].split_inclusive('\n').enumerate() {
            // Behind the first fence nothing can close it.
            if index == 0 {
                end += line.len();
                continue;
            }
            let indentation = line.len() - line.trim_start().len();
            if line[indentation..].starts_with("---") {
                self.copy_to(end + indentation);
                self.skip_to(end + indentation + 3);
                return;
            }
            end += line.len();
        }
        self.copy_to(self.source.len());
    }

    /// Reads markup to the end of the file or, inside an expression, to the end of the
    /// elements that start here.
    fn markup(&mut self, in_expression: bool) {
        let mut open = 0usize;
        while let Some(character) = self.peek() {
            let next = self.rest()[character.len_utf8()..].chars().next();
            match character {
                '<' if self.rest().starts_with("<!--") => self.skip_to(self.behind("-->")),
                '<' if next == Some('/') => {
                    self.skip_to(self.behind(">"));
                    open = open.saturating_sub(1);
                }
                '<' if starts_tag(next) => open += usize::from(self.tag()),
                '{' => {
                    self.at += 1;
                    self.expression();
                    self.code.push(',');
                    continue;
                }
                // Not possible in text, so an element was left open.
                '}' if in_expression => return,
                _ => {
                    self.skip_character();
                    continue;
                }
            }
            if in_expression && open == 0 {
                let mut following = self.rest().trim_start().chars();
                if following.next() != Some('<') || !starts_tag(following.next()) {
                    return;
                }
            }
        }
    }

    /// Reads a tag and says whether it leaves an element open. The content of scripts,
    /// styles and raw elements is read here, because it is not markup.
    fn tag(&mut self) -> bool {
        let start = self.at;
        self.at += 1;
        let name = self
            .rest()
            .split(|character: char| {
                !character.is_ascii_alphanumeric() && !"_.:-!".contains(character)
            })
            .next()
            .unwrap_or_default()
            .to_string();
        self.at += name.len();
        loop {
            match self.peek() {
                None => return false,
                Some('>') => {
                    self.at += 1;
                    break;
                }
                Some('/') if self.rest().starts_with("/>") => {
                    self.at += 2;
                    return false;
                }
                Some(quote @ ('"' | '\'')) => {
                    self.at += 1;
                    self.skip_to(self.behind(&quote.to_string()));
                }
                Some('`') => {
                    self.template();
                    self.code.push(',');
                }
                Some('{') => {
                    self.at += 1;
                    self.expression();
                    self.code.push(',');
                }
                Some(_) => self.skip_character(),
            }
        }
        let attributes = &self.source[start..self.at];
        let is_script = name == "script";
        if is_script || name == "style" || attributes.contains("is:raw") {
            let is_code = is_script && holds_code(attributes);
            let end = self
                .rest()
                .find(&format!("</{name}"))
                .map_or(self.source.len(), |found| self.at + found);
            if is_code {
                self.code.push_str("()=>{");
                self.copy_to(end);
                self.code.push_str("},");
            }
            self.skip_to(end);
            self.skip_to(self.behind(">"));
            return false;
        }
        !name.starts_with('!') && !VOID_ELEMENTS.contains(&name.as_str())
    }

    /// Copies an expression up to the brace that closes it, which is read but not copied.
    fn expression(&mut self) {
        if self.depth == MAX_DEPTH {
            self.skip_to(self.behind("}"));
            return;
        }
        self.depth += 1;
        let start = self.code.len();
        while let Some(character) = self.peek() {
            let rest = self.rest();
            match character {
                '}' => {
                    self.at += 1;
                    break;
                }
                '{' => {
                    self.copy_to(self.at + 1);
                    self.expression();
                    self.code.push('}');
                }
                '"' | '\'' => self.quoted(character),
                '`' => self.template(),
                '/' if rest.starts_with("//") => {
                    let line = rest.find('\n').unwrap_or(rest.len());
                    self.copy_to(self.at + line);
                }
                '/' if rest.starts_with("/*") => self.copy_to(self.behind("*/")),
                '/' if expects_operand(&self.code[start..]) => self.regular_expression(),
                '<' if starts_tag(rest[1..].chars().next())
                    && expects_operand(&self.code[start..]) =>
                {
                    self.code.push('[');
                    self.markup(true);
                    self.code.push(']');
                }
                _ => self.copy_to(self.at + character.len_utf8()),
            }
        }
        self.depth -= 1;
    }

    /// Copies a string. One that is not closed ends with its line.
    fn quoted(&mut self, quote: char) {
        self.delimited(|character| character == quote);
    }

    fn regular_expression(&mut self) {
        let mut in_class = false;
        self.delimited(|character| {
            match character {
                '[' => in_class = true,
                ']' => in_class = false,
                _ => {}
            }
            character == '/' && !in_class
        });
    }

    fn delimited(&mut self, mut closes: impl FnMut(char) -> bool) {
        let mut characters = self.rest().char_indices().skip(1);
        let mut end = self.source.len();
        while let Some((offset, character)) = characters.next() {
            if character == '\\' {
                characters.next();
            } else if character == '\n' {
                end = self.at + offset;
                break;
            } else if closes(character) {
                end = self.at + offset + character.len_utf8();
                break;
            }
        }
        self.copy_to(end);
    }

    fn template(&mut self) {
        self.copy_to(self.at + 1);
        while let Some(character) = self.peek() {
            match character {
                '`' => {
                    self.copy_to(self.at + 1);
                    return;
                }
                '\\' => {
                    let escaped = self.rest()[1..].chars().next().map_or(0, char::len_utf8);
                    self.copy_to(self.at + 1 + escaped);
                }
                '$' if self.rest().starts_with("${") => {
                    self.copy_to(self.at + 2);
                    self.expression();
                    self.code.push('}');
                }
                _ => self.copy_to(self.at + character.len_utf8()),
            }
        }
    }
}

/// Whether a smaller-than sign in front of this character starts a tag, a fragment or a
/// comment.
fn starts_tag(next: Option<char>) -> bool {
    next.is_some_and(|next| next.is_ascii_alphabetic() || matches!(next, '>' | '!'))
}

/// A script with another type holds data for the page.
fn holds_code(attributes: &str) -> bool {
    !attributes.contains("type=")
        || ["module", "javascript", "typescript"]
            .iter()
            .any(|kind| attributes.contains(kind))
}

/// Whether the code so far is followed by an operand rather than an operator.
fn expects_operand(code: &str) -> bool {
    let code = code.trim_end();
    let Some(last) = code.chars().next_back() else {
        return true;
    };
    if last.is_alphanumeric() || matches!(last, '_' | '$') {
        let word = code
            .rsplit(|character: char| !character.is_alphanumeric() && !"_$".contains(character))
            .next()
            .unwrap_or_default();
        return BEFORE_OPERAND.contains(&word);
    }
    // Behind a comment either is possible, and an operand is by far the more frequent.
    "(,=:[!&|?{;>+-*%~^".contains(last) || code.ends_with("*/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_code_of_a_component_is_left() {
        for (source, expected) in [
            (
                "---\nconst a = 1;\n---\n<p>as any</p>\n",
                "\nconst a = 1;\n;[\n\n];",
            ),
            ("\n  ---\na()\n---", "\n\na()\n;[];"),
            ("---\nunclosed", "\nunclosed;[];"),
            ("<p>no fences --- here</p>", ";[];"),
            (
                "<p class={a} id=\"{b}\" {c} {...d}>it's {e}</p>",
                ";[a,c,...d,e,];",
            ),
            ("<a href=`/${x}/` />", ";[`/${x}/`,];"),
            ("<!-- {a} --> <br> {b}", ";[b,];"),
            ("<!doctype html>{/* c */}{ }", ";[/* c */, ,];"),
            // Code that looks like markup, and markup that looks like code.
            ("{a < b && c > d}", ";[a < b && c > d,];"),
            ("{f<string>(x)}", ";[f<string>(x),];"),
            (
                "{/[}\"/]/.test(s) ? '}' : \"{\"}",
                ";[/[}\"/]/.test(s) ? '}' : \"{\",];",
            ),
            (
                "{l.map((i: any) => <li a={i!}>it's {i}</li>)}",
                ";[l.map((i: any) => [i!,i,]),];",
            ),
            ("{a && <br>}{b}", ";[a && [],b,];"),
            ("{a ? <A/> : <><b>{x}</b> <i/></>}", ";[a ? [] : [x,],];"),
            (
                "{a.map(() => { return <p>unclosed })}{b}",
                ";[a.map(() => { return []}),b,];",
            ),
            ("{({ a: { b: 1 } }).a}", ";[({ a: { b: 1 } }).a,];"),
            ("<style>.a { color: red }</style>{a}", ";[a,];"),
            (
                "<script>\nconst { a } = b < c;\n</script>",
                ";[()=>{\nconst { a } = b < c;\n},];",
            ),
            (
                "<script type=\"application/ld+json\">{\"a\": 1}</script>",
                ";[];",
            ),
            ("<script type=\"module\">a()</script>", ";[()=>{a()},];"),
            ("<pre is:raw>{ not code }</pre>{a}", ";[a,];"),
            (
                "{`${a ? <b>{c}</b> : \"}\"}`}",
                ";[`${a ? [c,] : \"}\"}`,];",
            ),
        ] {
            assert_eq!(code(source), expected, "{source:?}");
        }
    }

    #[test]
    fn every_line_keeps_its_number_whatever_the_file_holds() {
        let parts = [
            "---\n",
            "<p\n a=\"\n\">",
            "</p>",
            "{a\n&& ",
            "}",
            "<b>\n",
            "`\n${",
            "\"",
            "'",
            "//",
            "/*\n",
            "*/",
            "<!--\n",
            "-->",
            "<script>\n",
            "</script\n>",
            "<style>\n",
            "\\",
            "/",
            "א",
            "\r\n",
            "<",
            ">",
            "is:raw",
        ];
        let mut state = 7u64;
        for _ in 0..20_000 {
            let mut source = String::new();
            for _ in 0..12 {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                source.push_str(parts[(state >> 33) as usize % parts.len()]);
            }
            let lines = |text: &str| text.matches('\n').count();
            assert_eq!(lines(&code(&source)), lines(&source), "{source:?}");
        }
        let deep = "{<a>".repeat(100_000);
        assert!(code(&deep).len() < deep.len());
    }
}
