//! `rivet`: webhook server, event worker and local analysis.

use anyhow::{Context, Result, bail};
use rivet_cli::{flow, intake, local, mcp, ready, serve, worker};
use rivet_core::repo::RepoKey;
use rivet_github::app::{AppClient, AppConfig, previous_webhook_secret_from_lookup, webhook_secret_from_lookup};
use rivet_github::webhook::WebhookSecrets;
use rivet_index::disk::DiskLimits;
use rivet_store::Store;
use std::collections::HashMap;
use std::fs::TryLockError;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const USAGE: &str = "\
rivet: engineering intelligence for change requests

USAGE:
  rivet serve     --db FILE [--addr 127.0.0.1:8080] [--threads 8]
  rivet worker    --db FILE --data DIR [--once] [--no-publish] [--poll-ms 1000]
  rivet reconcile --db FILE --data DIR --repo github:OWNER/NAME [--no-publish]
  rivet make-room --data DIR
  rivet status    --db FILE
  rivet requeue-dead --db FILE
  rivet verify-db --db FILE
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

/// How long the worker has to finish its event once told to stop, in
/// seconds. Git gets 5 of them; Fly kills the Machine after 30.
fn stop_grace(setting: Option<String>) -> Result<Duration> {
    let Some(text) = setting else { return Ok(Duration::from_secs(20)) };
    let seconds = text.trim().parse().ok().filter(|s| (1..=3600).contains(s));
    Ok(Duration::from_secs(seconds.context("RIVET_STOP_SECONDS must be a whole number from 1 to 3600")?))
}

/// Runs `then`, on a thread of its own, when the process is told to stop.
fn on_stop_signal(then: impl FnOnce() + Send + 'static) -> Result<()> {
    use signal_hook::consts::{SIGINT, SIGTERM};
    let mut signals = signal_hook::iterator::Signals::new([SIGTERM, SIGINT]).context("cannot listen for signals")?;
    std::thread::spawn(move || {
        if let Some(signal) = signals.forever().next() {
            tracing::info!(signal, "stopping");
            then();
        }
    });
    Ok(())
}

/// Makes this the only worker on the database until the result is dropped,
/// and takes back what the one before it did not finish. An error only when
/// another one runs: anything else that goes wrong here costs no more than
/// waiting for the leases to run out.
fn only_worker(db: &Path, store: &mut Store, cfg: &worker::WorkerConfig) -> Result<Option<std::fs::File>> {
    let mut path = db.as_os_str().to_owned();
    path.push(".worker.lock");
    let locked = std::fs::File::options().create(true).append(true).open(&path).map(|f| (f.try_lock(), f));
    let lock = match locked {
        Ok((Ok(()), file)) => file,
        Ok((Err(TryLockError::WouldBlock), _)) => bail!("another rivet worker is running on this database"),
        Ok((Err(TryLockError::Error(e)), _)) | Err(e) => {
            tracing::warn!(error = %e, "cannot tell whether this is the only worker");
            return Ok(None);
        }
    };
    match store.take_back_leases(rivet_store::now_ms(), cfg.retry) {
        Ok(0) => {}
        Ok(events) => tracing::warn!(events, "took back what the last worker did not finish"),
        Err(e) => tracing::warn!(error = %e, "could not take back what the last worker did not finish"),
    }
    Ok(Some(lock))
}

/// Whether Fly's proxy says who a client is. Anything but a clear answer is
/// an error: a wrong yes lets clients choose their own address.
fn behind_fly(setting: Option<String>) -> Result<bool> {
    match setting.as_deref().map(str::trim) {
        None | Some("" | "false") => Ok(false),
        Some("true") => Ok(true),
        Some(other) => bail!("RIVET_BEHIND_FLY must be true or false, not {other:?}"),
    }
}

/// Worker settings from `--data` and the environment.
fn worker_config(a: &Args) -> Result<worker::WorkerConfig> {
    let mut cfg = worker::WorkerConfig::new(a.path("data")?);
    cfg.disk = DiskLimits::from_lookup(|k| std::env::var(k).ok()).map_err(anyhow::Error::msg)?;
    Ok(cfg)
}

