//! JSX for the lexer: which characters are text or markup, not code.
//!
//! Without this, a quote in the text (`Don't`) starts a string and hides the
//! braces after it. A `<` where a value may start is tried as an element. If
//! its tags don't add up, it was none, or it is broken: the lexer goes back
//! to that `<` and reads on as if there were no JSX.

use super::lex::{Cursor, Kind, Tok};
use std::ops::Range;

/// Elements and braces open at once. Code nests far less deep.
const MAX_OPEN: usize = 1000;
/// Failed tries may read the file again this many times in all.
const REREADS: usize = 4;

/// What the lexer is inside of.
enum Open {
    /// `<name ...`, up to its `>`. Names are kept as places in the source.
    Tag(Range<usize>),
    /// The type arguments in `<List<Item> ...`, and how many `<` are open.
    Types(u32),
    /// Between `<name>` and `</name>`.
    Text(Range<usize>),
    /// `{...}` in a tag or in text, and how many `{` are open.
    Code(u32),
}

/// An element that started where a value may, and how to undo reading it.
struct Try<'a> {
    cur: Cursor<'a>,
    toks: usize,
    open: usize,
}

/// Follows the JSX in one file.
pub(super) struct Jsx<'a> {
    on: bool,
    open: Vec<Open>,
    tries: Vec<Try<'a>>,
    /// The `<` that turned out not to start an element.
    not_at: Option<usize>,
    /// Characters that failed tries may still cost.
    spare: usize,
}

impl<'a> Jsx<'a> {
    pub(super) fn new(on: bool, len: usize) -> Self {
        Jsx { on, open: Vec::new(), tries: Vec::new(), not_at: None, spare: len * REREADS }
    }

    /// Reads tags and text, and returns the next character of code. `None`
    /// at the end, or once there are more than `max` tokens.
    pub(super) fn next(&mut self, cur: &mut Cursor<'a>, toks: &mut Vec<Tok>, max: usize) -> Option<char> {
        while toks.len() <= max {
            let Some(ch) = cur.peek(0) else {
                // Something is still open.
                if self.go_back(cur, toks) {
                    continue;
                }
                return None;
            };
            if !self.on {
                return Some(ch);
            }
            match self.step(ch, cur, toks) {
                None => return Some(ch),
                Some(true) if self.open.len() <= MAX_OPEN => {}
                Some(_) => {
                    self.go_back(cur, toks);
                }
            }
        }
        None
    }

    /// Reads a piece of a tag or of text. `None`: `ch` is code. `false`:
    /// this can't be JSX.
    fn step(&mut self, ch: char, cur: &mut Cursor<'a>, toks: &mut Vec<Tok>) -> Option<bool> {
        match self.open.last_mut() {
            None | Some(Open::Code(_)) if ch == '<' && self.not_at != Some(cur.i) && value_may_start(toks) => {
                self.tries.push(Try { cur: *cur, toks: toks.len(), open: self.open.len() });
                self.tag(cur, toks);
            }
            None => return None,
            Some(Open::Code(n)) => {
                match ch {
                    '{' => *n += 1,
                    '}' => *n -= 1,
                    _ => {}
                }
                if *n == 0 {
                    self.open.pop();
                }
                return None;
            }
            Some(Open::Types(n)) => {
                match ch {
                    '<' => *n += 1,
                    '>' if !toks.last().is_some_and(|t| t.is_p('=')) => *n -= 1,
                    _ => {}
                }
                if *n == 0 {
                    self.open.pop();
                }
                return None;
            }
            Some(Open::Tag(name)) => match ch {
                _ if ch.is_whitespace() || cur.starts_with("//") || cur.starts_with("/*") => return None,
                '/' if cur.peek(1) == Some('>') => {
                    punct(cur, toks);
                    punct(cur, toks);
                    self.end_element();
                }
                '>' => {
                    let name = name.clone();
                    punct(cur, toks);
                    self.open.pop();
                    self.open.push(Open::Text(name));
                }
                '{' => {
                    punct(cur, toks);
                    self.open.push(Open::Code(1));
                }
                '=' => {
                    cur.bump();
                    skip(cur, char::is_whitespace);
                    match cur.peek(0) {
                        // No escapes, and it may span lines.
                        Some(q @ ('"' | '\'')) => {
                            cur.bump();
                            skip(cur, |c| c != q);
                            cur.bump();
                        }
                        Some('{') => {}
                        Some('<') => self.tag(cur, toks),
                        _ => return Some(false),
                    }
                }
                _ if is_name(ch) => skip(cur, is_name),
                _ => return Some(false),
            },
            Some(Open::Text(name)) => match ch {
                '{' => {
                    punct(cur, toks);
                    self.open.push(Open::Code(1));
                }
                '<' if cur.peek(1) == Some('/') => {
                    let opened = name.clone();
                    punct(cur, toks);
                    punct(cur, toks);
                    let closed = tag_name(cur);
                    skip(cur, char::is_whitespace);
                    if cur.peek(0) != Some('>') || cur.c[opened] != cur.c[closed] {
                        return Some(false);
                    }
                    punct(cur, toks);
                    self.end_element();
                }
                '<' => self.tag(cur, toks),
                // `<T>(x: T) => x`: type parameters. Known here, not at the
                // end of the file.
                '>' if cur.c[cur.i - 1] == '=' => return Some(false),
                _ => {
                    cur.bump();
                    skip(cur, |c| !matches!(c, '{' | '<' | '>'));
                }
            },
        }
        Some(true)
    }

