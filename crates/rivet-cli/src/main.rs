//! `rivet`: webhook server, event worker and local analysis.

use anyhow::{Context, Result, bail};
use rivet_cli::{flow, local, mcp, serve, worker};
use rivet_core::repo::RepoKey;
use rivet_github::app::{AppClient, AppConfig, webhook_secret_from_lookup};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

const USAGE: &str = "\
rivet: engineering intelligence for change requests

USAGE:
  rivet serve     --db FILE [--addr 127.0.0.1:8080] [--threads 8]
  rivet worker    --db FILE --data DIR [--once] [--no-publish] [--poll-ms 1000]
  rivet reconcile --db FILE --data DIR --repo github:OWNER/NAME [--no-publish]
  rivet status    --db FILE
  rivet requeue-dead --db FILE
  rivet index     --repo-dir DIR [--rev HEAD] [--db FILE]
  rivet passport  --repo-dir DIR --base REV [--head HEAD] [--db FILE] [--markdown]
  rivet flow      --db FILE --repo github:OWNER/NAME [--markdown]
  rivet mcp       --db FILE
  rivet version

GitHub settings come from the environment; see docs/rivetga-setup.md.
Log level: RIVET_LOG=error|warn|info|debug|trace (default info).
";

/// `--flag value` and bare `--switch` arguments.
struct Args {
    values: HashMap<String, String>,
    switches: Vec<String>,
}

impl Args {
    fn parse(raw: &[String], switches: &[&str]) -> Result<Args> {
        let (mut values, mut found) = (HashMap::new(), Vec::new());
        let mut it = raw.iter();
        while let Some(a) = it.next() {
            let Some(name) = a.strip_prefix("--") else { bail!("unexpected argument {a:?}\n\n{USAGE}") };
            if switches.contains(&name) {
                found.push(name.to_string());
            } else {
                let v = it.next().with_context(|| format!("--{name} needs a value"))?;
                if values.insert(name.to_string(), v.clone()).is_some() {
                    bail!("--{name} given twice");
                }
            }
        }
        Ok(Args { values, switches: found })
    }
    fn opt(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }
    fn req(&self, name: &str) -> Result<&str> {
        self.opt(name).with_context(|| format!("--{name} is required\n\n{USAGE}"))
    }
    fn path(&self, name: &str) -> Result<PathBuf> {
        self.req(name).map(PathBuf::from)
    }
    fn flag(&self, name: &str) -> bool {
        self.switches.iter().any(|s| s == name)
    }
    fn num<T: std::str::FromStr>(&self, name: &str, default: T) -> Result<T> {
        match self.opt(name) {
            None => Ok(default),
            Some(v) => v.parse().map_err(|_| anyhow::anyhow!("--{name} must be a number")),
        }
    }
}

fn init_logging() {
    let level = match std::env::var("RIVET_LOG").as_deref() {
        Ok("error") => tracing::Level::ERROR,
        Ok("warn") => tracing::Level::WARN,
        Ok("debug") => tracing::Level::DEBUG,
        Ok("trace") => tracing::Level::TRACE,
        _ => tracing::Level::INFO,
    };
    tracing_subscriber::fmt().with_max_level(level).with_writer(std::io::stderr).with_ansi(false).init();
}

fn github_forge(publish: bool) -> Result<worker::GithubForge> {
    let cfg = AppConfig::from_env()?;
    let git_base = std::env::var("RIVET_GITHUB_GIT_BASE").unwrap_or_else(|_| "https://github.com".into());
    if !git_base.starts_with("https://") {
        bail!("RIVET_GITHUB_GIT_BASE must use https");
    }
    Ok(worker::GithubForge {
        client: AppClient::new(cfg, true)?,
        git_base: git_base.trim_end_matches('/').to_string(),
        publish,
    })
}

