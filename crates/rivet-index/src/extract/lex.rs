//! A small lexer shared by the language extractors. It removes comments,
//! turns string literals into single tokens and keeps line and column, so
//! extractors match on tokens instead of raw text and are never fooled by
//! a keyword inside a comment or a string.

/// Which comment and string syntax to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Syntax {
    /// `//`, nested `/* */`, `"..."`, raw strings, char literals vs lifetimes.
    Rust,
    /// `#`, single, double and triple quotes with prefixes.
    Python,
    /// `//`, `/* */`, quotes, template literals, regex literals.
    Js,
}

/// What a token is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// An identifier or keyword.
    Ident(String),
    /// A string literal's contents (escapes left as written).
    Str(String),
    /// A number literal.
    Num,
    /// One punctuation character.
    Punct(char),
}

/// A token and where it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tok {
    /// What it is.
    pub kind: Kind,
    /// 1-based line.
    pub line: u32,
    /// 0-based column, in characters.
    pub col: u32,
}

impl Tok {
    /// True when the token is the identifier `s`.
    pub fn is(&self, s: &str) -> bool {
        matches!(&self.kind, Kind::Ident(i) if i == s)
    }

    /// True when the token is the punctuation `c`.
    pub fn is_p(&self, c: char) -> bool {
        self.kind == Kind::Punct(c)
    }

    /// The identifier text, if it is one.
    pub fn ident(&self) -> Option<&str> {
        match &self.kind {
            Kind::Ident(s) => Some(s),
            _ => None,
        }
    }

    /// The line the token ends on: later than [`Tok::line`] only for a
    /// string that spans lines.
    pub fn last_line(&self) -> u32 {
        self.line + self.str().map_or(0, |s| s.matches('\n').count() as u32)
    }

    /// The string contents, if it is a string.
    pub fn str(&self) -> Option<&str> {
        match &self.kind {
            Kind::Str(s) => Some(s),
            _ => None,
        }
    }
}

struct Cursor<'a> {
    c: &'a [char],
    i: usize,
    line: u32,
    col: u32,
}

impl Cursor<'_> {
    fn peek(&self, n: usize) -> Option<char> {
        self.c.get(self.i + n).copied()
    }
    /// True when the quote coming next has a partner later on its line; or
    /// the line ends in a `\`, which carries a string on to the next. In JSX
    /// `text`, the partner is outside `{...}` and before the next tag.
    fn quote_closes(&self, text: bool) -> bool {
        let quote = self.peek(0);
        let mut last = None;
        let mut depth = 0u32;
        for &c in self.c[self.i..].iter().skip(1) {
            if Some(c) == quote && depth == 0 {
                return true;
            }
            match c {
                '\n' => return last == Some('\\'),
                '<' if text && depth == 0 => return false,
                '{' if text => depth += 1,
                '}' => depth = depth.saturating_sub(1),
                _ => {}
            }
            if c != '\r' {
                last = Some(c);
            }
        }
        false
    }
    /// The character before the next one.
    fn before(&self) -> Option<char> {
        self.i.checked_sub(1).and_then(|i| self.c.get(i)).copied()
    }
    fn bump(&mut self) -> Option<char> {
        let ch = self.c.get(self.i).copied()?;
        self.i += 1;
        if ch == '\n' {
            self.line += 1;
            self.col = 0;
        } else {
            self.col += 1;
        }
        Some(ch)
    }
    fn starts_with(&self, s: &str) -> bool {
        s.chars().enumerate().all(|(k, ch)| self.peek(k) == Some(ch))
    }
    /// Reads a quoted string body up to `quote` (already consumed),
    /// honouring backslash escapes unless `raw`.
    fn quoted(&mut self, quote: &str, raw: bool) -> String {
        self.quoted_until(quote, raw, false)
    }

    /// As [`Cursor::quoted`]; with `line_ends`, an unescaped newline also
    /// ends the string, as it does for JavaScript `'` and `"` strings.
    fn quoted_until(&mut self, quote: &str, raw: bool, line_ends: bool) -> String {
        let mut out = String::new();
        while let Some(ch) = self.peek(0) {
            if line_ends && ch == '\n' {
                return out;
            }
            if self.starts_with(quote) {
                for _ in 0..quote.chars().count() {
                    self.bump();
                }
                return out;
            }
            let ch = self.bump().unwrap_or(' ');
            if ch == '\\' && !raw {
                if let Some(next) = self.bump() {
                    out.push('\\');
                    out.push(next);
                }
                continue;
            }
            out.push(ch);
        }
        out
    }
}

