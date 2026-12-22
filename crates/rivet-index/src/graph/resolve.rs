//! Import resolution: turns an import as written into files of the same
//! commit, a package outside the repository, or "unresolved".
//!
//! Rules are per language and deliberately conservative: an import that
//! cannot be tied to a file is reported, never guessed.

use super::{ChangeGraph, Resolution, join, parent, parents};
use crate::extract::Import;
use crate::lang::Language;
use crate::manifest::{Manifest, ManifestKind};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Bytes of Python module names kept. A file gets one for each project
/// directory above it, so nested projects multiply them.
const MAX_PY_NAME_BYTES: usize = 8 * 1024 * 1024;

/// Where a Rust file sits in its crate's module tree.
#[derive(Debug, Clone)]
struct RustCtx {
    /// Directory module paths are relative to.
    base: String,
    /// Module path below `base`, `a/b`; empty for a crate root.
    path: String,
    /// The crate root `crate::` refers to, when known.
    root: Option<usize>,
    /// Directory where this file's `mod x;` children live.
    children: String,
}

pub(super) struct Resolver<'g> {
    g: &'g ChangeGraph,
    rust: HashMap<usize, RustCtx>,
    /// [`module_key`] to file.
    rust_modules: HashMap<String, usize>,
    /// Library crate name (with `-` as `_`) to (src dir, lib.rs).
    crates: HashMap<String, (String, usize)>,
    py_modules: HashMap<String, usize>,
    py_top: HashSet<String>,
    npm: HashMap<String, String>,
    /// True when [`MAX_PY_NAME_BYTES`] left names out.
    pub(super) names_cut: bool,
}

fn module_key(base: &str, path: &str) -> String {
    format!("{base}\0{path}")
}

impl<'g> Resolver<'g> {
    pub(super) fn new(g: &'g ChangeGraph, manifests: &BTreeMap<String, Manifest>) -> Self {
        let mut r = Resolver {
            g,
            rust: HashMap::new(),
            rust_modules: HashMap::new(),
            crates: HashMap::new(),
            py_modules: HashMap::new(),
            py_top: HashSet::new(),
            npm: HashMap::new(),
            names_cut: false,
        };
        let cargo_dirs: HashSet<&str> =
            manifests.iter().filter(|(_, m)| m.kind == ManifestKind::Cargo).map(|(p, _)| parent(p)).collect();
        let mut py_roots: HashSet<String> = HashSet::from([String::new(), "src".into()]);
        let mut py_name_bytes = 0;
        for (path, m) in manifests {
            let dir = parent(path);
            match m.kind {
                ManifestKind::Cargo => {
                    if let Some(name) = &m.name {
                        let src = prefixed(dir, "src");
                        if let Some(lib) = g.file(&format!("{src}/lib.rs")) {
                            r.crates.insert(name.replace('-', "_"), (src, lib));
                        }
                    }
                }
                ManifestKind::Npm => {
                    if let Some(name) = &m.name {
                        r.npm.insert(name.clone(), dir.to_string());
                    }
                }
                ManifestKind::Python => {
                    if !dir.is_empty() {
                        py_roots.insert(dir.to_string());
                        py_roots.insert(prefixed(dir, "src"));
                    }
                }
            }
        }
        for (i, f) in g.files.iter().enumerate() {
            match f.language {
                Some(Language::Rust) => {
                    let crate_dir = parents(&f.path).find(|d| cargo_dirs.contains(d));
                    let ctx = rust_ctx(g, &f.path, crate_dir);
                    r.rust_modules.entry(module_key(&ctx.base, &ctx.path)).or_insert(i);
                    r.rust.insert(i, ctx);
                }
                Some(Language::Python) => {
                    for root in parents(&f.path).filter(|d| py_roots.contains(*d)) {
                        let rel = if root.is_empty() { f.path.as_str() } else { &f.path[root.len() + 1..] };
                        let Some(name) = py_module_name(rel) else { continue };
                        py_name_bytes += name.len();
                        if py_name_bytes > MAX_PY_NAME_BYTES {
                            r.names_cut = true;
                            break;
                        }
                        if let Some(top) = name.split('.').next() {
                            r.py_top.insert(top.to_string());
                        }
                        r.py_modules.entry(name).or_insert(i);
                    }
                }
                _ => {}
            }
        }
        r
    }

    pub(super) fn resolve(&self, file: usize, lang: Language, imp: &Import) -> Resolution {
        match lang {
            Language::Rust => self.rust(file, imp),
            Language::Python => self.python(file, imp),
            Language::JavaScript | Language::TypeScript => self.js(file, imp),
        }
    }

