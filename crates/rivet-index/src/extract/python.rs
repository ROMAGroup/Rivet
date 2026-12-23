//! Python: `def`/`class` by indentation, `import` and `from ... import`.

use super::lex::{Kind, Tok};
use super::{Budget, Extraction, Import, ImportKind, Symbol};

/// `None` when the results don't fit in `budget`.
pub(super) fn extract(toks: &[Tok], budget: &mut Budget) -> Option<Extraction> {
    let starts = logical_line_starts(toks);
    let mut out = Extraction::default();
    // (indent, qualified name, index into out.symbols)
    let mut stack: Vec<(u32, String, usize)> = Vec::new();
    let mut decorator_line: Option<u32> = None;
    for (n, &s) in starts.iter().enumerate() {
        if !budget.spend(&out) {
            return None;
        }
        let end = starts.get(n + 1).copied().unwrap_or(toks.len());
        let line_toks = &toks[s..end];
        let t = &toks[s];
        let prev_line = if s > 0 { toks[s - 1].last_line() } else { t.line };
        while stack.last().is_some_and(|(indent, _, _)| t.col <= *indent) {
            if let Some((_, _, idx)) = stack.pop() {
                out.symbols[idx].end = prev_line.max(out.symbols[idx].start);
            }
        }
        if t.is_p('@') {
            decorator_line.get_or_insert(t.line);
            continue;
        }
        let (kw_at, kind) = match (line_toks.first(), line_toks.get(1)) {
            (Some(a), Some(b)) if a.is("async") && b.is("def") => (1, "def"),
            (Some(a), _) if a.is("def") => (0, "def"),
            (Some(a), _) if a.is("class") => (0, "class"),
            _ => (usize::MAX, ""),
        };
        if kw_at != usize::MAX {
            if let Some(name) = line_toks.get(kw_at + 1).and_then(Tok::ident) {
                let qualified = match stack.last() {
                    Some((_, parent, _)) => format!("{parent}.{name}"),
                    None => name.to_string(),
                };
                let start = decorator_line.unwrap_or(t.line);
                out.symbols.push(Symbol { name: qualified.clone(), kind: kind.into(), start, end: t.line });
                stack.push((t.col, qualified, out.symbols.len() - 1));
            }
        } else if t.is("import") {
            for spec in dotted_list(&line_toks[1..]) {
                out.imports.push(Import { spec, names: vec![], line: t.line, kind: ImportKind::Static });
            }
        } else if t.is("from") {
            let mut k = 1;
            let mut spec = String::new();
            while let Some(tok) = line_toks.get(k) {
                match &tok.kind {
                    Kind::Punct('.') => spec.push('.'),
                    Kind::Ident(w) if w == "import" => break,
                    Kind::Ident(w) => spec.push_str(w),
                    _ => {}
                }
                k += 1;
            }
            let names: Vec<String> = line_toks[k.min(line_toks.len())..]
                .iter()
                .enumerate()
                .filter(|(j, _)| *j > 0 && !line_toks[k + j - 1].is("as"))
                .filter_map(|(_, x)| x.ident().filter(|w| *w != "as" && *w != "import").map(String::from))
                .collect();
            if !spec.is_empty() {
                out.imports.push(Import { spec, names, line: t.line, kind: ImportKind::Static });
            }
        }
        decorator_line = None;
        // Dynamic imports anywhere on the line.
        for (j, x) in line_toks.iter().enumerate() {
            if (x.is("import_module") || x.is("__import__")) && line_toks.get(j + 1).is_some_and(|p| p.is_p('(')) {
                match line_toks.get(j + 2).and_then(Tok::str) {
                    Some(lit) if !lit.contains('{') => out.imports.push(Import {
                        spec: lit.to_string(),
                        names: vec![],
                        line: x.line,
                        kind: ImportKind::Dynamic,
                    }),
                    _ => out.notes.push(format!("dynamic import with a computed name on line {}", x.line)),
                }
            }
        }
    }
    let last = toks.last().map(Tok::last_line).unwrap_or(1);
    for (_, _, idx) in stack {
        out.symbols[idx].end = last.max(out.symbols[idx].start);
    }
    budget.spend(&out).then_some(out)
}

/// Token indices that begin a logical line: outside brackets, first on
/// their physical line, not after a `\` continuation.
fn logical_line_starts(toks: &[Tok]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    for (i, t) in toks.iter().enumerate() {
        let new_line = i == 0 || (t.line > toks[i - 1].line && !toks[i - 1].is_p('\\'));
        if depth <= 0 && new_line {
            depth = 0;
            out.push(i);
        }
        match t.kind {
            Kind::Punct('(' | '[' | '{') => depth += 1,
            Kind::Punct(')' | ']' | '}') => depth -= 1,
            _ => {}
        }
    }
    out
}

/// `a.b as c, d` -> `a.b`, `d`.
fn dotted_list(toks: &[Tok]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut skip_alias = false;
    for t in toks {
        match &t.kind {
            Kind::Ident(w) if w == "as" => skip_alias = true,
            Kind::Ident(_) if skip_alias => skip_alias = false,
            Kind::Ident(w) => cur.push_str(w),
            Kind::Punct('.') => cur.push('.'),
            Kind::Punct(',') => out.extend((!cur.is_empty()).then(|| std::mem::take(&mut cur))),
            _ => {}
        }
    }
    out.extend((!cur.is_empty()).then_some(cur));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extract(src: &str) -> Extraction {
        crate::extract::extract(crate::lang::Language::Python, src)
    }

    #[test]
    fn defs_classes_and_spans() {
        let src = "import os, a.b as ab\nfrom ..pkg.mod import (x,\n    y as z)\n\n@decorator\nclass Uploader(Base):\n    def __init__(self):\n        self.n = 1\n\n    async def retry(self):\n        '''doc\n        def fake(): pass'''\n        return 2\n\ndef top():\n    return importlib.import_module('plugins.x')\n";
        let x = extract(src);
        let names: Vec<(&str, u32, u32)> = x.symbols.iter().map(|s| (s.name.as_str(), s.start, s.end)).collect();
        assert_eq!(
            names,
            [("Uploader", 5, 13), ("Uploader.__init__", 7, 8), ("Uploader.retry", 10, 13), ("top", 15, 16)]
        );
        let specs: Vec<(&str, Vec<String>)> = x.imports.iter().map(|i| (i.spec.as_str(), i.names.clone())).collect();
        assert_eq!(
            specs,
            [
                ("os", vec![]),
                ("a.b", vec![]),
                ("..pkg.mod", vec!["x".to_string(), "y".to_string()]),
                ("plugins.x", vec![]),
            ]
        );
        assert_eq!(x.imports[3].kind, ImportKind::Dynamic);
    }

    #[test]
    fn computed_dynamic_import_is_a_note() {
        let x = extract("m = __import__(name)\n");
        assert_eq!(x.notes.len(), 1);
    }
}