/// Splits `src` into tokens. Never fails: unterminated strings or comments
/// run to the end of the input.
pub fn lex(src: &str, syntax: Syntax) -> Vec<Tok> {
    let chars: Vec<char> = src.chars().collect();
    let mut cur = Cursor { c: &chars, i: 0, line: 1, col: 0 };
    let mut toks: Vec<Tok> = Vec::new();
    while let Some(ch) = cur.peek(0) {
        let (line, col) = (cur.line, cur.col);
        let push = |toks: &mut Vec<Tok>, kind| toks.push(Tok { kind, line, col });
        if ch.is_whitespace() {
            cur.bump();
        } else if syntax != Syntax::Python && cur.starts_with("//") {
            while cur.peek(0).is_some_and(|c| c != '\n') {
                cur.bump();
            }
        } else if syntax != Syntax::Python && cur.starts_with("/*") {
            cur.bump();
            cur.bump();
            let mut depth = 1;
            while depth > 0 && cur.peek(0).is_some() {
                if syntax == Syntax::Rust && cur.starts_with("/*") {
                    depth += 1;
                    cur.bump();
                } else if cur.starts_with("*/") {
                    depth -= 1;
                    cur.bump();
                }
                cur.bump();
            }
        } else if syntax == Syntax::Python && ch == '#' {
            while cur.peek(0).is_some_and(|c| c != '\n') {
                cur.bump();
            }
        } else if ch.is_alphabetic() || ch == '_' || (ch == '$' && syntax == Syntax::Js) {
            let mut word = String::new();
            while let Some(c) =
                cur.peek(0).filter(|c| c.is_alphanumeric() || *c == '_' || (*c == '$' && syntax == Syntax::Js))
            {
                word.push(c);
                cur.bump();
            }
            // String prefixes: Rust b"" r"" r#""# br"", Python r"" b"" f"" rb"" ...
            let next = cur.peek(0);
            let lower = word.to_ascii_lowercase();
            if syntax == Syntax::Rust && matches!(word.as_str(), "r" | "br" | "cr") && matches!(next, Some('"' | '#')) {
                let mut hashes = 0;
                while cur.peek(hashes) == Some('#') {
                    hashes += 1;
                }
                if cur.peek(hashes) == Some('"') {
                    for _ in 0..=hashes {
                        cur.bump();
                    }
                    let close = format!("\"{}", "#".repeat(hashes));
                    let s = cur.quoted(&close, true);
                    push(&mut toks, Kind::Str(s));
                    continue;
                }
            } else if syntax == Syntax::Rust && matches!(word.as_str(), "b" | "c") && next == Some('"') {
                cur.bump();
                let s = cur.quoted("\"", false);
                push(&mut toks, Kind::Str(s));
                continue;
            } else if syntax == Syntax::Python
                && lower.len() <= 2
                && lower.chars().all(|c| "rbfu".contains(c))
                && matches!(next, Some('"' | '\''))
            {
                let s = python_string(&mut cur);
                push(&mut toks, Kind::Str(s));
                continue;
            }
            push(&mut toks, Kind::Ident(word));
        } else if ch.is_ascii_digit() {
            while cur.peek(0).is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.') {
                if cur.peek(0) == Some('.') && !cur.peek(1).is_some_and(|c| c.is_ascii_digit()) {
                    break;
                }
                cur.bump();
            }
            push(&mut toks, Kind::Num);
        } else if (ch == '"' || ch == '\'')
            && syntax == Syntax::Js
            && (ends_a_tag(&toks) || cur.before().is_some_and(char::is_alphanumeric))
            && !cur.quote_closes(after_closing_tag(&toks))
        {
            // A lone quote after a tag or a letter is JSX text (`</b>'s`,
            // `Don't`), not a string. A pair is read as a string, which
            // comes out right either way: `<b>"hi"</b>`, `</b> "{name}"`.
            cur.bump();
            push(&mut toks, Kind::Punct(ch));
        } else if ch == '"' && syntax != Syntax::Python {
            cur.bump();
            // A JS string can't run past its line; in JSX text a stray
            // quote (`Don't`) would otherwise swallow the lines after it.
            let s = cur.quoted_until("\"", false, syntax == Syntax::Js);
            push(&mut toks, Kind::Str(s));
        } else if (ch == '"' || ch == '\'') && syntax == Syntax::Python {
            let s = python_string(&mut cur);
            push(&mut toks, Kind::Str(s));
        } else if ch == '\'' && syntax == Syntax::Js {
            cur.bump();
            let s = cur.quoted_until("'", false, true);
            push(&mut toks, Kind::Str(s));
        } else if ch == '`' && syntax == Syntax::Js {
            cur.bump();
            let s = cur.quoted("`", false);
            push(&mut toks, Kind::Str(s));
        } else if ch == '\'' && syntax == Syntax::Rust {
            // 'a' or '\n' is a char literal; 'a alone is a lifetime.
            let is_char = (cur.peek(1) == Some('\\')) || (cur.peek(1).is_some() && cur.peek(2) == Some('\''));
            cur.bump();
            if is_char {
                let s = cur.quoted("'", false);
                push(&mut toks, Kind::Str(s));
            } else {
                push(&mut toks, Kind::Punct('\''));
            }
        } else if ch == '/' && syntax == Syntax::Js && regex_allowed(&toks, cur.before()) {
            cur.bump();
            let mut in_class = false;
            while let Some(c) = cur.peek(0) {
                if c == '\n' {
                    break;
                }
                cur.bump();
                match c {
                    '\\' => {
                        cur.bump();
                    }
                    '[' => in_class = true,
                    ']' => in_class = false,
                    '/' if !in_class => break,
                    _ => {}
                }
            }
            push(&mut toks, Kind::Str(String::new()));
        } else {
            cur.bump();
            push(&mut toks, Kind::Punct(ch));
        }
    }
    toks
}

