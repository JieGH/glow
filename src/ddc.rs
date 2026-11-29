//! Hardware dimming for external monitors over DDC, through the optional `m1ddc` tool (see docs/how-it-works.md).
//! m1ddc is slow, so one worker thread runs it. It always acts on the latest level, so there is no backlog.

use objc2::rc::Retained;
use objc2_foundation::{NSString, NSUserDefaults};
use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const PATHS: [&str; 2] = ["/opt/homebrew/bin/m1ddc", "/usr/local/bin/m1ddc"]; // a GUI app has no shell PATH
const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
const QUIT_TIMEOUT: Duration = Duration::from_secs(5); // longest quit waits for the restore
const CONFIRM_TRIES: u32 = 3; // a monitor can lag behind a write
const CONFIRM_DELAY: Duration = Duration::from_millis(300);

enum Link {
    Probing,
    Unsupported,
    Ready(String), // the monitor's system UUID
}

/// What Glow knows about one monitor. Kept by UUID, so a re-added screen keeps its baseline.
#[derive(Default)]
struct Monitor {
    baseline: Option<u32>, // the person's own luminance, held while dimmed
    written: Option<u32>,  // what the monitor shows; None = unknown
    dirty: bool,           // it may not show the baseline, so the baseline is also saved on disk
    failed: bool,          // use software dimming until the next dim session starts or ends
}

#[derive(Debug, PartialEq)]
enum Step {
    Idle,
    Forget,
    Read,
    Write(u32),
    Restore(u32), // write the baseline and read it back
}

struct State {
    level: f32,
    links: HashMap<u32, Link>, // by CGDirectDisplayID
    monitors: HashMap<String, Monitor>,
    quit: bool,
    done: bool,
}

type Shared = Arc<(Mutex<State>, Condvar)>;

pub struct Ddc {
    shared: Shared,
    curve: f32, // above 1.0, DDC monitors dim faster than the slider
}

// shortcut: one curve for every DDC monitor; make it per-monitor when someone uses two that differ.
const CURVE_KEY: &str = "ddcCurve";

/// The slider level as a DDC monitor should follow it. 0% and 100% stay put.
fn shape(level: f32, curve: f32) -> f32 {
    if full(level) { 1.0 } else { level.clamp(0.0, 1.0).powf(curve) }
}

fn full(level: f32) -> bool {
    level >= 0.999
}

fn luminance(baseline: u32, level: f32) -> u32 {
    (baseline as f32 * level.clamp(0.0, 1.0)).round() as u32
}

/// (CGDirectDisplayID, system UUID) pairs from `m1ddc display list detailed`.
fn parse_list(out: &str) -> Vec<(u32, String)> {
    let mut found = vec![];
    let mut id = None;
    for line in out.lines().map(str::trim) {
        if line.starts_with('[') {
            id = None;
        } else if let Some(v) = line.strip_prefix("- Display ID:") {
            id = v.trim().parse().ok();
        } else if let Some(v) = line.strip_prefix("- System UUID:") {
            let v = v.trim();
            if let (Some(id), false) = (id, v.is_empty() || v == "(null)") {
                found.push((id, v.to_string()));
            }
        }
    }
    found
}

fn plan(level: f32, m: &Monitor) -> Step {
    if m.failed {
        return Step::Idle;
    }
    match m.baseline {
        None if full(level) => Step::Idle,
        None => Step::Read,
        Some(b) if full(level) => {
            if m.dirty { Step::Restore(b) } else { Step::Forget }
        }
        Some(b) => {
            let target = luminance(b, level);
            if m.written != Some(target) { Step::Write(target) } else { Step::Idle }
        }
    }
}

/// A monitor was (re)connected. A saved baseline means an earlier restore was never confirmed.
fn adopt(m: &mut Monitor, saved: Option<u32>) {
    m.failed = false;
    m.written = None;
    if let Some(b) = saved {
        m.baseline = Some(b);
        m.dirty = true;
    }
}

