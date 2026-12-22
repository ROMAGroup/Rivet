//! Rust: items, `use` trees, `mod` declarations, path references and
//! inline tests.

use super::lex::{Kind, Tok};
use super::{Budget, Extraction, Import, ImportKind, MAX_TEXT, Symbol, match_brackets};
use std::collections::BTreeSet;

const MAX_PATH_REFS: usize = 500;
/// Deepest `use` tree followed; deeper groups are reported, not read, so
/// hostile input can't exhaust the stack.
const MAX_USE_NESTING: usize = 64;
/// Deepest nesting of `mod`, `fn`, `trait` and `impl` bodies followed.
/// Qualified names grow with depth, so without a limit a file of nested
/// `mod a {` takes quadratic time and memory.
const MAX_SCOPE_NESTING: usize = 64;

/// `None` when the results don't fit in `budget`.
pub(super) fn extract(toks: &[Tok], budget: &mut Budget) -> Option<Extraction> {
    let close = match_brackets(toks);
    let stops = Stops::new(toks, &close);
    let mut out = Extraction::default();
    // (last token, name, is an inline `mod`)
    let mut scopes: Vec<(usize, String, bool)> = Vec::new();
    let mut path_refs = BTreeSet::new();
    let mut skip_until = 0usize;
    let mut too_deep: Option<u32> = None;
    let mut impl_header_end = 0usize;
    let mut i = 0;
    while i < toks.len() {
        if !budget.spend(&out) {
            return None;
        }
        while scopes.last().is_some_and(|(end, _, _)| i > *end) {
            scopes.pop();
        }
        let t = &toks[i];
        // An item that would open one scope too many is skipped whole.
        let opens_too_deep = scopes.len() >= MAX_SCOPE_NESTING;
        let qualify = |name: &str| -> String {
            let mut parts: Vec<&str> = scopes.iter().map(|(_, n, _)| n.as_str()).collect();
            parts.push(name);
            parts.join("::")
        };
        match &t.kind {
            Kind::Punct('#') if toks.get(i + 1).is_some_and(|n| n.is_p('[')) => {
                let end = close[i + 1].min(toks.len() - 1);
                out.has_inline_tests |= names_test(toks, &close, i + 2, end);
                if toks[i + 2..=end].iter().any(|x| x.is("path")) && toks.get(i + 2).is_some_and(|x| x.is("path")) {
                    out.notes.push(format!("#[path] attribute on line {} moves a module file; not followed", t.line));
                }
                i = end + 1;
                continue;
            }
            Kind::Ident(kw) if kw == "use" && i >= skip_until => {
                let end = stops.semi[i].unwrap_or(toks.len());
                let mut paths = Vec::new();
                let mut room = budget.left;
                let complete = use_tree(&toks[i + 1..end], &mut String::new(), &mut paths, 0, &mut room);
                if room == 0 {
                    return None;
                }
                if !complete {
                    out.notes.push(format!(
                        "use on line {} nests deeper than {MAX_USE_NESTING} levels; the deeper paths were not read",
                        t.line
                    ));
                }
                let depth = scopes.iter().filter(|s| s.2).count();
                for spec in paths.into_iter().filter_map(|p| outside_inline(&p, depth)) {
                    out.imports.push(Import { spec, names: vec![], line: t.line, kind: ImportKind::Static });
                }
                skip_until = end;
            }
            Kind::Ident(kw) if kw == "extern" && toks.get(i + 1).is_some_and(|x| x.is("crate")) => {
                if let Some(name) = toks.get(i + 2).and_then(Tok::ident) {
                    out.imports.push(Import {
                        spec: name.into(),
                        names: vec![],
                        line: t.line,
                        kind: ImportKind::Static,
                    });
                }
            }
            Kind::Ident(kw) if kw == "mod" => {
                if let Some(name) = toks.get(i + 1).and_then(Tok::ident) {
                    match toks.get(i + 2).map(|x| &x.kind) {
                        Some(Kind::Punct(';')) => out.imports.push(Import {
                            // Inside inline modules the file lives below
                            // them: `mod a { mod b; }` is `a/b.rs`.
                            spec: scopes
                                .iter()
                                .filter(|s| s.2)
                                .map(|s| s.1.as_str())
                                .chain([name])
                                .collect::<Vec<_>>()
                                .join("::"),
                            names: vec![],
                            line: t.line,
                            kind: ImportKind::ModDecl,
                        }),
                        Some(Kind::Punct('{')) => {
                            let end = close[i + 2];
                            if opens_too_deep {
                                too_deep.get_or_insert(t.line);
                                i = end + 1;
                                continue;
                            }
                            out.symbols.push(sym(qualify(name), "mod", t.line, toks, end));
                            scopes.push((end, name.to_string(), true));
                        }
                        _ => {}
                    }
                }
            }
            Kind::Ident(kw) if matches!(kw.as_str(), "fn" | "struct" | "enum" | "trait" | "union") => {
                if let Some(name) = toks.get(i + 1).and_then(Tok::ident) {
                    // `union` is also a plain identifier; require a body or generics after it.
                    let body = stops.body(toks, &close, i + 2);
                    if (kw != "union" || toks.get(i + 2).is_some_and(|x| x.is_p('{') || x.is_p('<')))
                        && let Some(end) = body
                    {
                        let opens = toks[end].is_p('}') && matches!(kw.as_str(), "fn" | "trait");
                        if opens && opens_too_deep {
                            too_deep.get_or_insert(t.line);
                            i = end + 1;
                            continue;
                        }
                        out.symbols.push(sym(qualify(name), kw, t.line, toks, end));
                        if opens {
                            scopes.push((end, name.to_string(), false));
                        }
                    }
                }
            }
            Kind::Ident(kw)
                if matches!(kw.as_str(), "const" | "static" | "type")
                    && !(i > 0 && (toks[i - 1].is_p('<') || toks[i - 1].is_p(','))) =>
            {
                let mut j = i + 1;
                if toks.get(j).is_some_and(|x| x.is("mut")) {
                    j += 1;
                }
                if let (Some(name), Some(next)) = (toks.get(j).and_then(Tok::ident), toks.get(j + 1)) {
                    let fits = if kw == "type" {
                        matches!(next.kind, Kind::Punct('=' | '<' | ';' | ':'))
                    } else {
                        next.is_p(':')
                    };
                    if fits && name != "_" && name != "fn" {
                        let end = stops.statement_end(toks, j + 1);
                        out.symbols.push(sym(qualify(name), kw, t.line, toks, end));
                    }
                }
            }
            Kind::Ident(kw) if kw == "macro_rules" && toks.get(i + 1).is_some_and(|x| x.is_p('!')) => {
                if let Some(name) = toks.get(i + 2).and_then(Tok::ident)
                    && let Some(end) = stops.body(toks, &close, i + 3)
                {
                    out.symbols.push(sym(qualify(name), "macro", t.line, toks, end));
                }
            }
            Kind::Ident(kw) if kw == "impl" && i >= impl_header_end && at_item_start(toks, i) => {
                let body = stops.item_end[i].filter(|&b| toks[b].is_p('{'));
                // Nothing up to the body can start another impl, so each
                // header is read once even when it yields no name.
                if let Some(b) = body {
                    impl_header_end = b;
                }
                if let Some(body) = body
                    && let Some(name) = impl_name(&toks[i + 1..body])
                {
                    let end = close[body];
                    if opens_too_deep {
                        too_deep.get_or_insert(t.line);
                        i = end + 1;
                        continue;
                    }
                    out.symbols.push(sym(qualify(&name), "impl", t.line, toks, end));
                    scopes.push((end, name, false));
                }
            }
            Kind::Ident(first) if i >= skip_until && path_refs.len() < MAX_PATH_REFS => {
                let starts_path = toks.get(i + 1).is_some_and(|x| x.is_p(':'))
                    && toks.get(i + 2).is_some_and(|x| x.is_p(':'))
                    && !(i > 0 && toks[i - 1].is_p(':'))
                    && first.chars().next().is_some_and(|c| c.is_ascii_lowercase())
                    && !matches!(first.as_str(), "std" | "core" | "alloc");
                if starts_path {
                    let mut segs = vec![first.clone()];
                    let mut j = i + 1;
                    while toks.get(j).is_some_and(|x| x.is_p(':')) && toks.get(j + 1).is_some_and(|x| x.is_p(':')) {
                        match toks.get(j + 2).and_then(Tok::ident) {
                            Some(seg) => segs.push(seg.to_string()),
                            None => break,
                        }
                        j += 3;
                    }
                    let depth = scopes.iter().filter(|s| s.2).count();
                    let spec = outside_inline(&segs.join("::"), depth);
                    if let Some(spec) = spec.filter(|s| segs.len() >= 2 && path_refs.insert(s.clone())) {
                        out.imports.push(Import { spec, names: vec![], line: t.line, kind: ImportKind::PathRef });
                    }
                    i = j;
                    continue;
                }
            }
            _ => {}
        }
        i += 1;
    }
    if let Some(line) = too_deep {
        out.notes
            .push(format!("items nested deeper than {MAX_SCOPE_NESTING} levels (first on line {line}) were not read"));
    }
    if path_refs.len() >= MAX_PATH_REFS {
        out.notes.push(format!("more than {MAX_PATH_REFS} distinct path references; the rest were not recorded"));
    }
    budget.spend(&out).then_some(out)
}

