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
    let mut out = Extraction::default();
    // Class bodies: (open brace index, close index, name).
    let mut classes: Vec<(usize, usize, String)> = Vec::new();
    for i in 0..toks.len() {
        classes.retain(|(_, end, _)| i <= *end);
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
                if let Some((spec, line)) = from_clause(&toks, i) {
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
                if let Some(body) = body_start(&toks, &close, j + 1)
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
                    let end = binding_end(&toks, &close, &depth, i + 2);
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
                let body = (after..toks.len()).find(|&k| toks[k].is_p('{') || toks[k].is_p(';') || toks[k].is_p('}'));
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

/// The `{` (or `;`) after a declaration header, skipping parameter lists.
fn body_start(toks: &[Tok], close: &[usize], start: usize) -> Option<usize> {
    let mut k = start;
    while k < toks.len() {
        match toks[k].kind {
            Kind::Punct('{' | ';') => return Some(k),
            Kind::Punct('(' | '[') => k = close[k],
            _ => {}
        }
        k += 1;
    }
    None
}

/// For an `import`/`export` at `i`, the `from '...'` specifier of the same
/// statement, if it has one.
fn from_clause(toks: &[Tok], i: usize) -> Option<(String, u32)> {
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
    }
    None
}

/// End of a top-level binding: its `;`, or the token before the next
/// top-level statement.
fn binding_end(toks: &[Tok], close: &[usize], depth: &[u32], start: usize) -> usize {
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
}
