//! JavaScript and TypeScript: ES imports and exports, `require`, dynamic
//! `import()`, functions, classes and their methods, top-level bindings,
//! TypeScript interfaces, types and enums.

use super::lex::{Kind, Syntax, Tok, lex};
use super::{Extraction, Import, ImportKind, Symbol, match_brackets};

const STATEMENT_KEYWORDS: &[&str] =
    &["import", "export", "const", "let", "var", "function", "class", "interface", "type", "enum", "async"];
const NOT_METHODS: &[&str] = &["if", "for", "while", "switch", "catch", "return", "function", "super", "new", "typeof"];

pub(super) fn extract(src: &str) -> Extraction {
    let toks = lex(src, Syntax::Js);
    let close = match_brackets(&toks);
    let mut depth = vec![0u32; toks.len()];
    let mut d = 0u32;
    for (i, t) in toks.iter().enumerate() {
        if t.is_p('}') {
            d = d.saturating_sub(1);
        }
        depth[i] = d;
        if t.is_p('{') {
            d += 1;
        }
    }
    let stops = Stops::new(&toks, &close, &depth);
    // The `from` clause of every `import`/`export`, from the end, so a run
    // of them on one line is scanned once rather than once each.
    let mut from_memo: Vec<Option<Option<(String, u32)>>> = vec![None; toks.len()];
    for i in (0..toks.len()).rev() {
        if (toks[i].is("import") || toks[i].is("export")) && !prev_is_dot(&toks, i) {
            from_memo[i] = Some(from_clause(&toks, i, &from_memo));
        }
    }
    let mut out = Extraction::default();
    // Class bodies: (open brace index, close index, name).
    let mut classes: Vec<(usize, usize, String)> = Vec::new();
    for i in 0..toks.len() {
        // Class bodies nest, so the ones that have ended are on top.
        while classes.last().is_some_and(|(_, end, _)| i > *end) {
            classes.pop();
        }
        let t = &toks[i];
        let next = toks.get(i + 1);
        match &t.kind {
            Kind::Ident(w) if (w == "import" || w == "export") && !prev_is_dot(&toks, i) => {
                if w == "import" {
                    match next.map(|n| &n.kind) {
                        Some(Kind::Str(spec)) => push(&mut out, spec, t.line, ImportKind::Static),
                        Some(Kind::Punct('(')) => match toks.get(i + 2).map(|n| &n.kind) {
                            Some(Kind::Str(spec)) if toks.get(i + 3).is_some_and(|c| c.is_p(')')) => {
                                push(&mut out, spec, t.line, ImportKind::Dynamic)
                            }
                            _ => {
                                out.notes.push(format!("dynamic import() with a computed specifier on line {}", t.line))
                            }
                        },
                        _ => {}
                    }
                }
                if let Some((spec, line)) = from_memo[i].clone().flatten() {
                    push(&mut out, &spec, line, ImportKind::Static);
                }
            }
            Kind::Ident(w) if w == "require" && next.is_some_and(|n| n.is_p('(')) && !prev_is_dot(&toks, i) => {
                match (toks.get(i + 2).and_then(Tok::str), toks.get(i + 3)) {
                    (Some(spec), Some(c)) if c.is_p(')') => push(&mut out, spec, t.line, ImportKind::Static),
                    _ => out.notes.push(format!("require() with a computed specifier on line {}", t.line)),
                }
            }
            Kind::Ident(w)
                if (w == "function" || w == "class" || w == "interface" || w == "enum") && !prev_is_dot(&toks, i) =>
            {
                let mut j = i + 1;
                if toks.get(j).is_some_and(|x| x.is_p('*')) {
                    j += 1;
                }
                let Some(name) = toks.get(j).and_then(Tok::ident) else { continue };
                if let Some(body) = stops.body_start.get(j + 1).copied().flatten()
                    && toks[body].is_p('{')
                {
                    let kind = if w == "function" { "function" } else { w.as_str() };
                    out.symbols.push(sym(qualified(&classes, name), kind, t.line, toks[close[body]].line));
                    if w == "class" {
                        classes.push((body, close[body], name.to_string()));
                    }
                }
            }
            Kind::Ident(w)
                if matches!(w.as_str(), "const" | "let" | "var" | "type")
                    && depth[i] == 0
                    && !prev_is_dot(&toks, i) =>
            {
                if let (Some(name), Some(eq)) = (next.and_then(Tok::ident), toks.get(i + 2))
                    && (eq.is_p('=') || eq.is_p(':') || eq.is_p('<'))
                {
                    let end = stops.binding_end(i + 2);
                    let kind = if w == "type" { "type" } else { "const" };
                    out.symbols.push(sym(name.to_string(), kind, t.line, toks[end].line));
                }
            }
            Kind::Ident(name) if !NOT_METHODS.contains(&name.as_str()) => {
                // A method: directly inside a class body, `name(...) {`.
                let Some((open, _, _)) = classes.last() else { continue };
                if depth[i] != depth[*open] + 1 || !next.is_some_and(|n| n.is_p('(')) {
                    continue;
                }
                let after = close[i + 1] + 1;
                let body = stops.block_edge.get(after).copied().flatten();
                if let Some(b) = body.filter(|&b| toks[b].is_p('{')) {
                    out.symbols.push(sym(qualified(&classes, name), "method", t.line, toks[close[b]].line));
                }
            }
            _ => {}
        }
    }
    out
}