    fn rust(&self, file: usize, imp: &Import) -> Resolution {
        let path = &self.g.files[file].path;
        if imp.kind == crate::extract::ImportKind::ModDecl {
            let dir = match self.rust.get(&file) {
                Some(ctx) => ctx.children.clone(),
                None => rust_child_dir(path),
            };
            let rel = imp.spec.replace("::", "/");
            let found: Vec<usize> = [format!("{rel}.rs"), format!("{rel}/mod.rs")]
                .iter()
                .filter_map(|c| self.g.file(&prefixed(&dir, c)))
                .take(1)
                .collect();
            return if found.is_empty() { Resolution::Unresolved } else { Resolution::Files(found) };
        }
        let Some(ctx) = self.rust.get(&file) else { return Resolution::Unresolved };
        let mut segs: Vec<&str> = imp.spec.split("::").filter(|s| !s.is_empty() && *s != "*").collect();
        if segs.last() == Some(&"self") {
            segs.pop();
        }
        let Some(&first) = segs.first() else { return Resolution::Ignore };
        // (base dir, module path, root file for the empty path, remaining segments)
        let (base, mut module, root, rest): (&str, String, Option<usize>, &[&str]) = match first {
            "crate" => (&ctx.base, String::new(), ctx.root, &segs[1..]),
            "self" | "super" => {
                let mut m = ctx.path.clone();
                let mut i = 0;
                while segs.get(i) == Some(&"super") || (i == 0 && segs[0] == "self") {
                    if segs[i] == "super" {
                        if m.is_empty() {
                            // Above the crate root: written inside an inline
                            // module Rivet does not track, so it stays local.
                            return Resolution::Ignore;
                        }
                        m.truncate(parent(&m).len());
                    }
                    i += 1;
                }
                (&ctx.base, m, ctx.root, &segs[i..])
            }
            "std" | "core" | "alloc" | "proc_macro" | "test" => return Resolution::Ignore,
            name => {
                let child = prefixed(&ctx.path, name);
                let inline_mod = self.g.files[file].symbols().iter().any(|s| s.kind == "mod" && s.name == name);
                if inline_mod || self.rust_modules.contains_key(&module_key(&ctx.base, &child)) {
                    (&ctx.base, ctx.path.clone(), ctx.root, &segs[..])
                } else if let Some((src, lib)) = self.crates.get(name) {
                    (src.as_str(), String::new(), Some(*lib), &segs[1..])
                } else if imp.kind == crate::extract::ImportKind::PathRef {
                    return Resolution::Ignore;
                } else {
                    return Resolution::External(name.to_string());
                }
            }
        };
        let start = if module.is_empty() { root } else { self.rust_modules.get(&module_key(base, &module)).copied() };
        let mut best = start;
        // Longest prefix that is a module file. Intermediate segments may be
        // inline modules with no file of their own, so a gap does not stop
        // the walk.
        for seg in rest {
            module = prefixed(&module, seg);
            if let Some(&f) = self.rust_modules.get(&module_key(base, &module)) {
                best = Some(f);
            }
        }
        match best {
            Some(f) => Resolution::Files(vec![f]),
            None => Resolution::Unresolved,
        }
    }

    fn python(&self, file: usize, imp: &Import) -> Resolution {
        let path = &self.g.files[file].path;
        let dots = imp.spec.chars().take_while(|c| *c == '.').count();
        if dots > 0 {
            let mut dir = parent(path).to_string();
            for _ in 1..dots {
                if dir.is_empty() {
                    return Resolution::Unresolved;
                }
                dir = parent(&dir).to_string();
            }
            let found = self.py_in(&dir, &imp.spec[dots..], &imp.names);
            return if found.is_empty() { Resolution::Unresolved } else { Resolution::Files(found) };
        }
        // Python looks in the folder of the script it was started with, so
        // `tools/a.py` finds `tools/b.py` with `import b`. Which script that
        // was isn't written down: `clients/conn.py`, imported by a script at
        // the root, reads the root's `utils`, not `clients/utils.py`. So a
        // neighbour and a root module both count. A folder with an
        // `__init__.py` is a package: its files are imported, not run, and
        // there `import json` means the standard library even beside a
        // `json.py`.
        let dir = parent(path);
        let beside = if self.py_file_init(dir).is_none() { self.py_in(dir, &imp.spec, &imp.names) } else { Vec::new() };
        let top = imp.spec.split('.').next().unwrap_or_default();
        if beside.is_empty() && !self.py_top.contains(top) {
            return Resolution::External(top.to_string());
        }
        let mut found = Vec::new();
        for n in &imp.names {
            if let Some(&f) = self.py_modules.get(&format!("{}.{n}", imp.spec)) {
                found.push(f);
            }
        }
        if found.len() < imp.names.len() || imp.names.is_empty() {
            let mut name = imp.spec.as_str();
            loop {
                if let Some(&f) = self.py_modules.get(name) {
                    found.push(f);
                    break;
                }
                match name.rsplit_once('.') {
                    Some((head, _)) => name = head,
                    None => break,
                }
            }
        }
        found.extend(beside);
        if found.is_empty() { Resolution::Unresolved } else { Resolution::Files(dedup(found)) }
    }

