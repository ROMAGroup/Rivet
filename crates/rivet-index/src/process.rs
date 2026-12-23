//! Git processes that end: each has a deadline, and stopping one stops
//! everything it started.
//!
//! `git fetch` does its work in other processes (`git-remote-https`,
//! `git index-pack`). They share a process group of their own, so that none
//! is left behind, still writing to the mirror.

use std::process::{Child, Command, ExitStatus};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

/// How long Git may go on once Rivet was asked to stop.
pub const STOP_GRACE: Duration = Duration::from_secs(5);
/// Longest that any one Git process may run, whatever else limits it.
pub const LONGEST: Duration = Duration::from_secs(300);
/// How long a server may send next to nothing before a fetch gives up.
pub const STALLED: Duration = Duration::from_secs(60);

/// Asks a worker, and the Git process it waits for, to stop.
#[derive(Debug, Default)]
pub struct Stop {
    asked: Mutex<Option<Instant>>,
    changed: Condvar,
}

impl Stop {
    /// Asks. Asking again changes nothing.
    pub fn ask(&self) {
        self.asked.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(Instant::now);
        self.changed.notify_all();
    }

    /// When it was asked, if it was.
    pub fn asked(&self) -> Option<Instant> {
        *self.asked.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Waits this long, or until asked to stop. True when asked.
    pub fn wait(&self, time: Duration) -> bool {
        let asked = self.asked.lock().unwrap_or_else(|p| p.into_inner());
        let asked = self.changed.wait_timeout_while(asked, time, |a| a.is_none()).unwrap_or_else(|p| p.into_inner()).0;
        asked.is_some()
    }
}

/// Until when Git may run.
#[derive(Debug, Clone)]
pub struct Limits {
    /// A deadline for all processes together, and for what is done between
    /// them ([`Limits::is_over`]).
    pub until: Option<Instant>,
    /// Longest that each process may run.
    pub longest: Duration,
    /// How long a server may send next to nothing, in whole seconds.
    pub stalled: Duration,
    /// Ends it early.
    pub stop: Option<Arc<Stop>>,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { until: None, longest: LONGEST, stalled: STALLED, stop: None }
    }
}

/// Why a process was stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cut {
    /// It took too long.
    TimedOut,
    /// Rivet is stopping.
    Stopped,
}

impl Limits {
    /// Whether the time for all of it has passed.
    pub fn is_over(&self) -> bool {
        self.until.is_some_and(|until| Instant::now() >= until)
    }

    /// The reason to stop a process with this deadline now, if there is one.
    fn cut(&self, deadline: Instant, now: Instant) -> Option<Cut> {
        let asked = self.stop.as_ref().and_then(|s| s.asked());
        if asked.is_some_and(|at| now.saturating_duration_since(at) >= STOP_GRACE) {
            return Some(Cut::Stopped);
        }
        (now >= deadline).then_some(Cut::TimedOut)
    }
}

/// A running process that another thread stops when its time is over.
#[derive(Debug)]
pub(crate) struct Timed {
    child: Child,
    limits: Limits,
    deadline: Instant,
    /// Ends the thread that watches; it answers with what it did.
    watcher: Option<(mpsc::Sender<()>, std::thread::JoinHandle<Option<Cut>>)>,
}

/// How often a stop is looked for.
const TICK: Duration = Duration::from_millis(100);

impl Timed {
    /// Starts `cmd` in a process group of its own.
    pub(crate) fn spawn(cmd: &mut Command, limits: &Limits) -> std::io::Result<Timed> {
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(cmd, 0);
        let deadline = Instant::now() + limits.longest;
        let deadline = limits.until.map_or(deadline, |u| u.min(deadline));
        let child = cmd.spawn()?;
        let (done, finished) = mpsc::channel::<()>();
        let (group, watched) = (Group::of(&child), limits.clone());
        // Until this thread has ended nobody waits for the child, so its
        // process id can't have been given to another.
        let watcher = std::thread::Builder::new().spawn(move || {
            loop {
                let now = Instant::now();
                if let Some(cut) = watched.cut(deadline, now) {
                    group.kill();
                    return Some(cut);
                }
                match finished.recv_timeout(deadline.saturating_duration_since(now).min(TICK)) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    _ => return None,
                }
            }
        });
        let mut timed = Timed { child, limits: limits.clone(), deadline, watcher: None };
        match watcher {
            Ok(thread) => timed.watcher = Some((done, thread)),
            Err(e) => {
                timed.kill();
                return Err(e);
            }
        }
        Ok(timed)
    }

    pub(crate) fn child(&mut self) -> &mut Child {
        &mut self.child
    }

    /// Stops the process and all it started.
    pub(crate) fn kill(&mut self) {
        self.stop_watching();
        Group::of(&self.child).kill();
        let _ = self.child.kill(); // where there are no groups
        let _ = self.child.wait();
    }

    /// Why the process was stopped, if it was. Nobody watches it any more
    /// after this.
    pub(crate) fn why_stopped(&mut self) -> Option<Cut> {
        self.stop_watching()
    }

    /// Stops the process, whose output is no longer of interest. An error
    /// when it had already been stopped for taking too long.
    pub(crate) fn end<T>(mut self) -> Result<Option<T>, Cut> {
        let cut = self.stop_watching();
        self.kill();
        cut.map_or(Ok(None), Err)
    }

    fn stop_watching(&mut self) -> Option<Cut> {
        let (done, thread) = self.watcher.take()?;
        drop(done);
        thread.join().ok().flatten()
    }

    /// Waits for the process to end by itself, for as long as it may take.
    pub(crate) fn wait(mut self) -> std::io::Result<Result<ExitStatus, Cut>> {
        let mut cut = self.stop_watching();
        let mut pause = Duration::from_millis(1);
        while cut.is_none() {
            if let Some(status) = self.child.try_wait()? {
                return Ok(Ok(status));
            }
            cut = self.limits.cut(self.deadline, Instant::now());
            std::thread::sleep(pause);
            pause = (pause * 2).min(TICK);
        }
        self.kill();
        Ok(Err(cut.unwrap_or(Cut::TimedOut)))
    }
}