    /// Reads `<name`, or the `<` of `<>`.
    fn tag(&mut self, cur: &mut Cursor, toks: &mut Vec<Tok>) {
        punct(cur, toks);
        let name = tag_name(cur);
        self.open.push(Open::Tag(name));
        if cur.peek(0) == Some('<') {
            self.open.push(Open::Types(0));
        }
    }

    fn end_element(&mut self) {
        self.open.pop();
        if self.tries.last().is_some_and(|t| t.open == self.open.len()) {
            self.tries.pop();
        }
    }

    /// Undoes the last try, or all of them when they have cost too much:
    /// then the rest of the file is read without JSX. False if there is none.
    fn go_back(&mut self, cur: &mut Cursor<'a>, toks: &mut Vec<Tok>) -> bool {
        let Some(last) = self.tries.last() else { return false };
        let cost = cur.i - last.cur.i;
        self.on = cost < self.spare;
        self.spare = self.spare.saturating_sub(cost);
        self.tries.truncate(if self.on { self.tries.len() } else { 1 });
        let Some(t) = self.tries.pop() else { return false };
        *cur = t.cur;
        toks.truncate(t.toks);
        self.open.truncate(t.open);
        self.not_at = Some(cur.i);
        true
    }
}

/// True where a `<` starts an element rather than compares: after what a
/// value may follow. Not after `;`, `)` or `}`, where it is rare and may be
/// a type parameter.
fn value_may_start(toks: &[Tok]) -> bool {
    let Some((last, rest)) = toks.split_last() else { return false };
    match &last.kind {
        Kind::Ident(w) => matches!(w.as_str(), "return" | "default" | "case" | "else" | "throw" | "yield" | "await"),
        Kind::Punct('>') => rest.last().is_some_and(|t| t.is_p('=')),
        Kind::Punct(c) => matches!(c, '(' | '[' | '{' | ',' | '=' | ':' | '?' | '&' | '|'),
        _ => false,
    }
}

fn is_name(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$' | '.' | '-' | ':')
}

/// Where the name coming next is, after any spaces.
fn tag_name(cur: &mut Cursor) -> Range<usize> {
    skip(cur, char::is_whitespace);
    let start = cur.i;
    skip(cur, is_name);
    start..cur.i
}

fn skip(cur: &mut Cursor, while_: impl Fn(char) -> bool) {
    while cur.peek(0).is_some_and(&while_) {
        cur.bump();
    }
}

/// Makes the next character a token.
fn punct(cur: &mut Cursor, toks: &mut Vec<Tok>) {
    let (line, col) = (cur.line, cur.col);
    if let Some(c) = cur.bump() {
        toks.push(Tok { kind: Kind::Punct(c), line, col });
    }
}

#[cfg(test)]
mod tests {
    use super::super::lex::{Syntax, lex};
    use crate::extract::extract_file;
    use crate::lang::Language;