    /// The files `from spec import names` (or `import spec`) reads, with
    /// `spec` a dotted path below `dir`.
    fn py_in(&self, dir: &str, spec: &str, names: &[String]) -> Vec<usize> {
        let rest = spec.replace('.', "/");
        let module_dir = prefixed(dir, &rest);
        let mut found: Vec<usize> = names.iter().filter_map(|n| self.py_file(&prefixed(&module_dir, n))).collect();
        if found.len() < names.len() || names.is_empty() {
            let module = if rest.is_empty() { self.py_file_init(dir) } else { self.py_file(&module_dir) };
            found.extend(module);
        }
        dedup(found)
    }

    fn py_file(&self, base: &str) -> Option<usize> {
        self.g
            .file(&format!("{base}.py"))
            .or_else(|| self.g.file(&format!("{base}.pyi")))
            .or_else(|| self.py_file_init(base))
    }

    fn py_file_init(&self, dir: &str) -> Option<usize> {
        self.g.file(&prefixed(dir, "__init__.py"))
    }

    fn js(&self, file: usize, imp: &Import) -> Resolution {
        // `#x` is a package.json `imports` entry and `@/x`, `~/x` are
        // bundler or tsconfig aliases. None is an npm package, and Rivet
        // doesn't read the config that maps them, so they are unresolved.
        let s = imp.spec.as_str();
        if s.starts_with('#') || s.starts_with("@/") || s == "@" || s.starts_with("~/") || s == "~" {
            return Resolution::Unresolved;
        }
        // Bundler queries (`./a.css?inline`, `./w.js?worker`) name the same file.
        let spec = imp.spec.split(['?', '#']).next().unwrap_or_default();
        if spec.starts_with("./") || spec.starts_with("../") || spec == "." || spec == ".." {
            let Some(target) = join(parent(&self.g.files[file].path), spec) else { return Resolution::Unresolved };
            return match self.js_file(&target) {
                Some(f) => Resolution::Files(vec![f]),
                None => Resolution::Unresolved,
            };
        }
        if spec.starts_with('/') || spec.contains("://") {
            return Resolution::Unresolved;
        }
        // Node built-ins (`node:fs`) are neither files nor packages to track.
        if spec.starts_with("node:") || spec.is_empty() {
            return Resolution::Ignore;
        }
        let mut parts = spec.splitn(3, '/');
        let first = parts.next().unwrap_or_default();
        let (pkg, sub) = if first.starts_with('@') {
            let name = parts.next().unwrap_or_default();
            (format!("{first}/{name}"), parts.next().unwrap_or_default().to_string())
        } else {
            let rest: Vec<&str> = parts.collect();
            (first.to_string(), rest.join("/"))
        };
        let Some(dir) = self.npm.get(&pkg) else { return Resolution::External(pkg) };
        let candidates: Vec<String> = if sub.is_empty() {
            ["src/index", "index", "src/main", "main", "lib/index"].iter().map(|c| prefixed(dir, c)).collect()
        } else {
            vec![prefixed(dir, &sub), prefixed(dir, &format!("src/{sub}"))]
        };
        match candidates.iter().find_map(|c| self.js_file(c)) {
            Some(f) => Resolution::Files(vec![f]),
            None => Resolution::Unresolved,
        }
    }

    fn js_file(&self, base: &str) -> Option<usize> {
        const EXTS: [&str; 8] = ["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"];
        // An exact path wins, whatever the file is: styles, JSON and assets
        // imported by code are dependencies too.
        if let Some(f) = self.g.file(base) {
            return Some(f);
        }
        // TypeScript ESM imports name the emitted `.js` file.
        let stem = [".js", ".jsx", ".mjs", ".cjs"].iter().find_map(|e| base.strip_suffix(e)).unwrap_or(base);
        EXTS.iter()
            .find_map(|e| self.g.file(&format!("{stem}.{e}")))
            .or_else(|| EXTS.iter().find_map(|e| self.g.file(&prefixed(base, &format!("index.{e}")))))
    }
}

