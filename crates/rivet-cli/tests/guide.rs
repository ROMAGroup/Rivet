//! What docs/self-hosting.md tells people to type exists. Whoever follows it
//! has nobody to ask.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: &str) -> String {
    std::fs::read_to_string(root().join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// Every word of `text` that begins with `start`, made of the letters in `of`.
fn words<'a>(text: &'a str, start: &str, of: impl Fn(char) -> bool) -> BTreeSet<&'a str> {
    text.match_indices(start)
        .map(|(i, _)| {
            let rest = &text[i..];
            &rest[..rest.find(|c| !of(c)).unwrap_or(rest.len())]
        })
        .collect()
}

#[test]
fn every_setting_in_the_guide_is_one() {
    let guide = read("docs/self-hosting.md");
    let table = read("docs/rivetga-setup.md");
    let start = read("deploy/fly/start.sh");
    let names = words(&guide, "RIVET_", |c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    assert!(names.len() >= 4, "{names:?}");
    for n in names {
        // The key's text is a setting of the start script alone.
        assert!(table.contains(&format!("| `{n}`")) || start.contains(&format!("${{{n}:-}}")), "{n}");
    }
}

#[test]
fn every_command_in_the_guide_exists_with_its_options() {
    let guide = read("docs/self-hosting.md");
    let mut seen = BTreeSet::new();
    for (i, _) in guide.match_indices("rivet-cmd ") {
        let line = guide[i..].split(['\n', '`', '"']).next().unwrap();
        let mut parts = line.split_whitespace().skip(1);
        let Some(command) = parts.next().filter(|c| *c != "…") else { continue };
        let out = Command::new(env!("CARGO_BIN_EXE_rivet")).args([command, "--help"]).output().unwrap();
        let usage = String::from_utf8(out.stdout).unwrap();
        assert!(out.status.success(), "rivet {command}");
        for option in parts.filter(|p| p.starts_with("--")) {
            assert!(usage.contains(option), "rivet {command} {option}");
        }
        seen.insert(command.to_string());
    }
    assert_eq!(seen, ["reconcile", "status"].map(String::from).into());
}

/// GitHub's name for a heading in a link.
fn anchor(heading: &str) -> String {
    let kept = |c: &char| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_');
    heading.trim_start_matches('#').trim().to_lowercase().chars().filter(kept).collect::<String>().replace(' ', "-")
}

#[test]
fn every_link_in_the_guide_leads_somewhere() {
    let guide = read("docs/self-hosting.md");
    let mut links = 0;
    for (i, _) in guide.match_indices("](") {
        let to = guide[i + 2..].split(')').next().unwrap();
        if to.starts_with("https://") {
            continue;
        }
        let (file, place) = to.split_once('#').unwrap_or((to, ""));
        let file = if file.is_empty() { "self-hosting.md" } else { file };
        let text = read(&format!("docs/{file}"));
        let found = place.is_empty() || text.lines().any(|l| l.starts_with('#') && anchor(l) == place);
        assert!(found, "{to}");
        links += 1;
    }
    assert!(links > 8, "{links}");
}