    /// Reads `body` as the inside of a TSX function. It must end on its own
    /// line, with nothing found in it and the next declaration in place.
    fn check(body: &str) {
        let src = format!("function f() {{\n  {body}\n}}\nconst after = 1;\n");
        let n = src.lines().count() as u32;
        assert_eq!(spans(&src), [("f".into(), 1, n - 1), ("after".into(), n, n)], "{body}");
    }

    fn spans(src: &str) -> Vec<(String, u32, u32)> {
        let x = extract_file(Language::TypeScript, true, src);
        x.symbols.into_iter().map(|s| (s.name, s.start, s.end)).collect()
    }

    fn same_as_without_jsx(src: &str) {
        assert_eq!(lex(src, Syntax::Jsx), lex(src, Syntax::Js), "{}", src.chars().take(80).collect::<String>());
    }

    #[test]
    fn quotes_in_text_hide_nothing() {
        for body in [
            "return <p><b>{name}</b>'s {items.map((i) => (\n    <i>{i}</i>\n  ))}</p>;",
            "return <p><b>{user}</b>'s {role === 'admin' && (\n    <i />\n  )}</p>;",
            "return <h1><b>x</b> \"{title}\"</h1>;",
            "return <p>You don't have {t('items')} yet.</p>;",
            "return <b>\"hi\"</b>;",
            "return <li>\"{i}\"</li>;",
            "return <p>don't {a} \" ` { b }</p>;",
            "throw <p>it's {a\n  }</p>;",
            "return <p>http://x.y/{path} /* {'}'} // {a}</p>;",
            "return <p>) ] ( [ class Foo { b } function g() if (x) const y = 1;</p>;",
        ] {
            check(body);
        }
    }

    #[test]
    fn every_kind_of_tag() {
        // `{+}` hides a `{` and not its `}` when the quote before it counts.
        for body in [
            "return <>it's {+}</>;",
            "return <a.b>it's {+}</a.b>;",
            "return <svg:b>it's {+}</svg:b>;",
            "return <my-el>it's {+}</my-el >;",
            "return <p>it's <br /> {+} <Icon/></p>;",
            "return <p>it's <b>she <i>{x}</i>'s</b> don't {+}</p>;",
            // Attributes: no escapes, over lines, JSX as a value.
            "return <p a=\"C:\\\" b=' ' c>it's {+}</p>;",
            "return <p a = \"x\n  {\">y</p>;",
            "return <p a={`${x} {`} b={{ c: '}' }} {...d}>it's {+}</p>;",
            "return <p a=<b>x</b>>it's {+}</p>;",
            "return <p a={<b>it's {+}</b>}>{x}</p>;",
            "return <p // {\n  a>it's {+}</p>;",
            "return <p /* { */ a>it's {+}</p>;",
            "return <p>it's {/* { */}{// {\n  +}</p>;",
            "return <p>it's {{ a: { b }, c }.a +}</p>;",
            "return <p>{a < b && c > d && <b>it's {+}</b>}{i<n}</p>;",
            // Type arguments.
            "return <List<Item<{ a: string }>> of={x}>it's {+}</List>;",
            "return <List<(a: A) => \"{\", '{'> of={x}>it's {+}</List>;",
        ] {
            let body = body.replace("+}", "a\n  }");
            check(&body);
            let src = format!("function f() {{\n  {body}\n}}\nconst after = 1;\n");
            let without = extract_file(Language::TypeScript, false, &src);
            assert!(without.symbols[0].end as usize != src.lines().count() - 1, "says nothing: {body}");
        }
        // Wherever a value may start.
        for src in [
            "return +",
            "export default +",
            "switch (a) { case +: }",
            "if (a) b; else +",
            "yield +",
            "await +",
            "f(+, +)",
            "[+]",
            "a = +",
            "a ? + : +",
            "a && +",
            "a || +",
            "() => +",
            "{ + }",
        ] {
            let toks = lex(&src.replace('+', "<b>it's \"</b>"), Syntax::Jsx);
            assert!(!toks.iter().any(|t| t.str().is_some()), "{src}");
        }
        // Also where nothing encloses it, with words that start a statement.
        assert_eq!(
            spans("const a = <p\n  type=\"x\">\n  import it's {b}\n</p>\nconst c = 1\n"),
            [("a".into(), 1, 4), ("c".into(), 5, 5)]
        );
        assert_eq!(
            spans("class A {\n  r = <p>it's f (x) {b}</p>;\n  m() {}\n}\n"),
            [("A".into(), 1, 4), ("A.m".into(), 3, 3)]
        );
    }

