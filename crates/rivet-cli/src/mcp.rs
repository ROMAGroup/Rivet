//! Agent-Aware Integration: Rivet's findings as MCP tools, over stdio.
//!
//! `rivet mcp --db FILE` speaks JSON-RPC 2.0, one message per line, as MCP
//! servers on stdio do. Tools read the database the worker fills; only
//! `report_work_result` writes, and only to Rivet's own `work_results`.

use crate::worker::ci_for;
use rivet_core::passport::ChangePassport;
use rivet_core::{CiConclusion, RepoKey};
use rivet_store::{OUTCOMES, Store, WorkResult};
use serde_json::{Value, json};
use std::io::{BufRead, Write};

/// MCP revision this server implements.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// Longest accepted `summary`, in characters.
const MAX_SUMMARY: usize = 4000;
/// Longest accepted `agent`, in characters.
const MAX_AGENT: usize = 100;

fn tools() -> Value {
    let change = json!({
        "type": "object",
        "properties": {
            "repo": { "type": "string", "description": "Repository, as github:OWNER/NAME" },
            "number": { "type": "integer", "minimum": 1, "description": "Pull request number" }
        },
        "required": ["repo", "number"]
    });
    json!([
        {
            "name": "get_change_context",
            "description": "The latest Change Passport of a pull request: changed files and symbols, downstream consumers, related and colliding open changes, CI results, what Rivet could not determine, and what agents reported doing on it.",
            "inputSchema": change
        },
        {
            "name": "get_validation_plan",
            "description": "What to run before merging a pull request: tests that reach the change, CI checks that failed on earlier changes to the same modules, and how CI ended on its head.",
            "inputSchema": change
        },
        {
            "name": "explain_finding",
            "description": "What a passport field or unknown code means and what to do about it, for example `ci-pending` or `downstream_consumers`.",
            "inputSchema": {
                "type": "object",
                "properties": { "code": { "type": "string" } },
                "required": ["code"]
            }
        },
        {
            "name": "report_work_result",
            "description": "Record what you did on a pull request, so later agents and people see it. Stored in Rivet only; nothing is posted to GitHub.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "number": { "type": "integer", "minimum": 1 },
                    "agent": { "type": "string", "description": "Who you are, for example the model and task" },
                    "outcome": { "type": "string", "enum": ["success", "failure", "partial"] },
                    "summary": { "type": "string", "description": "What you did or found, in plain words" }
                },
                "required": ["repo", "number", "agent", "outcome", "summary"]
            }
        }
    ])
}