/// Record a step's outcome: the value now on the monitor, or Err with what a rescue write left there.
fn finish(m: &mut Monitor, step: &Step, result: Result<u32, Option<u32>>, saved: Option<u32>, same_session: bool) {
    match result {
        Ok(v) if *step == Step::Read => {
            if saved.is_some() {
                adopt(m, saved); // the reading may be a dimmed value
            } else {
                m.baseline = Some(v);
                m.written = Some(v);
            }
        }
        Ok(v) => {
            m.written = Some(v);
            if matches!(step, Step::Restore(_)) {
                m.dirty = false;
            }
        }
        Err(rescued) => {
            if *step != Step::Read {
                m.written = rescued;
            }
            m.failed = same_session; // also stops an unconfirmed restore from looping
        }
    }
}

/// True once a read-back returns `want`.
fn confirm(want: u32, delay: Duration, mut read: impl FnMut() -> Option<u32>) -> bool {
    (0..CONFIRM_TRIES).any(|_| {
        std::thread::sleep(delay);
        read() == Some(want)
    })
}

fn key(uuid: &str) -> Retained<NSString> {
    NSString::from_str(&format!("ddcBaseline.{uuid}"))
}

fn load(uuid: &str) -> Option<u32> {
    NSUserDefaults::standardUserDefaults().stringForKey(&key(uuid))?.to_string().parse().ok()
}

/// Save the baseline, or clear it with None.
fn store(uuid: &str, baseline: Option<u32>) {
    let defaults = NSUserDefaults::standardUserDefaults();
    match baseline {
        Some(b) => defaults.setInteger_forKey(b as isize, &key(uuid)),
        None => defaults.removeObjectForKey(&key(uuid)),
    }
    defaults.synchronize(); // hand it to the preferences daemon now, in case Glow is killed next
}

/// Run m1ddc and return its output, or None if it fails or takes too long.
fn run(path: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(path).args(args).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let start = Instant::now();
    // The output is far smaller than the pipe buffer, so it is safe to read after the exit.
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if start.elapsed() < COMMAND_TIMEOUT => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    status.success().then_some(out)
}

fn get(path: &str, uuid: &str) -> Option<u32> {
    run(path, &["display", uuid, "get", "luminance"])?.trim().parse().ok()
}

fn set(path: &str, uuid: &str, v: u32) -> bool {
    run(path, &["display", uuid, "set", "luminance", &v.to_string()]).is_some()
}

fn worker(path: &str, shared: &Shared) {
    let (lock, wake) = &**shared;
    let mut s = lock.lock().unwrap();
    loop {
        if s.quit {
            let restore: Vec<(String, u32)> = s
                .monitors
                .iter()
                .filter_map(|(u, m)| m.baseline.filter(|_| m.dirty).map(|b| (u.clone(), b)))
                .collect();
            drop(s);
            // Write them all first, so a slow read-back can't delay another monitor's restore.
            // Anything unconfirmed when QUIT_TIMEOUT ends stays saved for the next launch.
            let written: Vec<_> = restore.into_iter().filter(|(u, b)| set(path, u, *b)).collect();
            for (uuid, b) in written {
                if confirm(b, CONFIRM_DELAY, || get(path, &uuid)) {
                    store(&uuid, None);
                }
            }
            lock.lock().unwrap().done = true;
            wake.notify_all();
            return;
        }

        if let Some(id) = s.links.iter().find(|(_, l)| matches!(l, Link::Probing)).map(|(id, _)| *id) {
            drop(s);
            let uuid = run(path, &["display", "list", "detailed"])
                .and_then(|out| parse_list(&out).into_iter().find(|(i, _)| *i == id))
                .map(|(_, u)| u);
            let saved = uuid.as_deref().and_then(load);
            // A monitor seen before may hold a dimmed value, so keep its link even if a read would fail now.
            let known = saved.is_some() || uuid.as_ref().is_some_and(|u| lock.lock().unwrap().monitors.contains_key(u));
            let uuid = uuid.filter(|u| known || get(path, u).is_some());
            s = lock.lock().unwrap();
            let state = &mut *s;
            if let Some(link) = state.links.get_mut(&id) {
                *link = match uuid {
                    Some(u) => {
                        adopt(state.monitors.entry(u.clone()).or_default(), saved);
                        Link::Ready(u)
                    }
                    None => Link::Unsupported,
                };
            }
            continue;
        }

        let level = s.level;
        let state = &mut *s;
        let job = state.links.values().find_map(|l| {
            let Link::Ready(u) = l else { return None };
            let step = plan(level, state.monitors.get(u)?);
            (step != Step::Idle).then(|| (u.clone(), step))
        });
        let Some((uuid, step)) = job else {
            s = wake.wait(s).unwrap();
            continue;
        };
        if step == Step::Forget {
            if let Some(m) = state.monitors.get_mut(&uuid) {
                *m = Monitor::default();
            }
            continue;
        }
        let Some(m) = state.monitors.get_mut(&uuid) else { continue };
        let baseline = m.baseline;
        // The first dim write of a session: save the baseline before the monitor can change.
        let save = matches!(step, Step::Write(_)) && !m.dirty;
        m.dirty |= save;
        drop(s);
        if save {
            store(&uuid, baseline);
        }

        let result = match step {
            Step::Read => get(path, &uuid).ok_or(None),
            Step::Restore(b) if set(path, &uuid, b) && confirm(b, CONFIRM_DELAY, || get(path, &uuid)) => {
                store(&uuid, None);
                Ok(b)
            }
            Step::Restore(_) => Err(None),
            Step::Write(v) if set(path, &uuid, v) => Ok(v),
            // A dim write failed: try to put the baseline back, so software dimming doesn't stack on it.
            _ => Err(baseline.filter(|b| set(path, &uuid, *b))),
        };
        let saved = if step == Step::Read { load(&uuid) } else { None };

        s = lock.lock().unwrap();
        let same_session = full(s.level) == full(level);
        if let Some(m) = s.monitors.get_mut(&uuid) {
            finish(m, &step, result, saved, same_session);
        }
    }
}