/// A Python string. A backslash still escapes the quote inside a raw
/// string (`r"\""` is one string; only the escape's meaning changes), so
/// raw and plain strings end in the same place.
fn python_string(cur: &mut Cursor<'_>) -> String {
    let q = cur.peek(0).unwrap_or('"');
    let triple: String = std::iter::repeat_n(q, 3).collect();
    if cur.starts_with(&triple) {
        for _ in 0..3 {
            cur.bump();
        }
        cur.quoted(&triple, false)
    } else {
        cur.bump();
        cur.quoted(&q.to_string(), false)
    }
}

/// A `/` starts a regex unless it follows something that ends a value, or
/// belongs to JSX: a closing tag (`</b>`), or text after a tag (`</b> / 2`).
/// `before` is the character right before the `/`.
fn regex_allowed(toks: &[Tok], before: Option<char>) -> bool {
    match toks.last().map(|t| &t.kind) {
        None => true,
        Some(Kind::Ident(w)) => matches!(
            w.as_str(),
            "return" | "typeof" | "case" | "do" | "else" | "in" | "of" | "void" | "yield" | "await"
        ),
        Some(Kind::Num | Kind::Str(_)) => false,
        Some(Kind::Punct('<')) => before != Some('<'),
        Some(Kind::Punct('>')) => !ends_a_tag(toks),
        Some(Kind::Punct(c)) => !matches!(c, ')' | ']' | '}'),
    }
}

/// True when the last token, a `>`, ends `</name>`, `</>` or `<name />`:
/// what follows is JSX text.
fn after_closing_tag(toks: &[Tok]) -> bool {
    let Some((_, rest)) = toks.split_last() else { return false };
    let mut before = rest.iter().rev().skip_while(|t| matches!(t.kind, Kind::Ident(_) | Kind::Punct('.' | '-' | ':')));
    let slash = before.next().is_some_and(|t| t.is_p('/'));
    slash && (rest.last().is_some_and(|t| t.is_p('/')) || before.next().is_some_and(|t| t.is_p('<')))
}