/// Explanations for `explain_finding`.
const EXPLANATIONS: &[(&str, &str)] = &[
    ("changed_files", "Paths the change adds, modifies, deletes or renames, from the Git diff. Certain."),
    (
        "changed_symbols",
        "Functions, types and other symbols the change adds, removes or edits inside, found lexically in Rust, Python, JavaScript and TypeScript.",
    ),
    (
        "downstream_consumers",
        "Files that import a changed file, directly or through others. Distance 1 is high confidence, 2 medium, further low. Read them before merging: they may break.",
    ),
    (
        "required_validation",
        "Tests that reach the change through imports, plus the full suite when a build file changes. Run them.",
    ),
    ("completed_validation", "Finished CI checks on the head commit, failures first."),
    (
        "ci_risk",
        "CI checks that failed on earlier changes to the same modules. History, not proof: watch them, and run them first.",
    ),
    (
        "ci_failures",
        "Each failed CI check with its likely cause: flaky, already failing on the base, or likely this change. Fix the ones this change likely caused; report the others.",
    ),
    (
        "collisions",
        "Open pull requests that may clash in meaning without sharing a file: one changes a symbol the other's files import. Coordinate with that change before merging.",
    ),
    ("related_changes", "Open pull requests that change the same files or modules. Expect merge conflicts."),
    (
        "affected_modules",
        "Modules (crates, packages) the change touches directly, and those that depend on them. Their owners and tests are in scope.",
    ),
    (
        "constraints",
        "Ownership, protected paths and policy rules that apply. Empty until Rivet reads them; see `constraints-not-modelled`.",
    ),
    (
        "ci-none",
        "No CI result was reported for this commit yet. Wait for CI, or check that CI runs on this repository.",
    ),
    ("ci-pending", "Some CI checks had not finished. Wait for them before relying on the passport's CI fields."),
    ("ci-not-ingested", "The passport was computed locally, where CI is not read."),
    ("ci-list-truncated", "More CI results were reported than the passport lists."),
    ("constraints-not-modelled", "Ownership, protected paths and policy rules are not read yet. Check them yourself."),
    (
        "impact-depth-limit",
        "Dependents further than the depth limit were not followed. Look wider by hand for broad changes.",
    ),
    ("unresolved-import", "An import Rivet could not link to a file. Dependents through it may be missing."),
    ("unanalysed-files", "Files in languages Rivet does not analyse changed. Their impact is not shown."),
    (
        "file-not-analysed",
        "A changed file was too large or unreadable to analyse. Check its callers and tests by hand.",
    ),
    (
        "graph-incomplete",
        "Part of the repository was not read, for size. Dependents through that part are missing, so don't read an empty list as no impact.",
    ),
    (
        "not-fetched",
        "The change is too large to fetch, so nothing in it was analysed. Review it by hand, or split it; empty lists don't mean no impact.",
    ),
    (
        "took-too-long",
        "Rivet stopped before it had read the change, after two tries, so nothing in it was analysed. Review it by hand, or split it; empty lists don't mean no impact.",
    ),
    ("no-test-found", "No test reaches the changed code. Consider adding one."),
    (
        "coverage-not-checked",
        "The change has so many files that not all were checked for a test that reaches them. For those in the evidence, look for tests by hand; `no-test-found` says nothing about them.",
    ),
    ("list-truncated", "A list was cut to its size limit; the totals say how many there were."),
    (
        "analysis-limit",
        "Some constructs in changed files (dynamic imports, macros, reflection) cannot be followed statically. Check their callers by hand.",
    ),
    (
        "work_results",
        "What agents reported doing on the pull request through `report_work_result`, oldest first. Their own words, not checked by Rivet.",
    ),
];

/// Handles one JSON-RPC message. Returns the response line, or `None` for
/// a notification.
pub fn handle(store: &Store, line: &str) -> Option<String> {
    let msg: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return Some(error(Value::Null, -32700, &format!("parse error: {e}"))),
    };
    // MCP 2025-06-18 has no batches; answer rather than leave a client waiting.
    if msg.is_array() {
        return Some(error(Value::Null, -32600, "batches are not supported; send one message per line"));
    }
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or_default();
    let id = id?; // notifications get no answer
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "rivet", "version": env!("CARGO_PKG_VERSION") }
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "tools/call" => {
            let params = msg.get("params").cloned().unwrap_or_default();
            let name = params.get("name").and_then(Value::as_str).unwrap_or_default();
            let args = params.get("arguments").cloned().unwrap_or_default();
            // An unknown tool is a protocol error (-32602); a tool that
            // fails on its input answers with `isError`.
            if !tools().as_array().is_some_and(|t| t.iter().any(|t| t["name"] == name)) {
                Err((-32602, format!("unknown tool {name:?}")))
            } else {
                Ok(match call(store, name, &args) {
                    Ok(text) => json!({ "content": [{ "type": "text", "text": text }], "isError": false }),
                    Err(e) => json!({ "content": [{ "type": "text", "text": e }], "isError": true }),
                })
            }
        }
        other => Err((-32601, format!("method {other:?} not found"))),
    };
    Some(match result {
        Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }).to_string(),
        Err((code, m)) => error(id, code, &m),
    })
}

fn error(id: Value, code: i64, message: &str) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }).to_string()
}

