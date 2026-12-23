//! Renders a passport as Markdown for a GitHub check run summary.

use rivet_core::passport::{ChangePassport, PassportTotals, SymbolChange};
use std::fmt::Write;

/// GitHub rejects check run summaries over 65535 characters.
const LIMIT: usize = 60_000;
/// Rows shown per section; the full passport is in the stored JSON.
const ROWS: usize = 15;

/// Markdown summary of a passport.
pub fn render_markdown(p: &ChangePassport) -> String {
    let mut s = String::new();
    let t = headline_totals(p);
    if let Some(why) = crate::gave_up(p) {
        // Counts of zero would read as a small change.
        let _ = writeln!(s, "**Not analysed: this change {}.**\n", why.says());
    } else {
        let _ = writeln!(
            s,
            "**{} file(s) changed** (+{} / -{}), **{} downstream consumer(s)**, **{} validation target(s)**, **{} unknown(s)**.\n",
            t.files_changed,
            t.lines_added,
            t.lines_removed,
            t.downstream_consumers,
            t.validation_targets,
            p.unknowns.len()
        );
    }
    if crate::counts_are_minimum(p) {
        s.push_str("**Rivet did not read all of this repository, so these counts are minimums.**\n\n");
    }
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
    section(&mut s, "CI results", &p.completed_validation, |v| format!("`{}`: {}", code(&v.target), md(&v.reason)));
    section(&mut s, "Why CI failed", &p.ci_failures, |v| {
        format!("`{}`: {} ({:?} confidence)", code(&v.target), md(&v.reason), v.confidence)
    });
    section(&mut s, "CI checks at risk", &p.ci_risk, |v| {
        format!("`{}`: {} ({:?} confidence)", code(&v.target), md(&v.reason), v.confidence)
    });
    section(&mut s, "Possible collisions with open changes", &p.collisions, |c| {
        format!("#{} {}: {} ({:?} confidence)", c.number, md(&c.title), md(&c.summary), c.confidence)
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

/// The whole change's totals. Passports stored before totals were
/// recorded fall back to counting the (possibly cut) lists.
fn headline_totals(p: &ChangePassport) -> PassportTotals {
    if p.stats.totals == PassportTotals::default() { p.list_totals() } else { p.stats.totals.clone() }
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
    use rivet_core::finding::Confidence;
    use rivet_core::passport::{ChangeKind, ChangedFile, PASSPORT_SCHEMA, PassportStats, RelatedChange, Unknown};
    use rivet_core::repo::RepoKey;

    #[test]
    fn escapes_repository_text() {
        assert_eq!(md("[x](http://e) <b>"), "\\[x\\]\\(http://e\\) &lt;b&gt;");
        assert_eq!(code("a`b\nc"), "a'b c");
    }
    fn passport() -> ChangePassport {
        ChangePassport {
            schema: PASSPORT_SCHEMA.into(),
            repo: RepoKey::parse("github:roma/fixture").unwrap(),
            number: Some(1),
            base_sha: "a".repeat(40),
            head_sha: "b".repeat(40),
            changed_files: vec![],
            changed_symbols: vec![],
            affected_modules: vec![],
            downstream_consumers: vec![],
            related_changes: vec![],
            constraints: vec![],
            required_validation: vec![],
            completed_validation: vec![],
            ci_risk: vec![],
            ci_failures: vec![],
            collisions: vec![],
            unknowns: vec![],
            stats: PassportStats::default(),
        }
    }

    fn file(path: &str, added: u32) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            old_path: None,
            kind: ChangeKind::Modified,
            language: None,
            module: "m".into(),
            is_test: false,
            lines_added: added,
            lines_removed: 1,
        }
    }

    fn unknown(summary: &str) -> Unknown {
        Unknown { code: "x".into(), summary: summary.into(), evidence: vec![] }
    }

    #[test]
    fn escapes_pipes_and_line_breaks() {
        assert_eq!(md("a|b\nc\rd"), "a\\|b c d");
        assert_eq!(md("~*_#!&"), "\\~\\*\\_\\#\\!&amp;");
        let mut p = passport();
        p.related_changes.push(RelatedChange {
            number: 7,
            title: "x | y\n## z".into(),
            shared_paths: vec!["a.rs".into()],
            shared_modules: vec![],
            confidence: Confidence::High,
        });
        let out = render_markdown(&p);
        assert!(out.contains("- #7 x \\| y \\#\\# z: same file\\(s\\): a.rs\n"), "{out}");
        assert!(!out.contains("\n## z"), "a title must not start a heading: {out}");
    }

    #[test]
    fn sections_show_fifteen_rows_then_a_count() {
        let mut p = passport();
        p.unknowns = (0..20).map(|i| unknown(&format!("gap {i}"))).collect();
        let out = render_markdown(&p);
        assert!(out.contains("### What Rivet could not determine\n\n- gap 0\n"), "{out}");
        assert!(out.contains("- gap 14\n- ...and 5 more\n"), "{out}");
        assert!(!out.contains("gap 15"), "{out}");
        p.unknowns.truncate(ROWS + 1);
        assert!(render_markdown(&p).contains("- ...and 1 more\n"));
        p.unknowns.truncate(ROWS);
        assert!(!render_markdown(&p).contains("more"));
        p.unknowns.clear();
        assert!(!render_markdown(&p).contains("could not determine"), "an empty section is left out");
    }

    #[test]
    fn long_summaries_are_cut_on_a_character_boundary() {
        let mut p = passport();
        p.unknowns = (0..ROWS).map(|_| unknown(&"é".repeat(LIMIT))).collect();
        let out = render_markdown(&p);
        assert!(out.ends_with("\n\n(Summary cut to fit GitHub's limit.)"), "{}", &out[out.len() - 80..]);
        assert!(out.len() <= LIMIT + 64);
        let mut short = passport();
        short.unknowns = vec![unknown("fine")];
        assert!(!render_markdown(&short).contains("cut to fit"));
    }

    #[test]
    fn a_change_that_was_not_analysed_shows_no_counts() {
        use crate::GaveUp;
        let repo = RepoKey::parse("github:roma/fixture").unwrap();
        for (why, first) in [
            (GaveUp::TooLarge, "**Not analysed: this change is too large to fetch.**\n"),
            (GaveUp::TooSlow, "**Not analysed: this change takes too long.**\n"),
        ] {
            let p = crate::not_analysed(&repo, 1, &"a".repeat(40), &"b".repeat(40), why, "too much");
            assert_eq!(crate::gave_up(&p), Some(why));
            let out = render_markdown(&p);
            assert!(out.starts_with(first), "{out}");
            assert!(!out.contains("file(s) changed"), "{out}");
            assert!(out.contains("### What Rivet could not determine\n\n- Rivet did not analyse this change"), "{out}");
        }
        assert_eq!(crate::gave_up(&passport()), None);
    }

    #[test]
    fn headline_uses_recorded_totals_or_counts_the_lists() {
        let mut p = passport();
        p.changed_files = vec![file("a.rs", 3), file("b.rs", 4)];
        let head = |p: &ChangePassport| render_markdown(p).lines().next().unwrap().to_string();
        assert!(head(&p).starts_with("**2 file(s) changed** (+7 / -2)"), "{}", head(&p));
        p.stats.totals = PassportTotals {
            files_changed: 300,
            lines_added: 900,
            lines_removed: 20,
            symbols_changed: 0,
            downstream_consumers: 250,
            validation_targets: 210,
        };
        let h = head(&p);
        assert!(
            h.starts_with(
                "**300 file(s) changed** (+900 / -20), **250 downstream consumer(s)**, **210 validation target(s)**"
            ),
            "{h}"
        );
        assert_eq!(hops(0), "changed");
        assert_eq!(hops(1), "1 hop");
        assert_eq!(hops(3), "3 hops");
        assert_eq!(short("abc"), "abc");
    }
}