    #[test]
    fn generics_and_comparisons_are_code() {
        for body in [
            "const g = <T,>(x: T) => '{';",
            "const g = <T, U>(x: T): U => { return '{'; };",
            "const g = <T extends Foo>(x: T) => '{';",
            "const g = <T extends { a: '{' }>(x: T) => '{';",
            "const g = <const T extends Foo>(x: T) => '{';",
            "const [a] = useState<Foo>('{');",
            "const a = b as Map<string, '{'>;",
            "let g: <T>(x: T) => '{';",
            "return a < b || c > '{';",
            "if (c>'{') return x > 1;",
            "for (let i = 0; i<n; i++) g('{');",
            "return i++<n && x.default<n && '{';",
        ] {
            check(body);
            same_as_without_jsx(body);
        }
    }

    #[test]
    fn what_does_not_add_up_is_read_as_without_jsx() {
        for src in [
            "f(<p>don't {a}); g('{')",
            "f(<p>don't {a}</b>); g('{')",
            "f(<p>don't {a</p>); g('{')",
            "f(<p a=>don't</p>); g('{')",
            "f(<p a='>don't</p>); g(\"{\")",
            "f(<p @a>don't</p>); g('{')",
            "f(<p <b>don't</p>); g('{')",
            "f(<p>don't</p x>); g('{')",
            "f(<>don't</p>); g('{')",
            "f(<List<a>don't</List>); g('{')",
            "f(< 'a' >don't</p>)",
            "f(<",
            "f(<a",
            "f(<a b=",
            "f(<a>{",
            "f(<p><b>don't</b>); g('{')",
            // Nothing before it: no place where a value may start.
            "<p>don't</p>; g('{')",
        ] {
            same_as_without_jsx(src);
        }
        // Only the broken element: the ones in it and after it still count.
        check("return [<p>{<b>it's {a\n  }</b>}<br></p>, <i>isn't {b\n  }</i>];");
        // Many type parameters leave the JSX after them alone.
        let generic = "const g = <T extends A>(x: T) => {\n  x;\n};\n".repeat(50);
        let src = format!("{generic}function f() {{\n  return <p>it's {{a\n  }}</p>;\n}}\n");
        assert_eq!(spans(&src).last(), Some(&("f".into(), 151, 154)));
    }

    #[test]
    fn deep_nesting_is_not_followed() {
        let nested = |n: usize| format!("f({}don't {{a}}{})", "<a>".repeat(n), "</a>".repeat(n));
        let strings = |src: &str| lex(src, Syntax::Jsx).iter().filter(|t| t.str().is_some()).count();
        assert_eq!(strings(&nested(super::MAX_OPEN - 1)), 0);
        same_as_without_jsx(&nested(super::MAX_OPEN + 1));
    }

    #[test]
    fn failed_tries_do_not_add_up() {
        // Each of 400 elements is open until the end. Trying them all to
        // the end would read a megabyte 400 times.
        let src = format!("f({}{}", "<a>{".repeat(400), "x ".repeat(500_000));
        let chars: Vec<char> = src.chars().collect();
        let mut cur = super::Cursor { c: &chars, i: 0, line: 1, col: 0 };
        let (mut toks, mut read, mut at) = (Vec::new(), 0, 0);
        let mut jsx = super::Jsx::new(true, chars.len());
        while jsx.next(&mut cur, &mut toks, usize::MAX).is_some() {
            super::punct(&mut cur, &mut toks);
            read += cur.i.saturating_sub(at);
            at = cur.i;
        }
        assert!(cur.i == chars.len() && read < (super::REREADS + 3) * chars.len(), "read {read}");
        same_as_without_jsx(&src);
    }
}
