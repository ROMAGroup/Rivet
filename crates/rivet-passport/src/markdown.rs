//! Renders a passport as Markdown for a GitHub check run summary.

use rivet_core::passport::{ChangePassport, SymbolChange};
use std::fmt::Write;

/// GitHub rejects check run summaries over 65535 characters.
const LIMIT: usize = 60_000;
/// Rows shown per section; the full passport is in the stored JSON.
const ROWS: usize = 15;

/// Markdown summary of a passport.
pub fn render_markdown(p: &ChangePassport) -> String {
    let mut s = String::new();
    let added: u32 = p.changed_files.iter().map(|f| f.lines_added).sum();
    let removed: u32 = p.changed_files.iter().map(|f| f.lines_removed).sum();
    let tests = p.required_validation.len();
    let _ = writeln!(
        s,
        "**{} file(s) changed** (+{added} / -{removed}), **{} downstream consumer(s)**, **{tests} validation target(s)**, **{} unknown(s)**.\n",
        p.changed_files.len(),
        p.downstream_consumers.len(),
        p.unknowns.len()
    );
    if !p.affected_modules.is_empty() {
        let mods: Vec<String> =
            p.affected_modules.iter().map(|m| format!("`{}` ({})", code(&m.name), hops(m.distance))).collect();
        let _ = writeln!(s, "**Affected modules:** {}\n", mods.join(", "));
    }
    section(&mut s, "Changed symbols", &p.changed_symbols, |c| {
        let what = match c.change {
            SymbolChange::Added => "added",
            SymbolChange::Modified => "modified",
            SymbolChange::Removed => "removed",
        };
        format!("`{}` {} {what} in `{}`", code(&c.name), md(&c.kind), code(&c.path))
    });
    section(&mut s, "Downstream consumers", &p.downstream_consumers, |d| {
        let via = d.evidence.first().map(|e| format!(": {}", md(&e.detail))).unwrap_or_default();
        format!("`{}` ({}, {:?} confidence){via}", code(&d.name), hops(d.distance), d.confidence)
    });
    section(&mut s, "Required validation", &p.required_validation, |v| {
        format!("`{}`: {} ({:?} confidence)", code(&v.target), md(&v.reason), v.confidence)
    });
    section(&mut s, "Related open changes", &p.related_changes, |r| {
        let shared = if r.shared_paths.is_empty() {
            format!("same module(s): {}", r.shared_modules.join(", "))
        } else {
            format!("same file(s): {}", r.shared_paths.join(", "))
        };
        format!("#{} {}: {}", r.number, md(&r.title), md(&shared))
    });
    section(&mut s, "What Rivet could not determine", &p.unknowns, |u| md(&u.summary));
    let _ = writeln!(
        s,
        "\n<sub>Change Passport `{}` for `{}`..`{}`. Indexed {} files in {} ms ({} cached, {} analysed).</sub>",
        p.schema,
        short(&p.base_sha),
        short(&p.head_sha),
        p.stats.files_indexed,
        p.stats.duration_ms,
        p.stats.cache_hits,
        p.stats.cache_misses
    );
    if s.len() > LIMIT {
        let mut cut = LIMIT;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s.push_str("\n\n(Summary cut to fit GitHub's limit.)");
    }
    s
}

fn section<T>(s: &mut String, title: &str, items: &[T], row: impl Fn(&T) -> String) {
    if items.is_empty() {
        return;
    }
    let _ = writeln!(s, "### {title}\n");
    for item in items.iter().take(ROWS) {
        let _ = writeln!(s, "- {}", row(item));
    }
    if items.len() > ROWS {
        let _ = writeln!(s, "- ...and {} more", items.len() - ROWS);
    }
    s.push('\n');
}

fn hops(d: u32) -> String {
    match d {
        0 => "changed".into(),
        1 => "1 hop".into(),
        n => format!("{n} hops"),
    }
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

/// Text placed inside backticks: only a backtick or line break could
/// break out, and `<` stays literal in code spans.
fn code(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c == '`' {
                '\''
            } else if c == '\n' || c == '\r' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// Neutralises Markdown and HTML in repository-controlled text (titles,
/// paths in sentences), so crafted names cannot inject links or markup.
fn md(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '\n' | '\r' => out.push(' '),
            '\\' | '`' | '*' | '_' | '[' | ']' | '(' | ')' | '#' | '|' | '!' | '~' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_repository_text() {
        assert_eq!(md("[x](http://e) <b>"), "\\[x\\]\\(http://e\\) &lt;b&gt;");
        assert_eq!(code("a`b\nc"), "a'b c");
    }
}