/// Rewrites a path written inside `depth` inline modules so it is
/// relative to the file's own module. Paths that stay inside the file
/// (`self::x`, or no more `super`s than enclosing inline modules) are
/// dropped: they create no dependency on another file.
fn outside_inline(spec: &str, depth: usize) -> Option<String> {
    if depth == 0 {
        return Some(spec.to_string());
    }
    let segs: Vec<&str> = spec.split("::").collect();
    if segs[0] == "self" {
        return None;
    }
    let supers = segs.iter().take_while(|s| **s == "super").count();
    if supers == 0 {
        return Some(spec.to_string());
    }
    if supers <= depth {
        return None;
    }
    Some(segs[depth..].join("::"))
}

fn sym(name: String, kind: &str, start: u32, toks: &[Tok], end: usize) -> Symbol {
    let end_line = toks.get(end).map(|t| t.line).unwrap_or(start).max(start);
    Symbol { name, kind: kind.to_string(), start, end: end_line }
}

/// An `impl` block can only stand where an item starts: first in the
/// file, after `{`, `}`, `;` or an attribute's `]`, or after `unsafe` or
/// `default`. Anywhere else `impl` is `impl Trait` in a type.
fn at_item_start(toks: &[Tok], i: usize) -> bool {
    let Some(prev) = i.checked_sub(1).map(|p| &toks[p]) else { return true };
    match &prev.kind {
        Kind::Punct(c) => matches!(c, '{' | '}' | ';' | ']'),
        Kind::Ident(w) => matches!(w.as_str(), "unsafe" | "default"),
        _ => false,
    }
}