impl Ddc {
    /// None when m1ddc is not installed.
    pub fn find() -> Option<Self> {
        let path = PATHS.into_iter().find(|p| std::path::Path::new(p).is_file())?;
        let state = State { level: 1.0, links: HashMap::new(), monitors: HashMap::new(), quit: false, done: false };
        let shared: Shared = Arc::new((Mutex::new(state), Condvar::new()));
        let theirs = shared.clone();
        std::thread::Builder::new().name("ddc".into()).spawn(move || worker(path, &theirs)).ok()?;
        let saved = NSUserDefaults::standardUserDefaults().doubleForKey(&NSString::from_str(CURVE_KEY)) as f32;
        let curve = if saved > 0.0 { saved.clamp(0.25, 4.0) } else { 1.0 }; // 0.0 = not set
        Some(Ddc { shared, curve })
    }

    fn change(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.shared.0.lock().unwrap());
        self.shared.1.notify_all();
    }

    /// A screen without macOS brightness control was connected: probe it.
    pub fn add(&self, id: u32) {
        self.change(|s| {
            s.links.insert(id, Link::Probing);
        });
    }

    pub fn remove(&self, id: u32) {
        self.change(|s| {
            s.links.remove(&id);
        });
    }

    /// The wanted dim level (0..1) for every DDC monitor; 1.0 restores the person's own luminance.
    pub fn set_level(&self, level: f32) {
        let level = shape(level, self.curve);
        let mut s = self.shared.0.lock().unwrap();
        if s.level == level {
            return;
        }
        if full(s.level) != full(level) {
            s.monitors.values_mut().for_each(|m| m.failed = false); // retry once per change of session
        }
        s.level = level;
        self.shared.1.notify_all();
    }

    /// True once this screen is dimmed over DDC.
    pub fn dims(&self, id: u32) -> bool {
        let s = self.shared.0.lock().unwrap();
        matches!(s.links.get(&id), Some(Link::Ready(u)) if s.monitors.get(u).is_some_and(|m| !m.failed))
    }

    /// True while software dimming must leave this screen alone: DDC dims it, or the probe is still running.
    pub fn holds(&self, id: u32) -> bool {
        matches!(self.shared.0.lock().unwrap().links.get(&id), Some(Link::Probing)) || self.dims(id)
    }

    /// Restore every dimmed monitor and stop the worker. Waits for the writes, but not forever.
    pub fn shutdown(&self) {
        self.change(|s| s.quit = true);
        let (lock, wake) = &*self.shared;
        let guard = lock.lock().unwrap();
        let _unused = wake.wait_timeout_while(guard, QUIT_TIMEOUT, |s| !s.done);
    }
}