impl Drop for Timed {
    fn drop(&mut self) {
        // Not reaped yet: nobody waited for it.
        if let Ok(None) = self.child.try_wait() {
            self.kill();
        }
    }
}

/// A process group, by the id of the process that leads it.
#[derive(Debug, Clone, Copy)]
struct Group(#[cfg_attr(not(unix), allow(dead_code))] u32);

impl Group {
    fn of(child: &Child) -> Group {
        Group(child.id())
    }

    /// Kills every process in the group. Only while its leader has not been
    /// waited for: after that the id may belong to others.
    fn kill(self) {
        #[cfg(unix)]
        if let Some(pid) = i32::try_from(self.0).ok().and_then(rustix::process::Pid::from_raw) {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::process::Stdio;

    /// A shell that starts another process, which holds its output open,
    /// and prints that process's id.
    fn family() -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 60 & echo $!; wait"]).stdout(Stdio::piped());
        cmd
    }

    fn first_line(t: &mut Timed) -> String {
        use std::io::BufRead;
        let mut out = std::io::BufReader::new(t.child().stdout.take().unwrap());
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        // Read on: this ends only when nobody holds the pipe any more.
        std::io::copy(&mut out, &mut std::io::sink()).unwrap();
        line.trim().to_string()
    }

    /// True while the process runs. A dead one nobody waited for is a zombie.
    fn runs(pid: &str) -> bool {
        let out = Command::new("ps").args(["-o", "stat=", "-p", pid]).output().unwrap();
        String::from_utf8(out.stdout).unwrap().trim().chars().next().is_some_and(|s| s != 'Z')
    }

    #[test]
    fn a_process_past_its_deadline_is_stopped_with_all_it_started() {
        let limits = Limits { until: Some(Instant::now() + Duration::from_millis(300)), ..Default::default() };
        let started = Instant::now();
        let mut t = Timed::spawn(&mut family(), &limits).unwrap();
        let grandchild = first_line(&mut t);
        assert_eq!(t.wait().unwrap(), Err(Cut::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!runs(&grandchild), "{grandchild} goes on");
    }

    /// Without a deadline for everything, or with one far off, a single
    /// process still ends.
    #[test]
    fn every_process_has_its_own_longest_time() {
        assert_eq!(Limits::default().longest, Duration::from_secs(300));
        for until in [None, Some(Instant::now() + Duration::from_secs(3600))] {
            let limits = Limits { until, longest: Duration::from_millis(300), ..Default::default() };
            let started = Instant::now();
            let mut t = Timed::spawn(&mut family(), &limits).unwrap();
            first_line(&mut t);
            assert_eq!(t.wait().unwrap(), Err(Cut::TimedOut));
            assert!(started.elapsed() < Duration::from_secs(20));
        }
    }

    #[test]
    fn a_process_that_closed_its_output_still_has_a_deadline() {
        let limits = Limits { until: Some(Instant::now() + Duration::from_millis(300)), ..Default::default() };
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exec >/dev/null; sleep 60"]).stdout(Stdio::piped());
        let started = Instant::now();
        assert_eq!(Timed::spawn(&mut cmd, &limits).unwrap().wait().unwrap(), Err(Cut::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn dropping_a_process_stops_it() {
        let mut t = Timed::spawn(&mut family(), &Limits::default()).unwrap();
        let mut out = t.child().stdout.take().unwrap();
        drop(t);
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || done.send(std::io::copy(&mut out, &mut std::io::sink()).is_ok()));
        assert_eq!(finished.recv_timeout(Duration::from_secs(5)), Ok(true), "its output is still held open");
    }

    #[test]
    fn a_stop_leaves_a_grace_and_wakes_who_waits() {
        let stop = Arc::new(Stop::default());
        let limits = Limits { stop: Some(stop.clone()), ..Default::default() };
        let now = Instant::now();
        let later = now + Duration::from_secs(3600);
        assert!(!stop.wait(Duration::from_millis(1)));
        assert_eq!(limits.cut(later, now + STOP_GRACE), None);
        std::thread::scope(|s| {
            s.spawn(|| stop.ask());
            assert!(stop.wait(Duration::from_secs(20)));
        });
        let asked = stop.asked().unwrap();
        stop.ask();
        assert_eq!(stop.asked(), Some(asked), "asked once");
        assert_eq!(limits.cut(later, asked + STOP_GRACE - TICK), None);
        assert_eq!(limits.cut(later, asked + STOP_GRACE), Some(Cut::Stopped));
        assert_eq!(limits.cut(later, asked + STOP_GRACE * 2), Some(Cut::Stopped));
        assert_eq!(limits.cut(asked, asked), Some(Cut::TimedOut));
    }
}