/// Where each scan the extractor needs stops, for every start token,
/// worked out once from the end so the whole file costs linear time
/// however few terminators it has.
struct Stops {
    /// Next `;` at or after the token.
    semi: Vec<Option<usize>>,
    /// Next `{`, `;` or `}`, skipping `(...)` and `[...]`.
    item_end: Vec<Option<usize>>,
    /// Next `;` or `}`, skipping every bracket pair.
    statement: Vec<Option<usize>>,
}

impl Stops {
    fn new(toks: &[Tok], close: &[usize]) -> Self {
        let n = toks.len();
        let mut semi = vec![None; n + 1];
        let (mut item_end, mut statement) = (vec![None; n + 1], vec![None; n + 1]);
        // A bracket's closer is always after it, so `close[j] + 1 > j` is
        // already filled in when `j` is reached.
        for j in (0..n).rev() {
            let after_close = (close[j] != usize::MAX).then(|| close[j] + 1);
            semi[j] = if toks[j].is_p(';') { Some(j) } else { semi[j + 1] };
            item_end[j] = match toks[j].kind {
                Kind::Punct('{' | ';' | '}') => Some(j),
                Kind::Punct('(' | '[') => after_close.and_then(|a| item_end[a]),
                _ => item_end[j + 1],
            };
            statement[j] = match toks[j].kind {
                Kind::Punct(';' | '}') => Some(j),
                Kind::Punct('{' | '(' | '[') => after_close.and_then(|a| statement[a]),
                _ => statement[j + 1],
            };
        }
        Stops { semi, item_end, statement }
    }