fn push(out: &mut Extraction, spec: &str, line: u32, kind: ImportKind) {
    out.imports.push(Import { spec: spec.to_string(), names: vec![], line, kind });
}

fn sym(name: String, kind: &str, start: u32, end: u32) -> Symbol {
    Symbol { name, kind: kind.to_string(), start, end: end.max(start) }
}

fn qualified(classes: &[(usize, usize, String)], name: &str) -> String {
    match classes.last() {
        Some((_, _, class)) => format!("{class}.{name}"),
        None => name.to_string(),
    }
}

fn prev_is_dot(toks: &[Tok], i: usize) -> bool {
    i > 0 && toks[i - 1].is_p('.')
}

/// For an `import`/`export` at `i`, the `from '...'` specifier of the same
/// statement, if it has one. `memo` holds the answers for the
/// `import`/`export` tokens after `i`.
fn from_clause(toks: &[Tok], i: usize, memo: &[Option<Option<(String, u32)>>]) -> Option<(String, u32)> {
    let mut depth = 0i32;
    for k in i + 1..toks.len().min(i + 4000) {
        let t = &toks[k];
        match &t.kind {
            Kind::Punct('{' | '(' | '[') => depth += 1,
            Kind::Punct('}' | ')' | ']') => depth -= 1,
            Kind::Punct(';') if depth <= 0 => return None,
            Kind::Ident(w) if depth <= 0 && w == "from" => {
                return toks.get(k + 1).and_then(Tok::str).map(|s| (s.to_string(), t.line));
            }
            Kind::Ident(w)
                if depth <= 0 && k > i + 1 && STATEMENT_KEYWORDS.contains(&w.as_str()) && t.line > toks[k - 1].line =>
            {
                return None;
            }
            _ => {}
        }
        if depth < 0 {
            return None;
        }
        // Reaching another `import`/`export` at the top level on the same
        // line, the scan goes on exactly as that one's would, except that
        // a statement keyword starting the next line also ends this one.
        if depth == 0
            && let Some(theirs) = memo.get(k).and_then(Option::as_ref)
        {
            let next_starts_statement = toks
                .get(k + 1)
                .is_some_and(|n| n.line > t.line && n.ident().is_some_and(|w| STATEMENT_KEYWORDS.contains(&w)));
            return if next_starts_statement { None } else { theirs.clone() };
        }
    }
    None
}