fn main() -> Result<()> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let Some((cmd, rest)) = raw.split_first() else {
        print!("{USAGE}");
        return Ok(());
    };
    // `rivet <command> --help` prints the usage instead of reading `--help`
    // as an option that needs a value. A mistyped command still fails below.
    const COMMANDS: &[&str] =
        &["serve", "worker", "reconcile", "status", "requeue-dead", "index", "passport", "flow", "mcp", "version"];
    if COMMANDS.contains(&cmd.as_str()) && rest.iter().any(|a| a == "--help" || a == "-h") {
        print!("{USAGE}");
        return Ok(());
    }
    init_logging();
    match cmd.as_str() {
        "version" | "--version" => println!("rivet {}", env!("CARGO_PKG_VERSION")),
        "help" | "--help" | "-h" => print!("{USAGE}"),
        "serve" => {
            let a = Args::parse(rest, &[])?;
            let cfg = serve::ServeConfig { db: a.path("db")?, threads: a.num("threads", 8)? };
            let secret = webhook_secret_from_lookup(|k| std::env::var(k).ok())?;
            serve::run(
                &cfg,
                a.opt("addr").unwrap_or("127.0.0.1:8080"),
                secret,
                Arc::new(AtomicBool::new(false)),
                |_| {},
            )?;
        }
        "worker" => {
            let a = Args::parse(rest, &["once", "no-publish"])?;
            let mut store = rivet_store::Store::open(&a.path("db")?)?;
            let forge = github_forge(!a.flag("no-publish"))?;
            let cfg = worker::WorkerConfig::new(a.path("data")?);
            let poll = std::time::Duration::from_millis(a.num("poll-ms", 1000)?);
            loop {
                let n = worker::drain(&mut store, &forge, &cfg)?;
                if a.flag("once") {
                    println!("processed {n} event(s)");
                    break;
                }
                std::thread::sleep(poll);
            }
        }
        "reconcile" => {
            let a = Args::parse(rest, &["no-publish"])?;
            let store = rivet_store::Store::open(&a.path("db")?)?;
            let repo = RepoKey::parse(a.req("repo")?)?;
            let forge = github_forge(!a.flag("no-publish"))?;
            let cfg = worker::WorkerConfig::new(a.path("data")?);
            println!("{}", worker::reconcile(&store, &forge.client, &forge, &cfg, &repo)?);
        }
        "status" => {
            let a = Args::parse(rest, &[])?;
            let store = rivet_store::Store::open(&a.path("db")?)?;
            println!("{}", serde_json::to_string_pretty(&store.queue_counts()?)?);
        }
        "requeue-dead" => {
            let a = Args::parse(rest, &[])?;
            let store = rivet_store::Store::open(&a.path("db")?)?;
            println!("requeued {} event(s)", store.requeue_dead()?);
        }
        "index" => {
            let a = Args::parse(rest, &[])?;
            let db = a.opt("db").map(PathBuf::from);
            let summary = local::index(&a.path("repo-dir")?, a.opt("rev").unwrap_or("HEAD"), db.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        "passport" => {
            let a = Args::parse(rest, &["markdown"])?;
            let db = a.opt("db").map(PathBuf::from);
            let p =
                local::passport(&a.path("repo-dir")?, a.req("base")?, a.opt("head").unwrap_or("HEAD"), db.as_deref())?;
            if a.flag("markdown") {
                print!("{}", rivet_passport::render_markdown(&p));
            } else {
                println!("{}", serde_json::to_string_pretty(&p)?);
            }
        }
        "flow" => {
            let a = Args::parse(rest, &["markdown"])?;
            let store = rivet_store::Store::open(&a.path("db")?)?;
            let r = flow::report(&store, &RepoKey::parse(a.req("repo")?)?)?;
            if a.flag("markdown") {
                print!("{}", flow::render_markdown(&r));
            } else {
                println!("{}", serde_json::to_string_pretty(&r)?);
            }
        }
        "mcp" => {
            let a = Args::parse(rest, &[])?;
            // Reading an empty database answers nothing useful: a mistyped
            // path is an error, not a new database.
            let db = a.path("db")?;
            if !db.is_file() {
                bail!("no Rivet database at {}; point --db at the worker's database", db.display());
            }
            let store = rivet_store::Store::open(&db)?;
            mcp::serve(&store, std::io::stdin().lock(), std::io::stdout().lock())?;
        }
        other => bail!("unknown command {other:?}\n\n{USAGE}"),
    }
    Ok(())
}