    /// The closing `}` of an item body, or its `;`, skipping `(...)` and
    /// `[...]`; none when the enclosing block ends first.
    fn body(&self, toks: &[Tok], close: &[usize], start: usize) -> Option<usize> {
        let j = self.item_end.get(start).copied().flatten()?;
        match toks[j].kind {
            Kind::Punct('{') => Some(close[j]),
            Kind::Punct(';') => Some(j),
            _ => None,
        }
    }

    /// The `;` ending a `const`/`static`/`type`, skipping every bracket;
    /// the token before an enclosing `}`, or the last token.
    fn statement_end(&self, toks: &[Tok], start: usize) -> usize {
        match self.statement.get(start).copied().flatten() {
            Some(j) if toks[j].is_p(';') => j,
            Some(j) => j.saturating_sub(1),
            None => toks.len().saturating_sub(1),
        }
    }
}

/// `impl<T> Trait for Type<T> where ...` names `Type`.
fn impl_name(header: &[Tok]) -> Option<String> {
    let mut angle = 0i32;
    let mut start = 0;
    // Skip `<...>` right after `impl`.
    if header.first().is_some_and(|t| t.is_p('<')) {
        for (k, t) in header.iter().enumerate() {
            let arrow = k > 0 && header[k - 1].is_p('-');
            if t.is_p('<') {
                angle += 1;
            } else if t.is_p('>') && !arrow {
                angle -= 1;
                if angle == 0 {
                    start = k + 1;
                    break;
                }
            }
        }
    }
    let mut ty = &header[start..];
    if let Some(w) = ty.iter().position(|t| t.is("where")) {
        ty = &ty[..w];
    }
    angle = 0;
    for (k, t) in ty.iter().enumerate() {
        if t.is_p('<') {
            angle += 1;
        } else if t.is_p('>') && !(k > 0 && ty[k - 1].is_p('-')) {
            angle -= 1;
        } else if angle == 0 && t.is("for") {
            ty = &ty[k + 1..];
            break;
        }
    }
    let cut = ty.iter().position(|t| t.is_p('<')).unwrap_or(ty.len());
    ty[..cut].iter().rev().find_map(|t| t.ident().filter(|s| !matches!(*s, "dyn" | "mut")).map(String::from))
}