fn main() -> Result<()> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let Some((cmd, rest)) = raw.split_first() else {
        print!("{USAGE}");
        return Ok(());
    };
    // `rivet <command> --help` prints the usage instead of reading `--help`
    // as an option that needs a value. A mistyped command still fails below.
    const COMMANDS: &[&str] = &[
        "serve",
        "worker",
        "reconcile",
        "make-room",
        "status",
        "requeue-dead",
        "verify-db",
        "index",
        "passport",
        "flow",
        "mcp",
        "version",
    ];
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
            let get = |k: &str| std::env::var(k).ok();
            let secrets = WebhookSecrets {
                current: webhook_secret_from_lookup(get)?,
                previous: previous_webhook_secret_from_lookup(get)?,
            };
            if secrets.previous.is_some() {
                tracing::warn!("the previous webhook secret is accepted too; unset it once GitHub uses the new one");
            }
            let stop = Arc::new(AtomicBool::new(false));
            let told = stop.clone();
            on_stop_signal(move || told.store(true, Ordering::Relaxed))?;
            serve::run_with(
                &cfg,
                intake::IntakeLimits {
                    behind_fly: behind_fly(std::env::var("RIVET_BEHIND_FLY").ok())?,
                    ..Default::default()
                },
                a.opt("addr").unwrap_or("127.0.0.1:8080"),
                secrets,
                stop,
                |_| {},
            )?;
        }
        "worker" => {
            let a = Args::parse(rest, &["once", "no-publish"])?;
            let db = a.path("db")?;
            let mut store = Store::open(&db)?;
            let forge = github_forge(!a.flag("no-publish"))?;
            let mut cfg = worker_config(&a)?;
            cfg.beat = Some(ready::beat_file(&db));
            let _only = only_worker(&db, &mut store, &cfg)?;
            let (shift, path) = (cfg.shift.clone(), db.clone());
            let grace = stop_grace(std::env::var("RIVET_STOP_SECONDS").ok())?;
            on_stop_signal(move || {
                worker::stop_within(&shift, &path, grace);
                std::process::exit(0);
            })?;
            let poll = std::time::Duration::from_millis(a.num("poll-ms", 1000)?);
            if a.flag("once") {
                println!("processed {} event(s)", worker::drain(&mut store, &forge, &cfg)?);
            } else {
                match worker::plan_catch_up(&store, &cfg) {
                    Ok(repositories) => tracing::info!(repositories, "looks for missed changes soon"),
                    Err(e) => tracing::warn!(error = %e, "could not plan to look for missed changes"),
                }
                worker::work(&mut store, &forge, &cfg, poll)?;
            }
        }
        "reconcile" => {
            let a = Args::parse(rest, &["no-publish"])?;
            let store = Store::open(&a.path("db")?)?;
            let repo = RepoKey::parse(a.req("repo")?)?;
            let forge = github_forge(!a.flag("no-publish"))?;
            let cfg = worker_config(&a)?;
            println!("{}", worker::reconcile(&store, &forge.client, &forge, &cfg, &repo)?);
        }
        // SQLite can't even open its files on a full volume, so this runs
        // before the services do.
        "make-room" => {
            println!("removed {} mirror(s)", worker_config(&Args::parse(rest, &[])?)?.mirrors().free_reserve())
        }
        "status" => {
            let a = Args::parse(rest, &[])?;
            let db = a.path("db")?;
            println!("{}", serde_json::to_string_pretty(&ready::status(&Store::open(&db)?, &db)?)?);
        }
        "requeue-dead" => {
            let a = Args::parse(rest, &[])?;
            let store = Store::open(&a.path("db")?)?;
            println!("requeued {} event(s)", store.requeue_dead()?);
        }
        // For a copy that was restored. Nothing is printed of what is in it.
        "verify-db" => {
            let a = Args::parse(rest, &[])?;
            let found = rivet_store::verify(&a.path("db")?)?;
            println!("{}", serde_json::to_string_pretty(&found)?);
            if !found.problems.is_empty() {
                bail!("the database is damaged");
            }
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
            let store = Store::open(&a.path("db")?)?;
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
            let store = Store::open(&db)?;
            mcp::serve(&store, std::io::stdin().lock(), std::io::stdout().lock())?;
        }
        other => bail!("unknown command {other:?}\n\n{USAGE}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{behind_fly, stop_grace};
    use std::time::Duration;

    #[test]
    fn the_time_to_stop_is_a_number_of_seconds() {
        let set = |v: &str| stop_grace(Some(v.to_string()));
        assert_eq!(stop_grace(None).unwrap(), Duration::from_secs(20));
        assert_eq!(set(" 3 ").unwrap(), Duration::from_secs(3));
        for bad in ["", "0", "-1", "1.5", "3601", "soon"] {
            assert!(set(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn only_a_clear_yes_trusts_flys_header() {
        let set = |v: &str| behind_fly(Some(v.to_string()));
        assert!(set("true").unwrap() && set(" true ").unwrap());
        assert!(!behind_fly(None).unwrap() && !set("").unwrap() && !set("false").unwrap());
        for bad in ["1", "yes", "TRUE", "no"] {
            assert!(set(bad).is_err(), "{bad}");
        }
    }
}