fn prefixed(dir: &str, rest: &str) -> String {
    match (dir.is_empty(), rest.is_empty()) {
        (true, _) => rest.to_string(),
        (_, true) => dir.to_string(),
        _ => format!("{dir}/{rest}"),
    }
}

fn dedup(mut v: Vec<usize>) -> Vec<usize> {
    let mut seen = HashSet::new();
    v.retain(|x| seen.insert(*x));
    v
}

fn py_module_name(rel: &str) -> Option<String> {
    let stem = rel.strip_suffix(".py").or_else(|| rel.strip_suffix(".pyi"))?;
    let mut parts: Vec<&str> = stem.split('/').collect();
    if parts.last() == Some(&"__init__") {
        parts.pop();
    }
    let valid = |p: &&str| !p.is_empty() && p.chars().all(|c| c.is_alphanumeric() || c == '_');
    (!parts.is_empty() && parts.iter().all(valid)).then(|| parts.join("."))
}

/// Directory holding the children of a Rust file's module.
fn rust_child_dir(path: &str) -> String {
    let dir = parent(path);
    let file = path.rsplit('/').next().unwrap_or(path);
    let is_root_like = matches!(file, "mod.rs" | "lib.rs" | "main.rs" | "build.rs")
        || dir.ends_with("/tests")
        || dir == "tests"
        || dir.ends_with("/examples")
        || dir == "examples"
        || dir.ends_with("/benches")
        || dir == "benches"
        || dir.ends_with("src/bin")
        || dir == "src/bin";
    if is_root_like { dir.to_string() } else { prefixed(dir, file.trim_end_matches(".rs")) }
}

fn module_path(sub: &str) -> String {
    let path = sub.trim_end_matches(".rs");
    if path == "mod" { String::new() } else { path.strip_suffix("/mod").unwrap_or(path).to_string() }
}

fn rust_ctx(g: &ChangeGraph, path: &str, crate_dir: Option<&str>) -> RustCtx {
    let me = g.file(path);
    let dir = parent(path).to_string();
    let file = path.rsplit('/').next().unwrap_or(path);
    // A crate root's or a `mod.rs`'s children sit beside it; any other
    // module file's children sit in a directory named after it.
    let in_dir = || dir.clone();
    let below = || prefixed(&dir, file.trim_end_matches(".rs"));
    let module = |base: String, path: String, root: Option<usize>| {
        let children = if file == "mod.rs" || path.is_empty() { in_dir() } else { below() };
        RustCtx { base, path, root, children }
    };
    // Outside a known crate the file's role is a guess.
    let lone = || RustCtx { base: dir.clone(), path: String::new(), root: me, children: rust_child_dir(path) };
    let Some(cd) = crate_dir else { return lone() };
    let rel = if cd.is_empty() { path } else { &path[cd.len() + 1..] };
    if rel == "build.rs" {
        return module(dir.clone(), String::new(), me);
    }
    if let Some(sub) = rel.strip_prefix("src/bin/") {
        return match sub.split_once('/') {
            None => module(dir.clone(), String::new(), me),
            Some((bin, inner)) => {
                let base = prefixed(cd, &format!("src/bin/{bin}"));
                let root = g.file(&format!("{base}/main.rs"));
                if inner == "main.rs" {
                    module(base, String::new(), root)
                } else {
                    module(base, module_path(inner), root)
                }
            }
        };
    }
    if let Some(sub) = rel.strip_prefix("src/") {
        let base = prefixed(cd, "src");
        let root = g.file(&format!("{base}/lib.rs")).or_else(|| g.file(&format!("{base}/main.rs")));
        if sub == "lib.rs" || sub == "main.rs" {
            return module(base, String::new(), me);
        }
        return module(base, module_path(sub), root);
    }
    for d in ["tests", "examples", "benches"] {
        if let Some(sub) = rel.strip_prefix(&format!("{d}/")) {
            let base = prefixed(cd, d);
            return match sub.split_once('/') {
                // `tests/a.rs`: a crate of its own.
                None => module(base, String::new(), me),
                // `tests/e2e/main.rs` and the module files it declares.
                Some((dir, "main.rs")) => module(format!("{base}/{dir}"), String::new(), me),
                Some((dir, inner)) if g.file(&format!("{base}/{dir}/main.rs")).is_some() => {
                    let base = format!("{base}/{dir}");
                    let root = g.file(&format!("{base}/main.rs"));
                    module(base, module_path(inner), root)
                }
                // `tests/common/mod.rs`: shared by several test crates, so
                // `crate::` there has no single meaning.
                Some(_) => module(base, module_path(sub), None),
            };
        }
    }
    lone()
}