/// A top-level statement keyword that starts its own line: where a
/// binding with no `;` ends.
fn starts_statement(toks: &[Tok], depth: &[u32], k: usize) -> bool {
    k > 0
        && depth[k] == 0
        && toks[k].line > toks[k - 1].line
        && toks[k].ident().is_some_and(|w| STATEMENT_KEYWORDS.contains(&w))
}

/// True when the `{` at `k`, read as part of a declaration header, opens an
/// object type and not the body: a body never follows these tokens.
fn is_type_literal(toks: &[Tok], k: usize) -> bool {
    if k == 0 || !toks[k].is_p('{') {
        return false;
    }
    match &toks[k - 1].kind {
        Kind::Punct(':' | '|' | '&' | '<' | ',' | '=' | '?') => true,
        // `() => { a: string }`, but not the end of `Promise<X> {`.
        Kind::Punct('>') => k > 1 && toks[k - 2].is_p('='),
        Kind::Ident(w) => matches!(w.as_str(), "extends" | "is" | "keyof" | "readonly"),
        _ => false,
    }
}

/// Where each scan the extractor needs stops, for every start token,
/// worked out once from the end so the whole file costs linear time
/// however few terminators it has.
struct Stops {
    /// The `{` or `;` after a declaration header, skipping `(...)`, `[...]`
    /// and object types such as the one in `f(): { a: string } | null {`.
    body_start: Vec<Option<usize>>,
    /// Next `{`, `;` or `}`, skipping object types.
    block_edge: Vec<Option<usize>>,
    /// Next `;` or statement start, skipping every bracket pair.
    binding: Vec<Option<usize>>,
    len: usize,
    statement_at: Vec<bool>,
}

impl Stops {
    fn new(toks: &[Tok], close: &[usize], depth: &[u32]) -> Self {
        let n = toks.len();
        let (mut body_start, mut block_edge, mut binding) = (vec![None; n + 1], vec![None; n + 1], vec![None; n + 1]);
        let statement_at: Vec<bool> = (0..n).map(|k| starts_statement(toks, depth, k)).collect();
        // A bracket's closer is always after it, so `close[k] + 1 > k` is
        // already filled in when `k` is reached.
        for k in (0..n).rev() {
            let after_close = (close[k] != usize::MAX).then(|| close[k] + 1);
            let in_type = is_type_literal(toks, k);
            body_start[k] = match toks[k].kind {
                Kind::Punct('{') if in_type => after_close.and_then(|a| body_start[a]),
                Kind::Punct('{' | ';') => Some(k),
                Kind::Punct('(' | '[') => after_close.and_then(|a| body_start[a]),
                _ => body_start[k + 1],
            };
            block_edge[k] = match toks[k].kind {
                Kind::Punct('{') if in_type => after_close.and_then(|a| block_edge[a]),
                Kind::Punct('{' | ';' | '}') => Some(k),
                _ => block_edge[k + 1],
            };
            binding[k] = match toks[k].kind {
                Kind::Punct(';') => Some(k),
                Kind::Punct('{' | '(' | '[') => after_close.and_then(|a| binding[a]),
                _ if statement_at[k] => Some(k),
                _ => binding[k + 1],
            };
        }
        Stops { body_start, block_edge, binding, len: n, statement_at }
    }