/// Flattens a `use` tree: `a::{b, c::{d as e}, self}` -> `a::b`, `a::c::d`, `a`.
/// Returns false when a group nested deeper than [`MAX_USE_NESTING`] was
/// left out. Every path repeats what its group starts with, so they are
/// counted against `room`, which is 0 when they didn't fit.
fn use_tree(toks: &[Tok], prefix: &mut String, out: &mut Vec<String>, nest: usize, room: &mut usize) -> bool {
    if *room == 0 {
        return true;
    }
    if nest > MAX_USE_NESTING {
        return false;
    }
    let mut complete = true;
    let mut k = 0;
    let base_len = prefix.len();
    let push_seg = |p: &mut String, s: &str| {
        if !p.is_empty() {
            p.push_str("::");
        }
        p.push_str(s);
    };
    while k < toks.len() {
        let t = &toks[k];
        match &t.kind {
            Kind::Ident(s) if s == "as" => k += 1, // skip the alias name
            Kind::Ident(s) if s == "self" && !prefix.is_empty() => {}
            Kind::Ident(s) if s == "pub" => {}
            Kind::Ident(s) => push_seg(prefix, s),
            Kind::Punct('{') => {
                if prefix.len() > MAX_TEXT {
                    *room = 0;
                    return true;
                }
                let mut depth = 0;
                let mut item_start = k + 1;
                for j in k + 1..toks.len() {
                    match toks[j].kind {
                        Kind::Punct('{') => depth += 1,
                        Kind::Punct('}') if depth > 0 => depth -= 1,
                        Kind::Punct(',' | '}') if depth == 0 => {
                            let mut p = prefix.clone();
                            complete &= use_tree(&toks[item_start..j], &mut p, out, nest + 1, room);
                            item_start = j + 1;
                            if toks[j].is_p('}') {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                prefix.truncate(base_len);
                return complete;
            }
            Kind::Punct(',') => {
                // Top-level comma only appears in malformed input.
                break;
            }
            _ => {}
        }
        k += 1;
    }
    if !prefix.is_empty() {
        *room = room.saturating_sub(prefix.len() + 24);
        out.push(prefix.clone());
    }
    prefix.truncate(base_len);
    complete
}

/// True when an attribute's tokens `from..=end` name `test`, as `#[test]`
/// and `#[cfg(test)]` do. What stands in `not(...)` is code for every build
/// but the tests' (`#[cfg(not(test))]`), so it doesn't count.
fn names_test(toks: &[Tok], close: &[usize], from: usize, end: usize) -> bool {
    let mut k = from;
    while k <= end {
        if toks[k].is("test") {
            return true;
        }
        let negated = toks[k].is("not") && toks.get(k + 1).is_some_and(|n| n.is_p('('));
        k = if negated { close[k + 1].min(end) + 1 } else { k + 1 };
    }
    false
}

#[cfg(test)]
mod tests {
    use super::super::lex::{Syntax, lex};
    use super::*;

    fn extract(src: &str) -> Extraction {
        crate::extract::extract(crate::lang::Language::Rust, src)
    }

    #[test]
    fn only_attributes_that_ask_for_tests_mark_a_file() {
        for (attr, want) in [
            ("#[test]", true),
            ("#[cfg(test)]", true),
            ("#[tokio::test]", true),
            ("#[cfg(all(test, unix))]", true),
            ("#[cfg(all(not(windows), test))]", true),
            ("#[cfg(not(test))]", false),
            ("#[cfg(all(unix, not(any(test, doc))))]", false),
            ("#[cfg_attr(not(test), no_main)]", false),
            ("#[cfg(not(test", false),
        ] {
            assert_eq!(extract(&format!("{attr}\npub fn f() {{}}\n")).has_inline_tests, want, "{attr}");
        }
    }

    #[test]
    fn items_spans_and_scopes() {
        let src = r#"
use crate::store::{Store, events::{self, Appended as A}};
use serde::Serialize;
mod lexer;
pub struct Point { x: i32 }
impl<T: Into<u8>> From<T> for Point {
    fn from(t: T) -> Self {
        Point { x: 0 }
    }
}
const LIMIT: [u8; 2] = [0; 2];
pub fn helper<'a>(s: &'a str) -> &'a str { s }
#[cfg(test)]
mod tests {
    #[test]
    fn works() { crate::store::open(); }
}
"#;
        let x = extract(src);
        let names: Vec<(&str, &str, u32, u32)> =
            x.symbols.iter().map(|s| (s.name.as_str(), s.kind.as_str(), s.start, s.end)).collect();
        assert_eq!(
            names,
            [
                ("Point", "struct", 5, 5),
                ("Point", "impl", 6, 10),
                ("Point::from", "fn", 7, 9),
                ("LIMIT", "const", 11, 11),
                ("helper", "fn", 12, 12),
                ("tests", "mod", 14, 17),
                ("tests::works", "fn", 16, 16),
            ]
        );
        let specs: Vec<(&str, ImportKind)> = x.imports.iter().map(|i| (i.spec.as_str(), i.kind)).collect();
        assert_eq!(
            specs,
            [
                ("crate::store::Store", ImportKind::Static),
                ("crate::store::events", ImportKind::Static),
                ("crate::store::events::Appended", ImportKind::Static),
                ("serde::Serialize", ImportKind::Static),
                ("lexer", ImportKind::ModDecl),
                ("crate::store::open", ImportKind::PathRef),
            ]
        );
        assert!(x.has_inline_tests);
    }

    #[test]
    fn impl_names() {
        for (src, want) in [
            ("impl Store {}", "Store"),
            ("impl<T> fmt::Display for Wrapper<T> where T: Fn() -> u8 {}", "Wrapper"),
            ("impl BlobCache for crate::Store {}", "Store"),
            ("impl<F: Fn() -> X> Run for F {}", "F"),
        ] {
            let x = extract(src);
            assert_eq!(x.symbols[0].name, want, "{src}");
        }
    }

    #[test]
    fn keywords_in_strings_and_comments_are_ignored() {
        let x = extract("// fn fake() {}\nlet s = \"struct Fake {}\"; /* mod hidden; */");
        assert!(x.symbols.is_empty() && x.imports.is_empty());
    }
    #[test]
    fn a_string_right_after_greater_than_is_still_a_string() {
        // Only JSX has text after a `>`; here the odd quote opens a string
        // that ends on a later line.
        let x = extract("fn f(a: &str) -> bool {\n    a >\"{\n\"\n}\nfn g() {}\n");
        let spans: Vec<_> = x.symbols.iter().map(|s| (s.name.as_str(), s.start, s.end)).collect();
        assert_eq!(spans, [("f", 1, 4), ("g", 5, 5)]);
    }

    #[test]
    fn impl_blocks_only_where_items_start() {
        let src = "unsafe impl Send for A {}\n#[cfg(test)]\nimpl B {}\nfn f(x: &impl T, y: Box<impl U>) {\n    let a = 1;\n    impl C {}\n}\n";
        let names: Vec<String> = extract(src).symbols.into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["A", "B", "f", "f::C"]);
    }

    #[test]
    fn a_use_group_stops_when_its_paths_fill_the_room() {
        let toks = lex(&format!("{}::{{{}}}", "a".repeat(100), "b,".repeat(1000)), Syntax::Rust);
        let (mut paths, mut room) = (Vec::new(), 1000);
        use_tree(&toks, &mut String::new(), &mut paths, 0, &mut room);
        assert!(room == 0 && paths.len() < 10, "{room} left, {} paths", paths.len());
    }

    #[test]
    fn deep_nesting_is_reported_not_followed() {
        let n = 200;
        let src = format!("{}fn x() {{}}{}\nfn after() {{}}\n", "mod a { ".repeat(n), "}".repeat(n));
        let x = extract(&src);
        assert_eq!(x.symbols.len(), MAX_SCOPE_NESTING + 1, "the deep ones dropped, `after` kept");
        assert_eq!(x.symbols.last().map(|s| s.name.as_str()), Some("after"));
        assert_eq!(x.notes.len(), 1, "{:?}", x.notes);
        let src = format!("use {}x{};\n", "a::{".repeat(100), "}".repeat(100));
        let x = extract(&src);
        assert!(x.imports.is_empty() && x.notes.len() == 1, "{x:?}");
        let src = format!("use {}x{};\n", "a::{".repeat(MAX_USE_NESTING), "}".repeat(MAX_USE_NESTING));
        let x = extract(&src);
        assert_eq!(x.imports.len(), 1);
        assert!(x.notes.is_empty(), "{:?}", x.notes);
    }

    // The scans `Stops` replaced, kept as the reference it must match.
    fn naive_body(toks: &[Tok], close: &[usize], start: usize) -> Option<usize> {
        let mut j = start;
        while j < toks.len() {
            match toks[j].kind {
                Kind::Punct('{') => return Some(close[j]),
                Kind::Punct(';') => return Some(j),
                Kind::Punct('(' | '[') => j = close[j],
                Kind::Punct('}') => return None,
                _ => {}
            }
            j += 1;
        }
        None
    }

    fn naive_statement_end(toks: &[Tok], close: &[usize], start: usize) -> usize {
        let mut j = start;
        while j < toks.len() {
            match toks[j].kind {
                Kind::Punct(';') => return j,
                Kind::Punct('{' | '(' | '[') => j = close[j],
                Kind::Punct('}') => return j.saturating_sub(1),
                _ => {}
            }
            j += 1;
        }
        toks.len().saturating_sub(1)
    }

    #[test]
    fn stops_match_the_scans_they_replace() {
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let pieces = ["a ", "{ ", "} ", "( ", ") ", "[ ", "] ", "; ", "impl ", "fn "];
        for _ in 0..400 {
            let src: String = (0..40)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    pieces[(x % pieces.len() as u64) as usize]
                })
                .collect();
            let toks = lex(&src, Syntax::Rust);
            let close = match_brackets(&toks);
            let stops = Stops::new(&toks, &close);
            for j in 0..toks.len() {
                assert_eq!(stops.body(&toks, &close, j), naive_body(&toks, &close, j), "{src:?} at {j}");
                assert_eq!(stops.statement_end(&toks, j), naive_statement_end(&toks, &close, j), "{src:?} at {j}");
                let semi = (j..toks.len()).find(|&k| toks[k].is_p(';'));
                assert_eq!(stops.semi[j], semi);
            }
        }
    }
}