/// True when the last token is a `>` that is not the end of an `=>`.
fn ends_a_tag(toks: &[Tok]) -> bool {
    let n = toks.len();
    n > 0 && toks[n - 1].is_p('>') && !(n > 1 && toks[n - 2].is_p('='))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idents(src: &str, s: Syntax) -> Vec<String> {
        lex(src, s).into_iter().filter_map(|t| t.ident().map(String::from)).collect()
    }

    #[test]
    fn comments_and_strings_hide_keywords() {
        let src =
            "// fn hidden\n/* fn /* nested */ hidden */ fn real() { let s = \"fn nope\"; let r = r#\"fn \"raw\"\"#; }";
        assert_eq!(idents(src, Syntax::Rust), ["fn", "real", "let", "s", "let", "r"]);
        let py = "# def hidden\nx = '''def\nnope'''\ndef real(): return f\"def {x}\"";
        assert_eq!(idents(py, Syntax::Python), ["x", "def", "real", "return"]);
        let js = "const re = /['\"]/g; // import x\nimport y from './y'; const t = `import ${z}`;";
        assert_eq!(idents(js, Syntax::Js), ["const", "re", "g", "import", "y", "from", "const", "t"]);
    }

    #[test]
    fn lines_survive_multiline_tokens() {
        let toks = lex("a\n\"x\ny\"\nb /* \n */ c", Syntax::Rust);
        let lines: Vec<u32> = toks.iter().map(|t| t.line).collect();
        assert_eq!(lines, [1, 2, 4, 5]);
    }

    #[test]
    fn lifetimes_are_not_chars() {
        let toks = lex("fn f<'a>(x: &'a str) -> char { 'x' }", Syntax::Rust);
        assert_eq!(toks.iter().filter(|t| t.str().is_some()).count(), 1);
        assert!(idents("fn f<'a>(x: &'a str) { '\\'' }", Syntax::Rust).contains(&"str".to_string()));
    }

    #[test]
    fn division_is_not_a_regex() {
        let toks = lex("const a = b / c; const d = 'x';", Syntax::Js);
        assert_eq!(toks.iter().filter(|t| t.str().is_some()).count(), 1);
    }

    #[test]
    fn never_panics_on_random_input() {
        // Seeded random bytes, every syntax.
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        let alphabet: Vec<char> = "ab_ \n\"'`#/*\\r{}()<>;:=.$1\u{e9}".chars().collect();
        for _ in 0..300 {
            let s: String = (0..64)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    alphabet[(x % alphabet.len() as u64) as usize]
                })
                .collect();
            for syn in [Syntax::Rust, Syntax::Python, Syntax::Js] {
                let _ = lex(&s, syn);
            }
        }
    }
    #[test]
    fn js_quotes_end_at_the_line_but_continuations_and_templates_go_on() {
        let toks = lex("a = 'x\\\ny'; b = \"open\nc = `t\nu`; d", Syntax::Js);
        let strs: Vec<(&str, u32)> = toks.iter().filter_map(|t| t.str().map(|s| (s, t.line))).collect();
        assert_eq!(strs, [("x\\\ny", 1), ("open", 2), ("t\nu", 3)]);
        assert_eq!(idents("b = \"open\nc", Syntax::Js), ["b", "c"]);
        assert_eq!(toks.last().map(|t| t.line), Some(4));
        // Rust strings may span lines.
        assert_eq!(idents("let s = \"a\nb\"; x", Syntax::Rust), ["let", "s", "x"]);
    }

    #[test]
    fn last_line_counts_newlines_in_strings() {
        let toks = lex("x = '''a\nb\nc'''", Syntax::Python);
        assert_eq!((toks[2].line, toks[2].last_line()), (1, 3));
        assert_eq!(toks[0].last_line(), 1);
    }
}