fn change_args(store: &Store, args: &Value) -> Result<(RepoKey, u64), String> {
    let repo = args.get("repo").and_then(Value::as_str).ok_or("`repo` is required, as github:OWNER/NAME")?;
    let repo = RepoKey::parse(repo).map_err(|e| format!("`repo`: {e}"))?;
    // GitHub names ignore case: use the spelling Rivet stored, if any.
    let repo = store.known_repo(&repo).map_err(|e| e.to_string())?.unwrap_or(repo);
    let number = args
        .get("number")
        .and_then(Value::as_u64)
        .filter(|n| (1..=i64::MAX as u64).contains(n))
        .ok_or("`number` must be a positive integer")?;
    Ok((repo, number))
}

/// The passport of a change request's current head. After a force push the
/// newest passport can be about another commit, so that one is never passed
/// off as the current one.
fn passport(store: &Store, repo: &RepoKey, number: u64) -> Result<ChangePassport, String> {
    let latest = store.latest_passport(repo, number).map_err(|e| e.to_string())?;
    if let (Some(cr), Some(latest)) = (store.change_request(repo, number).map_err(|e| e.to_string())?, &latest)
        && cr.head_sha != latest.head_sha
    {
        return store.passport(repo, number, &cr.head_sha).map_err(|e| e.to_string())?.ok_or_else(|| {
            format!(
                "{repo}#{number} is at {}, which Rivet has not analysed yet; its last passport is for {}. Try again in a minute",
                cr.head_sha, latest.head_sha
            )
        });
    }
    latest.ok_or_else(|| format!("Rivet has no passport for {repo}#{number}: it is not installed there, or the pull request was not analysed yet"))
}

fn call(store: &Store, name: &str, args: &Value) -> Result<String, String> {
    match name {
        "get_change_context" => {
            let (repo, number) = change_args(store, args)?;
            // The passport, plus what agents reported on the change, so a
            // result recorded with `report_work_result` reaches later agents.
            let mut v = serde_json::to_value(passport(store, &repo, number)?).map_err(|e| e.to_string())?;
            let work = store.work_results(&repo, number).map_err(|e| e.to_string())?;
            v["work_results"] = serde_json::to_value(work).map_err(|e| e.to_string())?;
            serde_json::to_string_pretty(&v).map_err(|e| e.to_string())
        }
        "get_validation_plan" => {
            let (repo, number) = change_args(store, args)?;
            let p = passport(store, &repo, number)?;
            let ci = ci_for(store, &repo, &p.head_sha).map_err(|e| e.to_string())?;
            let ci: Vec<Value> = ci
                .iter()
                .map(|r| json!({ "check": r.name, "conclusion": r.conclusion.map(CiConclusion::as_str).unwrap_or("running") }))
                .collect();
            let plan = json!({
                "repo": repo.to_string(),
                "number": number,
                "head_sha": p.head_sha,
                "run": p.required_validation,
                "watch": p.ci_risk,
                "ci_on_head": ci,
                "ci_failures": p.ci_failures,
                "unknowns": p.unknowns,
            });
            serde_json::to_string_pretty(&plan).map_err(|e| e.to_string())
        }
        "explain_finding" => {
            let code = args.get("code").and_then(Value::as_str).ok_or("`code` is required")?;
            EXPLANATIONS.iter().find(|(c, _)| *c == code).map(|(_, text)| text.to_string()).ok_or_else(|| {
                let known: Vec<&str> = EXPLANATIONS.iter().map(|(c, _)| *c).collect();
                format!("unknown code {code:?}; known: {}", known.join(", "))
            })
        }
        "report_work_result" => {
            let (repo, number) = change_args(store, args)?;
            // Only for pull requests Rivet has seen, so a typo in `repo` or
            // `number` is an error, not a result nobody will find.
            if store.change_request(&repo, number).map_err(|e| e.to_string())?.is_none() {
                return Err(format!("Rivet has not seen {repo}#{number}; check `repo` and `number`"));
            }
            let text = |k: &str, max: usize| -> Result<String, String> {
                let v = args.get(k).and_then(Value::as_str).ok_or(format!("`{k}` is required"))?;
                if v.trim().is_empty() {
                    return Err(format!("`{k}` is empty"));
                }
                Ok(v.chars().take(max).collect())
            };
            let outcome = text("outcome", 20)?;
            if !OUTCOMES.contains(&outcome.as_str()) {
                return Err(format!("`outcome` must be one of {}", OUTCOMES.join(", ")));
            }
            let w = WorkResult {
                repo: repo.clone(),
                number,
                agent: text("agent", MAX_AGENT)?,
                outcome,
                summary: text("summary", MAX_SUMMARY)?,
                reported_at_ms: rivet_store::now_ms(),
            };
            store.record_work_result(&w).map_err(|e| e.to_string())?;
            Ok(format!("recorded {} for {repo}#{number}", w.outcome))
        }
        other => Err(format!("unknown tool {other:?}")), // handle() answers -32602 first
    }
}