#[cfg(test)]
mod tests {
    use super::{adopt, confirm, finish, luminance, parse_list, plan, shape, Monitor, Step, CONFIRM_TRIES};
    use std::time::Duration;

    #[test]
    fn curve_keeps_the_ends_and_dims_faster_above_one() {
        assert_eq!(shape(0.0, 1.5), 0.0);
        assert_eq!(shape(1.0, 1.5), 1.0);
        assert_eq!(shape(0.5, 1.0), 0.5);
        assert_eq!(luminance(100, shape(0.5, 1.5)), 35);
    }

    #[test]
    fn parses_ids_and_uuids_per_block() {
        let out = "[1] Some Monitor (AAAA)\n - Product name:  Some Monitor\n - Display ID:    2\n - System UUID:   AAAA\n\
                   [2] Broken (x)\n - System UUID:   BBBB\n[3] Null (y)\n - Display ID:    3\n - System UUID:   (null)\n\
                   [4] Other (CCCC)\n - Display ID:    1\n - System UUID:   CCCC\n";
        assert_eq!(parse_list(out), vec![(2, "AAAA".to_string()), (1, "CCCC".to_string())]);
        assert!(parse_list("").is_empty());
    }

    #[test]
    fn luminance_scales_the_baseline_and_never_exceeds_it() {
        assert_eq!(luminance(51, 0.5), 26);
        assert_eq!(luminance(80, 0.0), 0);
        assert_eq!(luminance(80, 1.5), 80);
    }

    #[test]
    fn plan_writes_only_during_and_after_a_dim_session() {
        let m = |baseline, written, dirty| Monitor { baseline, written, dirty, failed: false };
        assert_eq!(plan(1.0, &m(None, None, false)), Step::Idle); // never dimmed: never write
        assert_eq!(plan(0.5, &m(None, None, false)), Step::Read);
        assert_eq!(plan(1.0, &m(Some(60), Some(60), false)), Step::Forget); // read, but never written
        assert_eq!(plan(0.5, &m(Some(60), Some(60), false)), Step::Write(30));
        assert_eq!(plan(0.501, &m(Some(60), Some(30), true)), Step::Idle); // same integer
        assert_eq!(plan(1.0, &m(Some(60), Some(30), true)), Step::Restore(60));
        assert_eq!(plan(1.0, &m(Some(60), Some(60), true)), Step::Restore(60)); // e.g. an unconfirmed rescue
        assert_eq!(plan(0.5, &Monitor { failed: true, ..m(Some(60), None, true) }), Step::Idle);
    }

    #[test]
    fn a_killed_dim_session_keeps_the_original_baseline() {
        // Glow was killed with a 100 monitor at 50. The new process finds the saved 100.
        let mut m = Monitor::default();
        adopt(&mut m, Some(100));
        assert_eq!(plan(0.5, &m), Step::Write(50)); // not 25
        assert_eq!(plan(1.0, &m), Step::Restore(100));
        finish(&mut m, &Step::Restore(100), Ok(100), None, true);
        assert_eq!(plan(1.0, &m), Step::Forget);
    }

    #[test]
    fn a_read_never_replaces_a_saved_baseline() {
        let mut m = Monitor::default();
        finish(&mut m, &Step::Read, Ok(50), Some(100), true);
        assert_eq!((m.baseline, m.dirty), (Some(100), true));
    }

    #[test]
    fn an_unconfirmed_restore_keeps_the_baseline_and_waits() {
        let mut m = Monitor::default();
        adopt(&mut m, Some(100));
        finish(&mut m, &Step::Restore(100), Err(None), None, true);
        assert_eq!((m.baseline, m.dirty), (Some(100), true));
        assert_eq!(plan(1.0, &m), Step::Idle); // no retry loop
        adopt(&mut m, Some(100)); // reconnected
        assert_eq!(plan(1.0, &m), Step::Restore(100));
    }

    #[test]
    fn confirm_allows_a_lagging_monitor_but_not_one_that_ignores_the_write() {
        let mut reads = [None, Some(50), Some(100)].into_iter();
        assert!(confirm(100, Duration::ZERO, || reads.next().unwrap()));
        let mut tries = 0;
        assert!(!confirm(100, Duration::ZERO, || {
            tries += 1;
            Some(50)
        }));
        assert_eq!(tries, CONFIRM_TRIES);
    }
}
