//! Which files Rivet analyses, and which are tests.

use serde::{Deserialize, Serialize};

/// A language with an extractor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    /// `.rs`
    Rust,
    /// `.py`, `.pyi`
    Python,
    /// `.js`, `.jsx`, `.mjs`, `.cjs`
    JavaScript,
    /// `.ts`, `.tsx`, `.mts`, `.cts`
    TypeScript,
}

impl Language {
    /// Detects the language from a path's extension.
    pub fn from_path(path: &str) -> Option<Language> {
        let ext = path.rsplit_once('.').map(|(_, e)| e)?;
        Some(match ext {
            "rs" => Language::Rust,
            "py" | "pyi" => Language::Python,
            "js" | "jsx" | "mjs" | "cjs" => Language::JavaScript,
            "ts" | "tsx" | "mts" | "cts" => Language::TypeScript,
            _ => return None,
        })
    }

    /// Stable name, also the analysis cache key.
    pub fn as_str(self) -> &'static str {
        match self {
            Language::Rust => "rust",
            Language::Python => "python",
            Language::JavaScript => "javascript",
            Language::TypeScript => "typescript",
        }
    }
}

/// True when the file may hold JSX: all JavaScript, but of TypeScript only
/// `.tsx`, as TypeScript itself decides.
pub fn may_hold_jsx(path: &str) -> bool {
    Language::from_path(path) == Some(Language::JavaScript) || path.ends_with(".tsx")
}

/// True when the path is a test file by its language's usual convention.
/// Rust files holding `#[test]` are found by extraction instead.
pub fn is_test_path(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    let in_dir = |d: &str| path.starts_with(&format!("{d}/")) || path.contains(&format!("/{d}/"));
    match Language::from_path(path) {
        Some(Language::Rust) => in_dir("tests") || file.ends_with("_test.rs") || file.ends_with("_tests.rs"),
        Some(Language::Python) => {
            (file.starts_with("test_") || file.ends_with("_test.py") || file == "conftest.py")
                || (in_dir("tests") && file != "__init__.py")
        }
        Some(Language::JavaScript | Language::TypeScript) => {
            let stem = file.split('.').collect::<Vec<_>>();
            in_dir("__tests__") || stem.len() >= 3 && matches!(stem[stem.len() - 2], "test" | "spec")
        }
        None => false,
    }
}

/// Paths whose change can affect a whole build: manifests, lock files, CI
/// and toolchain files. Their impact is not modelled yet.
pub fn is_build_file(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    matches!(
        file,
        "Cargo.toml"
            | "Cargo.lock"
            | "build.rs"
            | "rust-toolchain.toml"
            | "rust-toolchain"
            | "package.json"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "tsconfig.json"
            | "pyproject.toml"
            | "setup.py"
            | "setup.cfg"
            | "requirements.txt"
            | "poetry.lock"
            | "uv.lock"
            | "Makefile"
            | "Dockerfile"
    ) || path.starts_with(".github/workflows/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_and_tests() {
        assert_eq!(Language::from_path("src/a.rs"), Some(Language::Rust));
        assert_eq!(Language::from_path("web/App.tsx"), Some(Language::TypeScript));
        assert_eq!(Language::from_path("README.md"), None);
        assert_eq!(Language::from_path("Makefile"), None);
        for t in [
            "tests/api.rs",
            "crates/x/tests/a.rs",
            "pkg/test_x.py",
            "pkg/tests/helpers.py",
            "src/a.test.ts",
            "src/__tests__/b.js",
            "x.spec.mjs",
        ] {
            assert!(is_test_path(t), "{t}");
        }
        for t in
            ["src/tests.rs", "src/latest.py", "pkg/tests/__init__.py", "src/test.ts", "src/contest.js", "testing/a.rs"]
        {
            assert!(!is_test_path(t), "{t}");
        }
        assert!(is_build_file("crates/a/Cargo.toml") && is_build_file(".github/workflows/ci.yml"));
        assert!(!is_build_file("src/lib.rs"));
    }
}
