//! Module roots from manifests: `Cargo.toml`, `package.json`,
//! `pyproject.toml`. Only the package name is read.

use serde::{Deserialize, Serialize};

/// Bump when parsing changes, so cached results are recomputed.
pub const MANIFEST_VERSION: u32 = 1;

/// What kind of manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ManifestKind {
    /// Rust package.
    Cargo,
    /// npm package.
    Npm,
    /// Python project.
    Python,
}

/// A parsed manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// Kind.
    pub kind: ManifestKind,
    /// Package name, when it has one (a Cargo workspace root has none).
    pub name: Option<String>,
}

/// The manifest kind for a path, by file name.
pub fn manifest_kind(path: &str) -> Option<ManifestKind> {
    match path.rsplit('/').next()? {
        "Cargo.toml" => Some(ManifestKind::Cargo),
        "package.json" => Some(ManifestKind::Npm),
        "pyproject.toml" => Some(ManifestKind::Python),
        _ => None,
    }
}

/// The one field read: the rest is checked but takes no memory.
#[derive(Deserialize)]
struct Npm {
    name: String,
}

/// Reads the package name. TOML is scanned for `name = "..."` in the
/// `[package]` or `[project]` table, which covers real manifests without
/// a TOML parser.
pub fn parse(kind: ManifestKind, src: &str) -> Manifest {
    let name = match kind {
        ManifestKind::Npm => serde_json::from_str::<Npm>(src).ok().map(|p| p.name),
        ManifestKind::Cargo => toml_name(src, "package"),
        ManifestKind::Python => toml_name(src, "project").or_else(|| toml_name(src, "tool.poetry")),
    };
    Manifest { kind, name: name.filter(|n| !n.is_empty() && n.len() <= 214) }
}

fn toml_name(src: &str, table: &str) -> Option<String> {
    let header = format!("[{table}]");
    let mut in_table = false;
    for line in src.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_table = line == header;
            continue;
        }
        if !in_table {
            continue;
        }
        let Some(rest) = line.strip_prefix("name") else { continue };
        let rest = rest.trim_start().strip_prefix('=')?.trim();
        let quote = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
        return rest[1..].split(quote).next().map(String::from);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let cargo = "[workspace]\nmembers=[]\n[package]\nversion = \"1\"\nname = \"rivet-core\" # x\n[dependencies]\nname = \"no\"\n";
        assert_eq!(parse(ManifestKind::Cargo, cargo).name.as_deref(), Some("rivet-core"));
        assert_eq!(parse(ManifestKind::Cargo, "[workspace]\nmembers = []\n").name, None);
        assert_eq!(
            parse(ManifestKind::Npm, r#"{"name": "@roma/web", "version": "1.0.0"}"#).name.as_deref(),
            Some("@roma/web")
        );
        assert_eq!(parse(ManifestKind::Npm, "not json").name, None);
        assert_eq!(parse(ManifestKind::Python, "[project]\nname = 'tool'\n").name.as_deref(), Some("tool"));
        assert_eq!(manifest_kind("a/b/Cargo.toml"), Some(ManifestKind::Cargo));
    }
}
