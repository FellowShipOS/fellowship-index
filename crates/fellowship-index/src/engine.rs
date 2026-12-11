//! The index at work: three threads around one database.
//!
//! - **Listening** reads inotify and turns what it says into changes for the
//!   burst lane, at once.
//! - **Writing** is the only thread that writes. It always takes the burst
//!   lane first, then a batch of the background lane, and commits each.
//! - **Scanning** walks the indexed folders for the background lane at the
//!   lowest processor and disk priority, a folder at a time, and waits while
//!   paused or stopped by the battery.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;

use crate::config::Settings;
use crate::db::{self, Hit, Row};
use crate::sys::{self, Inotify};
use crate::{mounts, words};

/// While the background lane is stopped, more changes than this in
/// [`FLOOD_WINDOW`] wait: their folders are only noted.
pub const FLOOD: usize = 500;
pub const FLOOD_WINDOW: Duration = Duration::from_secs(10);
/// After the first scan, the background lane's share of one processor.
pub const BACKGROUND_SHARE: f64 = 0.25;
/// Noted folders past this, and everything is looked at again instead.
const NOTE_LIMIT: usize = 10_000;
/// Folders that couldn't be watched are looked at again this often.
const UNWATCHED_AGAIN: Duration = Duration::from_secs(15 * 60);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug, Clone, PartialEq)]
enum Change {
    Put(PathBuf),
    Gone(PathBuf),
    Moved(PathBuf, PathBuf),
    Skip(PathBuf, &'static str),
}

enum Back {
    Rows { dir: PathBuf, rows: Vec<Row>, seq: u64 },
    /// A pass over `root` is over: forget what it didn't see.
    Done { root: PathBuf, pass: i64, skipped: Vec<(PathBuf, &'static str)>, full: bool },
}

#[derive(Default)]
struct Lanes {
    burst: VecDeque<(Change, u64)>,
    back: VecDeque<Back>,
    back_rows: usize,
    /// Where the burst lane last wrote, and when: an older background row
    /// for the same place is out of date.
    recent: HashMap<PathBuf, u64>,
}

#[derive(Default)]
struct Watches {
    by_wd: HashMap<i32, PathBuf>,
    by_path: HashMap<PathBuf, i32>,
}

/// What to look at again in the background.
#[derive(Default)]
struct Jobs {
    /// Everything, with a new pass and a sweep.
    full: bool,
    folders: HashSet<PathBuf>,
}

struct Inner {
    settings: Settings,
    roots: Vec<PathBuf>,
    db_path: PathBuf,
    ino: Inotify,
    lanes: Mutex<Lanes>,
    lanes_wake: Condvar,
    jobs: Mutex<Jobs>,
    jobs_wake: Condvar,
    watches: Mutex<Watches>,
    /// Folders changed while paused or in a flood: searched directly until
    /// looked at again.
    noted: Mutex<HashSet<PathBuf>>,
    noted_all: AtomicBool,
    unwatched: Mutex<HashSet<PathBuf>>,
    unreadable: AtomicU64,
    flood: Mutex<VecDeque<Instant>>,
    pass: AtomicI64,
    seq: AtomicU64,
    paused: AtomicBool,
    battery_stopped: AtomicBool,
    /// Index Now: run until caught up whatever the battery says.
    now: AtomicBool,
    scanning: AtomicBool,
    /// The writer has taken changes it hasn't committed yet.
    writing: AtomicBool,
    complete: AtomicBool,
    scanned_dirs: AtomicU64,
    last_change: Mutex<Option<SystemTime>>,
    /// Why the writer stopped: the database is damaged.
    damaged: Mutex<Option<String>>,
    quit: AtomicBool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub enum Phase {
    FirstScan,
    CatchingUp,
    UpToDate,
    Paused,
    LowBattery,
    Damaged,
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub phase: Phase,
    pub files: u64,
    pub folders: u64,
    pub scanned_folders: u64,
    pub bytes: u64,
    /// Seconds since the Unix epoch.
    pub last_change: Option<u64>,
    pub unwatched: u64,
    pub unreadable: u64,
    pub problem: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Uncovered {
    pub path: PathBuf,
    pub why: String,
}

/// A search's answer: what the index has, and what it doesn't cover, which
/// the caller searches itself. `covered` are indexed folders inside an
/// uncovered one: the caller needn't look through them again.
#[derive(Debug, Clone, Default)]
pub struct Answer {
    pub hits: Vec<Hit>,
    pub more: bool,
    pub uncovered: Vec<Uncovered>,
    pub covered: Vec<PathBuf>,
}

pub struct Index {
    inner: Arc<Inner>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Index {
    /// Open (or make) the index at `db_path` and start keeping it.
    pub fn start(settings: Settings, db_path: &Path, paused: bool, battery_stopped: bool) -> Result<Index, String> {
        let conn = db::open(db_path)?;
        let pass = db::meta(&conn, "pass");
        let complete = db::meta(&conn, "complete") == 1;
        let inner = Arc::new(Inner {
            roots: settings.roots(),
            settings,
            db_path: db_path.into(),
            ino: Inotify::new().map_err(|e| e.to_string())?,
            lanes: Mutex::default(),
            lanes_wake: Condvar::new(),
            jobs: Mutex::new(Jobs { full: true, folders: HashSet::new() }),
            jobs_wake: Condvar::new(),
            watches: Mutex::default(),
            noted: Mutex::default(),
            noted_all: AtomicBool::new(false),
            unwatched: Mutex::default(),
            unreadable: AtomicU64::new(0),
            flood: Mutex::default(),
            pass: AtomicI64::new(pass),
            seq: AtomicU64::new(1),
            paused: AtomicBool::new(paused),
            battery_stopped: AtomicBool::new(battery_stopped),
            now: AtomicBool::new(false),
            scanning: AtomicBool::new(false),
            writing: AtomicBool::new(false),
            complete: AtomicBool::new(complete),
            scanned_dirs: AtomicU64::new(0),
            last_change: Mutex::new(None),
            damaged: Mutex::new(None),
            quit: AtomicBool::new(false),
        });
        let mut threads = Vec::new();
        let spawn = |name: &str, f: fn(&Inner), i: &Arc<Inner>| {
            let i = i.clone();
            std::thread::Builder::new().name(name.into()).spawn(move || f(&i)).map_err(|e| e.to_string())
        };
        let w = inner.clone();
        threads.push(std::thread::Builder::new().name("index-write".into()).spawn(move || write(&w, conn)).map_err(|e| e.to_string())?);
        threads.push(spawn("index-listen", listen, &inner)?);
        threads.push(spawn("index-scan", scan, &inner)?);
        Ok(Index { inner, threads })
    }

    pub fn settings(&self) -> &Settings {
        &self.inner.settings
    }

    /// Search `root` and below.
    pub fn search(&self, root: &Path, query: &str, show_hidden: bool, limit: usize) -> Result<Answer, String> {
        let i = &self.inner;
        let mut answer = Answer::default();
        let inside = i.roots.iter().any(|r| root.starts_with(r));
        let r = db::reader(&i.db_path)?;
        let (hits, more) = db::search(&r, root, query, show_hidden, limit).map_err(|e| e.to_string())?;
        answer.hits = hits;
        answer.more = more;
        let mut out = Vec::new();
        if !inside || !i.complete.load(SeqCst) || i.noted_all.load(SeqCst) || i.damaged() {
            let why = if !inside {
                "not an indexed folder"
            } else if !i.complete.load(SeqCst) {
                "the first scan hasn't reached everything yet"
            } else {
                "changed while indexing waited"
            };
            out.push(Uncovered { path: root.into(), why: why.into() });
            if !inside {
                answer.covered = i.roots.iter().filter(|r| r.starts_with(root)).cloned().collect();
            }
        } else {
            for (path, why) in db::skipped_below(&r, root).map_err(|e| e.to_string())? {
                if why != "hidden" || show_hidden {
                    out.push(Uncovered { path, why });
                }
            }
            for (path, why) in mounts::kept_out(root, &mounts::read()) {
                out.push(Uncovered { path, why: why.into() });
            }
            for p in lock(&i.noted).iter().filter(|p| p.starts_with(root)) {
                out.push(Uncovered { path: p.clone(), why: "changed while indexing waited".into() });
            }
            for p in lock(&i.unwatched).iter().filter(|p| p.starts_with(root)) {
                out.push(Uncovered { path: p.clone(), why: "can't be watched for changes".into() });
            }
        }
        // A folder inside another that is searched anyway is left to it.
        out.sort_by(|a, b| a.path.cmp(&b.path));
        let mut kept: Vec<Uncovered> = Vec::new();
        for u in out {
            if !kept.iter().any(|k| u.path.starts_with(&k.path)) {
                kept.push(u);
            }
        }
        answer.uncovered = kept;
        Ok(answer)
    }

    pub fn status(&self) -> Status {
        let i = &self.inner;
        let (files, folders) = db::reader(&i.db_path).map(|c| db::counts(&c)).unwrap_or((0, 0));
        let bytes = db::files(&i.db_path).iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum();
        let busy = i.scanning.load(SeqCst) || i.writing.load(SeqCst) || {
            let l = lock(&i.lanes);
            !l.back.is_empty() || !l.burst.is_empty()
        };
        let phase = if i.damaged() {
            Phase::Damaged
        } else if i.paused.load(SeqCst) {
            Phase::Paused
        } else if i.battery_stopped.load(SeqCst) && !i.now.load(SeqCst) {
            Phase::LowBattery
        } else if !i.complete.load(SeqCst) {
            Phase::FirstScan
        } else if busy || !lock(&i.jobs).folders.is_empty() || lock(&i.jobs).full {
            Phase::CatchingUp
        } else {
            Phase::UpToDate
        };
        Status {
            phase,
            files,
            folders,
            scanned_folders: i.scanned_dirs.load(SeqCst),
            bytes,
            last_change: lock(&i.last_change).and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_secs()),
            unwatched: lock(&i.unwatched).len() as u64,
            unreadable: i.unreadable.load(SeqCst),
            problem: lock(&i.damaged).clone(),
        }
    }

    /// Paused from Settings: changes are only noted, nothing is scanned.
    pub fn pause(&self, on: bool) {
        self.inner.paused.store(on, SeqCst);
        if !on {
            self.inner.catch_up();
        }
        self.inner.jobs_wake.notify_all();
    }

    pub fn set_battery_stopped(&self, on: bool) {
        let was = self.inner.battery_stopped.swap(on, SeqCst);
        if was && !on {
            self.inner.catch_up();
        }
        self.inner.jobs_wake.notify_all();
    }

    /// Index Now: catch up whatever the battery says, then the rule applies
    /// again.
    pub fn index_now(&self) {
        let i = &self.inner;
        i.now.store(true, SeqCst);
        i.paused.store(false, SeqCst);
        lock(&i.jobs).full = true;
        i.jobs_wake.notify_all();
    }

    pub fn damaged(&self) -> Option<String> {
        lock(&self.inner.damaged).clone()
    }

    /// Wait until nothing is left to do: tests and Index Now.
    pub fn wait_idle(&self, limit: Duration) -> bool {
        let t = Instant::now();
        while t.elapsed() < limit {
            if self.status().phase == Phase::UpToDate {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    pub fn stop(mut self) {
        self.halt();
    }

    fn halt(&mut self) {
        let i = &self.inner;
        i.quit.store(true, SeqCst);
        i.lanes_wake.notify_all();
        i.jobs_wake.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Drop for Index {
    fn drop(&mut self) {
        self.halt();
    }
}

impl Inner {
    fn damaged(&self) -> bool {
        lock(&self.damaged).is_some()
    }

    fn quitting(&self) -> bool {
        self.quit.load(SeqCst)
    }

    /// May the background lane run now?
    fn may_scan(&self) -> bool {
        !self.paused.load(SeqCst) && (!self.battery_stopped.load(SeqCst) || self.now.load(SeqCst)) && !self.damaged()
    }

    /// Look again at what changed while waiting.
    fn catch_up(&self) {
        let noted: Vec<PathBuf> = lock(&self.noted).drain().collect();
        let mut jobs = lock(&self.jobs);
        if self.noted_all.swap(false, SeqCst) {
            jobs.full = true;
        }
        jobs.folders.extend(noted);
    }

    fn note(&self, dir: &Path) {
        let mut n = lock(&self.noted);
        if n.len() >= NOTE_LIMIT {
            self.noted_all.store(true, SeqCst);
        } else {
            n.insert(dir.to_path_buf());
        }
    }

    /// Whether changes now go to the burst lane, or are only noted.
    fn live(&self, count: usize) -> bool {
        if self.paused.load(SeqCst) || self.damaged() {
            return false;
        }
        if !self.battery_stopped.load(SeqCst) || self.now.load(SeqCst) {
            return true;
        }
        let mut f = lock(&self.flood);
        let now = Instant::now();
        while f.front().is_some_and(|t| now.duration_since(*t) > FLOOD_WINDOW) {
            f.pop_front();
        }
        for _ in 0..count {
            f.push_back(now);
        }
        f.len() <= FLOOD
    }

    fn watch(&self, dir: &Path) {
        let mut w = lock(&self.watches);
        match self.ino.add(dir) {
            Ok(wd) => {
                if let Some(old) = w.by_wd.insert(wd, dir.to_path_buf()) {
                    w.by_path.remove(&old);
                }
                w.by_path.insert(dir.to_path_buf(), wd);
                lock(&self.unwatched).remove(dir);
            }
            Err(e) if e.raw_os_error() == Some(libc::EACCES) || e.raw_os_error() == Some(libc::ENOENT) => {}
            Err(_) => {
                lock(&self.unwatched).insert(dir.to_path_buf());
            }
        }
    }

    fn burst(&self, changes: Vec<Change>) {
        if changes.is_empty() {
            return;
        }
        let mut l = lock(&self.lanes);
        for c in changes {
            let s = self.seq.fetch_add(1, SeqCst);
            l.burst.push_back((c, s));
        }
        drop(l);
        self.lanes_wake.notify_all();
    }

    fn give(&self, b: Back) {
        let mut l = lock(&self.lanes);
        while l.back_rows > 5000 && !self.quitting() {
            l = self.lanes_wake.wait_timeout(l, Duration::from_millis(200)).map(|r| r.0).unwrap_or_else(|e| e.into_inner().0);
        }
        if let Back::Rows { rows, .. } = &b {
            l.back_rows += rows.len();
        }
        l.back.push_back(b);
        drop(l);
        self.lanes_wake.notify_all();
    }

    /// Why the index stays out of this folder, if it does.
    fn kept_out(&self, dir: &Path, kept: &HashSet<PathBuf>) -> Option<&'static str> {
        let name = dir.file_name().map(std::os::unix::ffi::OsStrExt::as_bytes).unwrap_or_default();
        if words::hidden(name) {
            Some("hidden")
        } else if self.settings.left_out(dir) {
            Some("left out in File search settings")
        } else if kept.contains(dir) {
            Some("another drive or a network share")
        } else {
            None
        }
    }
}

/// The burst lane's ears.
fn listen(i: &Inner) {
    let mut buf = vec![0u8; 1 << 16];
    let mut fds = libc::pollfd { fd: i.ino.0, events: libc::POLLIN, revents: 0 };
    while !i.quitting() {
        // SAFETY: one valid pollfd.
        if unsafe { libc::poll(&mut fds, 1, 300) } <= 0 {
            continue;
        }
        let events = i.ino.read(&mut buf);
        let mut out = Vec::new();
        let mut moving: HashMap<u32, PathBuf> = HashMap::new();
        let kept: HashSet<PathBuf> = i.roots.iter().flat_map(|r| mounts::kept_out(r, &mounts::read())).map(|(p, _)| p).collect();
        for e in events {
            if e.mask & libc::IN_Q_OVERFLOW != 0 {
                // Events were lost: look at everything again.
                lock(&i.jobs).full = true;
                i.jobs_wake.notify_all();
                continue;
            }
            if e.mask & libc::IN_IGNORED != 0 {
                let mut w = lock(&i.watches);
                if let Some(p) = w.by_wd.remove(&e.wd) {
                    w.by_path.remove(&p);
                }
                continue;
            }
            if e.name.is_empty() {
                continue;
            }
            let Some(dir) = lock(&i.watches).by_wd.get(&e.wd).cloned() else { continue };
            let path = dir.join(&e.name);
            let is_dir = e.mask & libc::IN_ISDIR != 0;
            if is_dir && words::hidden(std::os::unix::ffi::OsStrExt::as_bytes(e.name.as_os_str())) {
                if e.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
                    out.push(Change::Skip(path, "hidden"));
                } else if e.mask & (libc::IN_DELETE | libc::IN_MOVED_FROM) != 0 {
                    out.push(Change::Gone(path));
                }
                continue;
            }
            if e.mask & libc::IN_MOVED_FROM != 0 {
                moving.insert(e.cookie, path);
            } else if e.mask & libc::IN_MOVED_TO != 0 {
                match moving.remove(&e.cookie) {
                    Some(from) => {
                        let mut w = lock(&i.watches);
                        let under: Vec<(PathBuf, i32)> = w.by_path.iter().filter(|(p, _)| p.starts_with(&from)).map(|(p, wd)| (p.clone(), *wd)).collect();
                        for (old, wd) in under {
                            let new = path.join(old.strip_prefix(&from).unwrap_or(Path::new("")));
                            w.by_path.remove(&old);
                            w.by_path.insert(new.clone(), wd);
                            w.by_wd.insert(wd, new);
                        }
                        out.push(Change::Moved(from, path));
                    }
                    None => arrived(i, &path, is_dir, &kept, &mut out),
                }
            } else if e.mask & libc::IN_DELETE != 0 {
                out.push(Change::Gone(path));
            } else if e.mask & libc::IN_CREATE != 0 && is_dir {
                arrived(i, &path, true, &kept, &mut out);
            } else if e.mask & (libc::IN_CREATE | libc::IN_CLOSE_WRITE | libc::IN_ATTRIB) != 0 {
                out.push(Change::Put(path));
            }
        }
        // Moved out of the indexed folders: gone, as far as the index goes.
        out.extend(moving.into_values().map(Change::Gone));
        if i.live(out.len()) {
            i.burst(out);
        } else {
            for c in out {
                let p = match &c {
                    Change::Put(p) | Change::Gone(p) | Change::Skip(p, _) => p.clone(),
                    Change::Moved(_, to) => to.clone(),
                };
                if let Some(d) = p.parent() {
                    i.note(d);
                }
                if let Change::Moved(from, _) = &c
                    && let Some(d) = from.parent()
                {
                    i.note(d);
                }
            }
        }
    }
}

/// Something new: a folder brings everything in it, and is watched.
fn arrived(i: &Inner, path: &Path, is_dir: bool, kept: &HashSet<PathBuf>, out: &mut Vec<Change>) {
    if !is_dir {
        out.push(Change::Put(path.into()));
        return;
    }
    if let Some(why) = i.kept_out(path, kept) {
        out.push(Change::Skip(path.into(), why));
        return;
    }
    out.push(Change::Put(path.into()));
    let mut todo = vec![path.to_path_buf()];
    while let Some(d) = todo.pop() {
        i.watch(&d);
        let Ok(list) = std::fs::read_dir(&d) else { continue };
        for e in list.flatten() {
            let p = e.path();
            let dir = e.file_type().is_ok_and(|t| t.is_dir());
            if dir {
                if let Some(why) = i.kept_out(&p, kept) {
                    out.push(Change::Skip(p, why));
                    continue;
                }
                todo.push(p.clone());
            }
            out.push(Change::Put(p));
        }
    }
}

/// The only writer.
fn write(i: &Inner, mut c: rusqlite::Connection) {
    while !i.quitting() {
        let mut l = lock(&i.lanes);
        while l.burst.is_empty() && l.back.is_empty() && !i.quitting() {
            l = i.lanes_wake.wait_timeout(l, Duration::from_millis(500)).map(|r| r.0).unwrap_or_else(|e| e.into_inner().0);
        }
        let n = l.burst.len().min(2000);
        let burst: Vec<(Change, u64)> = l.burst.drain(..n).collect();
        let mut back = Vec::new();
        if burst.is_empty() {
            let mut rows = 0;
            while rows < 1000 {
                let Some(b) = l.back.pop_front() else { break };
                if let Back::Rows { rows: r, .. } = &b {
                    rows += r.len();
                    l.back_rows -= r.len();
                }
                let done = matches!(b, Back::Done { .. });
                back.push(b);
                if done {
                    break;
                }
            }
        }
        for (ch, s) in &burst {
            let p = match ch {
                Change::Put(p) | Change::Gone(p) | Change::Skip(p, _) => p,
                Change::Moved(_, to) => to,
            };
            l.recent.insert(p.clone(), *s);
            if let Change::Moved(from, _) = ch {
                l.recent.insert(from.clone(), *s);
            }
        }
        i.writing.store(!burst.is_empty() || !back.is_empty(), SeqCst);
        let recent = if back.is_empty() { HashMap::new() } else { l.recent.clone() };
        if l.back.is_empty() && l.burst.is_empty() && !i.scanning.load(SeqCst) {
            l.recent.clear();
        }
        drop(l);
        i.lanes_wake.notify_all();
        if burst.is_empty() && back.is_empty() {
            continue;
        }
        let pass = i.pass.load(SeqCst);
        let result = (|| -> rusqlite::Result<bool> {
            let t = c.transaction()?;
            let mut finished = false;
            for (ch, _) in &burst {
                match ch {
                    Change::Put(p) => match (Row::read(p), p.parent()) {
                        (Some(row), Some(parent)) => {
                            let d = db::dir_id(&t, parent, pass)?;
                            db::put(&t, d, &row, pass)?;
                            if row.kind == db::Kind::Dir {
                                db::dir_id(&t, p, pass)?;
                            }
                        }
                        _ => db::remove(&t, p)?,
                    },
                    Change::Gone(p) => db::remove(&t, p)?,
                    Change::Moved(from, to) => {
                        db::rename(&t, from, to, pass)?;
                        if let (Some(row), Some(parent)) = (Row::read(to), to.parent()) {
                            let d = db::dir_id(&t, parent, pass)?;
                            db::put(&t, d, &row, pass)?;
                        }
                    }
                    Change::Skip(p, why) => {
                        if let (Some(row), Some(parent)) = (Row::read(p), p.parent())
                            && why != &"hidden"
                        {
                            let d = db::dir_id(&t, parent, pass)?;
                            db::put(&t, d, &row, pass)?;
                        }
                        db::skip(&t, p, why)?;
                    }
                }
            }
            for b in &back {
                match b {
                    Back::Rows { dir, rows, seq } => {
                        let d = db::dir_id(&t, dir, pass)?;
                        for row in rows {
                            let p = dir.join(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(&row.raw));
                            if recent.get(&p).is_some_and(|s| s > seq) {
                                continue;
                            }
                            db::put(&t, d, row, pass)?;
                        }
                    }
                    Back::Done { root, pass: g, skipped, full } => {
                        db::sweep(&t, root, *g)?;
                        db::clear_skipped(&t, root)?;
                        for (p, why) in skipped {
                            db::skip(&t, p, why)?;
                        }
                        if *full {
                            db::set_meta(&t, "complete", 1)?;
                            finished = true;
                        }
                    }
                }
            }
            db::set_meta(&t, "pass", pass)?;
            t.commit()?;
            Ok(finished)
        })();
        i.writing.store(false, SeqCst);
        match result {
            Ok(finished) => {
                if finished {
                    i.complete.store(true, SeqCst);
                }
                if !burst.is_empty() {
                    *lock(&i.last_change) = Some(SystemTime::now());
                }
            }
            Err(e) => {
                // Never the names involved: only what went wrong.
                tracing::error!(error = %e, "the file index couldn't be written");
                *lock(&i.damaged) = Some(e.to_string());
                return;
            }
        }
    }
}

/// The background lane.
fn scan(i: &Inner) {
    sys::lowest_priority();
    let mut unwatched_at = Instant::now();
    while !i.quitting() {
        // Wait for work and for leave to do it.
        let (full, folders) = {
            let mut j = lock(&i.jobs);
            loop {
                if i.quitting() {
                    return;
                }
                if unwatched_at.elapsed() > UNWATCHED_AGAIN {
                    unwatched_at = Instant::now();
                    j.folders.extend(lock(&i.unwatched).iter().cloned());
                }
                if (j.full || !j.folders.is_empty()) && i.may_scan() {
                    break;
                }
                // Caught up: Index Now has done its job.
                if !j.full && j.folders.is_empty() && !i.scanning.load(SeqCst) && lock(&i.lanes).back.is_empty() {
                    i.now.store(false, SeqCst);
                }
                j = i.jobs_wake.wait_timeout(j, Duration::from_millis(500)).map(|r| r.0).unwrap_or_else(|e| e.into_inner().0);
            }
            let full = std::mem::take(&mut j.full);
            let folders: Vec<PathBuf> = j.folders.drain().collect();
            (full, folders)
        };
        i.scanning.store(true, SeqCst);
        let throttle = i.complete.load(SeqCst);
        let pass = i.pass.fetch_add(1, SeqCst) + 1;
        let kept: HashSet<PathBuf> = i.roots.iter().flat_map(|r| mounts::kept_out(r, &mounts::read())).map(|(p, _)| p).collect();
        let targets: Vec<(PathBuf, bool)> = if full { i.roots.iter().map(|r| (r.clone(), true)).collect() } else { folders.into_iter().map(|f| (f, false)).collect() };
        let started = (Instant::now(), sys::thread_cpu());
        let mut stopped = false;
        let n = targets.len();
        for (k, (root, is_root)) in targets.into_iter().enumerate() {
            match walk(i, &root, &kept, throttle, started) {
                Some(skipped) => i.give(Back::Done { root, pass, skipped, full: full && is_root && k + 1 == n }),
                None => {
                    // Stopped part way: start this again later.
                    stopped = true;
                    let mut j = lock(&i.jobs);
                    if full {
                        j.full = true;
                    } else {
                        j.folders.insert(root);
                    }
                }
            }
            if stopped {
                break;
            }
        }
        i.scanning.store(false, SeqCst);
        i.lanes_wake.notify_all();
    }
}

/// One pass over `root`. None: stopped part way (paused, low battery, quit).
fn walk(i: &Inner, root: &Path, kept: &HashSet<PathBuf>, throttle: bool, started: (Instant, f64)) -> Option<Vec<(PathBuf, &'static str)>> {
    let mut skipped = Vec::new();
    let mut todo = vec![root.to_path_buf()];
    while let Some(dir) = todo.pop() {
        if i.quitting() || !i.may_scan() {
            return None;
        }
        if throttle && !i.now.load(SeqCst) {
            // Keep to a share of one processor.
            let used = sys::thread_cpu() - started.1;
            let wall = started.0.elapsed().as_secs_f64();
            if used > BACKGROUND_SHARE * wall {
                std::thread::sleep(Duration::from_secs_f64((used / BACKGROUND_SHARE - wall).min(1.0)));
            }
        }
        i.watch(&dir);
        i.scanned_dirs.fetch_add(1, SeqCst);
        let seq = i.seq.load(SeqCst);
        let Ok(list) = std::fs::read_dir(&dir) else {
            i.unreadable.fetch_add(1, SeqCst);
            continue;
        };
        let mut rows = Vec::new();
        for e in list.flatten() {
            let p = e.path();
            let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
            if is_dir {
                if let Some(why) = i.kept_out(&p, kept) {
                    skipped.push((p.clone(), why));
                    if why == "hidden" {
                        continue;
                    }
                } else {
                    todo.push(p.clone());
                }
            }
            if let Some(row) = Row::read(&p) {
                rows.push(row);
            }
            if rows.len() == 500 {
                i.give(Back::Rows { dir: dir.clone(), rows: std::mem::take(&mut rows), seq });
            }
        }
        i.give(Back::Rows { dir, rows, seq });
    }
    Some(skipped)
}