/// Serves MCP on `input`/`output` until `input` ends. A line that is not
/// UTF-8 gets a parse error, like any other bad line; it never ends the
/// server.
pub fn serve(store: &Store, mut input: impl BufRead, mut output: impl Write) -> std::io::Result<()> {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if input.read_until(b'\n', &mut buf)? == 0 {
            return Ok(());
        }
        let reply = match std::str::from_utf8(&buf) {
            Ok(line) if line.trim().is_empty() => continue,
            Ok(line) => handle(store, line),
            Err(_) => Some(error(Value::Null, -32700, "parse error: the line is not UTF-8")),
        };
        if let Some(reply) = reply {
            writeln!(output, "{reply}")?;
            output.flush()?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{EXPLANATIONS, serve};

    #[test]
    fn a_line_that_is_not_utf8_gets_an_error_and_the_server_carries_on() {
        // Review R35: one bad byte used to end the server.
        let store = rivet_store::Store::open_in_memory().unwrap();
        let input: &[u8] = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\xff\xfe\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n";
        let mut out = Vec::new();
        serve(&store, input, &mut out).unwrap();
        let lines: Vec<serde_json::Value> =
            String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(lines[1]["error"]["code"], -32700);
        assert_eq!(lines[2]["id"], 2, "still serving after the bad line");
    }

    #[test]
    fn a_change_with_too_many_files_to_check_is_explained_as_that() {
        let text = EXPLANATIONS.iter().find(|(code, _)| *code == "coverage-not-checked").unwrap().1;
        assert!(text.contains("many files") && !text.contains("does not read coverage"), "{text}");
    }

    #[test]
    fn every_unknown_code_rivet_writes_is_explained() {
        // An agent that meets a code `explain_finding` doesn't know gets an
        // error instead of advice. Scan the sources that write codes.
        let sources = [include_str!("../../rivet-passport/src/lib.rs")];
        let mut codes = Vec::new();
        for src in sources {
            for part in src.split("code: \"").skip(1) {
                let code = &part[..part.find('"').unwrap()];
                if code.len() > 1 {
                    codes.push(code.to_string());
                }
            }
        }
        assert!(codes.len() >= 10, "found {codes:?}");
        for c in &codes {
            assert!(EXPLANATIONS.iter().any(|(k, _)| k == c), "`{c}` has no explanation");
        }
    }

    #[test]
    fn every_passport_finding_field_is_explained() {
        // Identity fields and stats need no advice; every finding list does.
        let p = rivet_core::passport::ChangePassport {
            schema: String::new(),
            repo: rivet_core::RepoKey::parse("github:o/r").unwrap(),
            number: None,
            base_sha: String::new(),
            head_sha: String::new(),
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
            stats: Default::default(),
        };
        let v = serde_json::to_value(p).unwrap();
        let skip = ["schema", "repo", "number", "base_sha", "head_sha", "unknowns", "stats"];
        for k in v.as_object().unwrap().keys().filter(|k| !skip.contains(&k.as_str())) {
            assert!(EXPLANATIONS.iter().any(|(c, _)| c == k), "field `{k}` has no explanation");
        }
    }
}