    /// End of a top-level binding that starts at `start`: its `;`, or the
    /// token before the next top-level statement.
    fn binding_end(&self, start: usize) -> usize {
        // A statement keyword at `start` itself belongs to this binding.
        let from = if self.statement_at.get(start).copied().unwrap_or(false) { start + 1 } else { start };
        match self.binding.get(from).copied().flatten() {
            Some(k) if self.statement_at[k] => k - 1,
            Some(k) => k,
            None => self.len.saturating_sub(1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_in_every_form() {
        let src = "import a from './a';\nimport './side-effect';\nimport {\n  b,\n  c,\n} from '../b';\nexport * from './c';\nexport { d } from \"./d\";\nconst e = require('./e');\nconst f = await import('./f');\nimport(name);\nconst g = obj.import('./not');\nexport const h = 1;\n";
        let x = extract(src);
        let got: Vec<(&str, u32, ImportKind)> = x.imports.iter().map(|i| (i.spec.as_str(), i.line, i.kind)).collect();
        assert_eq!(
            got,
            [
                ("./a", 1, ImportKind::Static),
                ("./side-effect", 2, ImportKind::Static),
                ("../b", 6, ImportKind::Static),
                ("./c", 7, ImportKind::Static),
                ("./d", 8, ImportKind::Static),
                ("./e", 9, ImportKind::Static),
                ("./f", 10, ImportKind::Dynamic),
            ]
        );
        assert_eq!(x.notes.len(), 1, "{:?}", x.notes);
    }

    #[test]
    fn symbols() {
        let src = "export function load(p: string): Data {\n  return {};\n}\nexport class Cache<T> extends Base {\n  get(key: string): T | undefined {\n    if (x) { return y; }\n  }\n  async refresh() {}\n}\ninterface Opts { a: number }\nexport const handler = async (req) => {\n  return 1;\n};\ntype Id = string\nenum Mode { A, B }\n";
        let x = extract(src);
        let got: Vec<(&str, &str, u32, u32)> =
            x.symbols.iter().map(|s| (s.name.as_str(), s.kind.as_str(), s.start, s.end)).collect();
        assert_eq!(
            got,
            [
                ("load", "function", 1, 3),
                ("Cache", "class", 4, 9),
                ("Cache.get", "method", 5, 7),
                ("Cache.refresh", "method", 8, 8),
                ("Opts", "interface", 10, 10),
                ("handler", "const", 11, 13),
                ("Id", "type", 14, 14),
                ("Mode", "enum", 15, 15),
            ]
        );
    }
    // The scans `Stops` and the `from` memo replaced, kept as the
    // reference they must match.
    fn naive_body_start(toks: &[Tok], close: &[usize], start: usize) -> Option<usize> {
        let mut k = start;
        while k < toks.len() {
            match toks[k].kind {
                Kind::Punct('{') if is_type_literal(toks, k) => k = close[k],
                Kind::Punct('{' | ';') => return Some(k),
                Kind::Punct('(' | '[') => k = close[k],
                _ => {}
            }
            k += 1;
        }
        None
    }

    fn naive_block_edge(toks: &[Tok], close: &[usize], start: usize) -> Option<usize> {
        let mut k = start;
        while k < toks.len() {
            match toks[k].kind {
                Kind::Punct('{') if is_type_literal(toks, k) => k = close[k],
                Kind::Punct('{' | ';' | '}') => return Some(k),
                _ => {}
            }
            k += 1;
        }
        None
    }

    /// Name and lines of every symbol.
    fn spans(src: &str) -> Vec<(String, u32, u32)> {
        extract(src).symbols.into_iter().map(|s| (s.name, s.start, s.end)).collect()
    }

    #[test]
    fn a_jsx_closing_tag_is_not_a_regex() {
        // Read as a regex, `/b>}</p>;` hid the `}` and `A` ran to the end.
        let src = "export function A({ x }: { x: boolean }) {\n  return <p>{x && <b>hi</b>}</p>;\n}\nexport const LIMIT = 5;\nexport function B() {\n  return 1;\n}\n";
        assert_eq!(spans(src), [("A".into(), 1, 3), ("LIMIT".into(), 4, 4), ("B".into(), 5, 7)]);
    }

    #[test]
    fn text_after_a_closing_tag_is_not_code() {
        for (what, text) in [("a slash", " / "), ("an apostrophe", "'s "), ("a quote", "\" ")] {
            let src = format!(
                "export function Ratio({{ done, items }}: P) {{\n  return (\n    <p><b>{{done}}</b>{text}{{items.map((i) => (\n      <i key={{i}}>{{i}}</i>\n    ))}}</p>\n  );\n}}\n"
            );
            assert_eq!(spans(&src), [("Ratio".into(), 1, 7)], "{what}");
        }
        // Real regexes and strings after `<`, `>` and `=>` still hide braces.
        for code in ["a < /\\{/.exec(s)", "xs.map((x) => /\\{/.test(x))", "xs.map(() =>'{')", "a > '{'"] {
            let src = format!("function f() {{\n  return {code};\n}}\nconst after = 1;\n");
            assert_eq!(spans(&src), [("f".into(), 1, 3), ("after".into(), 4, 4)], "{code}");
        }
    }

    #[test]
    fn a_pair_of_quotes_after_a_tag_is_a_string() {
        for body in [
            "return <p>{x && <b>\"hi\"</b>}</p>;",
            "return <p>{x && <b>'hi'</b>}</p>;",
            "return <ul>{xs.map((i) => <li>\"{i}\"</li>)}</ul>;",
            "return <p>\"quoted\" {xs.map((i) => (\n <Item i={i} /> ))}\n</p>;",
            "if (c>'{') return 1;",
            "if (c>'<{') return 1;",
            "return <p><b>Name:</b> \"{t}\"</p>;",
            "return <p><b>Name:</b> \"{<i>{t}</i>}\" {x && (\n <A /> )}</p>;",
            "return <p>said <b>x</b> '{f({a: 'x'})}'</p>;",
            "return <p><Icon /> \"{t}\" <a href=\"#\" onClick={() => {\n go();\n }}>x</a></p>;",
            // The partner must be on the same line.
            "return <p><b>{x}</b>' {xs.map((i) => (\n i ))}\n'</p>;",
        ] {
            let src = format!("function f() {{\n{body}\n}}\nconst after = 1;\n");
            let n = src.lines().count() as u32;
            assert_eq!(spans(&src), [("f".into(), 1, n - 1), ("after".into(), n, n)], "{body}");
        }
    }

    #[test]
    fn a_lone_quote_after_a_closing_tag_is_text_whatever_follows() {
        for line in [
            "<b>{name}</b>'s {kind === \"x\" && (",
            "<svg:b>{name}</svg:b>'s {f({}) === 'x' && (",
            "<b>{name}</b>'s {kind === 'x' && (",
            "<Ui.Name-x>{name}</Ui.Name-x>'s {kind === 'x' && (",
            "<>{name}</>'s {kind === 'x' && (",
            "<Icon />'s {kind === 'x' && (",
            "<b>5</b>\" {t(\"wide\") && (",
            "<b>5</b>'<i title='{'>{a && (",
            "<b>{name}</b>'s \"x\" {a && (",
            "<b>{name}</b> 'tis {a === 'x' && (",
            "Don't {a && (",
            "It's 5\" {a && (",
        ] {
            let src = format!("function f() {{\n  return (<p>{line}\n    <A />\n  )}}</p>);\n}}\nconst after = 1;\n");
            assert_eq!(spans(&src), [("f".into(), 1, 5), ("after".into(), 6, 6)], "{line}");
        }
        // Not a closing tag: `a / b>'{'` compares with a string. A string
        // may go on after a line that ends in a backslash.
        for code in ["a / b>'{'", "a>'{ \\\n'", "a>'{ \\\r\n'"] {
            let src = format!("function f() {{\n  return {code};\n}}\nconst after = 1;\n");
            let n = src.lines().count() as u32;
            assert_eq!(spans(&src), [("f".into(), 1, n - 1), ("after".into(), n, n)], "{code}");
        }
    }

    #[test]
    fn an_object_type_in_the_header_is_not_the_body() {
        for header in [
            "function f(e: E): { a: string } | null {",
            "function f(): null | { a: string } {",
            "function f(): Promise<{ a: string }> {",
            "function f(): Map<string, { a: string }> {",
            "function f(): A & { a: { b: string } } {",
            "function f(): () => { a: string } {",
            "function f(x: X): x is { a: string } {",
            "function f(): keyof { a: string } {",
            "function f(): readonly { a: string }[] {",
            "function f<T>(x: T): T extends string ? { a: string } : { b: number } {",
            "function f<T = {}>(x: T) {",
            "function f<T extends { a: string }>(x: T): Promise<T> {",
            "class f<T = {}> extends B<{ a: string }> {",
            "interface f<T extends { a: string }> {",
        ] {
            let src = format!("{header}\n  g;\n}}\nconst after = 1;\n");
            assert_eq!(spans(&src), [("f".into(), 1, 3), ("after".into(), 4, 4)], "{header}");
        }
        let class = "class C {\n  m(): { a: string } | null {\n    return null;\n  }\n  n() {}\n}\n";
        assert_eq!(spans(class), [("C".into(), 1, 6), ("C.m".into(), 2, 4), ("C.n".into(), 5, 5)]);
        // An overload has a type and no body.
        assert_eq!(spans("function f(): { a: string };\nfunction f() {\n  g;\n}\n"), [("f".into(), 2, 4)]);
    }

    fn naive_binding_end(toks: &[Tok], close: &[usize], depth: &[u32], start: usize) -> usize {
        let mut k = start;
        while k < toks.len() {
            let t = &toks[k];
            match &t.kind {
                Kind::Punct(';') => return k,
                Kind::Punct('{' | '(' | '[') => k = close[k],
                Kind::Ident(w)
                    if depth[k] == 0
                        && k > start
                        && t.line > toks[k - 1].line
                        && STATEMENT_KEYWORDS.contains(&w.as_str()) =>
                {
                    return k - 1;
                }
                _ => {}
            }
            k += 1;
        }
        toks.len().saturating_sub(1)
    }

    #[test]
    fn stops_and_from_memo_match_the_scans_they_replace() {
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        let pieces = [
            "a ",
            "{ ",
            "} ",
            "( ",
            ") ",
            "; ",
            "\n",
            "import ",
            "export ",
            "from ",
            "'./m' ",
            "const ",
            "x.import ",
            ": ",
            "=> ",
        ];
        for _ in 0..400 {
            let src: String = (0..40)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    pieces[(x % pieces.len() as u64) as usize]
                })
                .collect();
            let toks = lex(&src, Syntax::Js);
            let close = match_brackets(&toks);
            let mut depth = vec![0u32; toks.len()];
            let mut d = 0u32;
            for (i, t) in toks.iter().enumerate() {
                if t.is_p('}') {
                    d = d.saturating_sub(1);
                }
                depth[i] = d;
                if t.is_p('{') {
                    d += 1;
                }
            }
            let stops = Stops::new(&toks, &close, &depth);
            let mut memo = vec![None; toks.len()];
            for i in (0..toks.len()).rev() {
                if (toks[i].is("import") || toks[i].is("export")) && !prev_is_dot(&toks, i) {
                    memo[i] = Some(from_clause(&toks, i, &memo));
                }
            }
            for j in 0..toks.len() {
                assert_eq!(stops.body_start[j], naive_body_start(&toks, &close, j), "{src:?} at {j}");
                assert_eq!(stops.binding_end(j), naive_binding_end(&toks, &close, &depth, j), "{src:?} at {j}");
                assert_eq!(stops.block_edge[j], naive_block_edge(&toks, &close, j), "{src:?} at {j}");
            }
            for (j, got) in memo.iter().enumerate() {
                if let Some(got) = got {
                    assert_eq!(*got, from_clause(&toks, j, &[]), "{src:?} at {j}");
                }
            }
        }
    }

    #[test]
    fn runs_of_imports_on_one_line_keep_their_own_from() {
        let x = extract("import a from './a'; import './b'; export { c } from './c'\nexport const d = 1\n");
        let specs: Vec<&str> = x.imports.iter().map(|i| i.spec.as_str()).collect();
        assert_eq!(specs, ["./a", "./b", "./c"]);
    }
}
