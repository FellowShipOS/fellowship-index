//! fellowship-indexd: keeps this person's file index and answers searches on
//! the session bus as `org.fellowship.Index1`. A systemd user service, never
//! root, never in the live session.
//!
//! It owns the index's settings (Settings → Privacy → File search writes them
//! through it), the battery rule and the one automatic rebuild. Nothing it
//! logs names a file, a folder or a search.

use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use fellowship_index::config::{Kept, cache_home};
use fellowship_index::{Index, Phase, Settings, battery, db};
use zbus::object_server::SignalEmitter;
use zbus::{Connection, fdo, interface};

const BUS: &str = "org.fellowship.Index1";
const PATH: &str = "/org/fellowship/Index1";
/// Most results one search sends.
const MOST: u32 = 5000;

struct Service {
    index: Option<Arc<Index>>,
    settings: Settings,
    kept: Kept,
    battery: Option<f64>,
    /// Why there's no index: off, damaged twice, couldn't start.
    problem: Option<String>,
}

type Shared = Arc<Mutex<Service>>;

fn lock(s: &Shared) -> MutexGuard<'_, Service> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

fn db_path() -> PathBuf {
    cache_home().join("fellowship-index/index.db")
}

fn delete_index() {
    for f in db::files(&db_path()) {
        let _ = std::fs::remove_file(f);
    }
}

impl Service {
    /// Start (or restart) the index as the settings say.
    fn start(&mut self) {
        self.index = None;
        self.problem = None;
        if !self.settings.enabled {
            delete_index();
            self.problem = Some("File search is off".into());
            return;
        }
        let dir = db_path().parent().map(PathBuf::from).unwrap_or_default();
        if let Err(e) = fellowship_index::config::private_dir(&dir) {
            self.problem = Some(format!("The index's folder can't be made: {e}"));
            return;
        }
        let go = |s: &Service| Index::start(s.settings.clone(), &db_path(), s.kept.paused, s.kept.battery_stopped);
        match go(self) {
            Ok(i) => self.index = Some(Arc::new(i)),
            Err(why) => self.damaged(&why, go),
        }
    }

    /// Rebuilt once on its own; a second time it stops and says so.
    fn damaged(&mut self, why: &str, go: impl Fn(&Service) -> Result<Index, String>) {
        tracing::warn!(error = why, "the file index is damaged");
        self.index = None;
        if self.kept.automatic_rebuilds >= 1 {
            self.problem = Some("Stopped: the index was damaged twice. Choose Rebuild to start it again.".into());
            return;
        }
        self.kept.automatic_rebuilds += 1;
        self.kept.save(&Kept::path());
        delete_index();
        match go(self) {
            Ok(i) => self.index = Some(Arc::new(i)),
            Err(e) => self.problem = Some(format!("The index couldn't be made: {e}")),
        }
    }

    fn status(&self) -> serde_json::Value {
        let mut v = match &self.index {
            Some(i) => serde_json::to_value(i.status()).unwrap_or_default(),
            None => serde_json::json!({ "phase": if self.settings.enabled { "Damaged" } else { "Off" } }),
        };
        v["enabled"] = self.settings.enabled.into();
        v["paused"] = self.kept.paused.into();
        v["battery"] = self.battery.into();
        v["battery_stopped"] = self.kept.battery_stopped.into();
        if let Some(p) = &self.problem {
            v["problem"] = p.clone().into();
        }
        v
    }
}

struct Api(Shared);

fn failed(why: impl ToString) -> fdo::Error {
    fdo::Error::Failed(why.to_string())
}

type Hit = (Vec<u8>, bool, u64, i64, i64);

#[interface(name = "org.fellowship.Index1")]
impl Api {
    /// Search `root` and below for names holding every word. Answers with the
    /// hits (path, is a folder, size, modified, created; -1 if unknown),
    /// whether there were more, the folders the index doesn't cover (path,
    /// why), which the caller searches itself, and the indexed folders inside
    /// those it needn't search again.
    async fn search(&self, mut root: Vec<u8>, query: &str, show_hidden: bool, limit: u32) -> fdo::Result<(Vec<Hit>, bool, Vec<(Vec<u8>, String)>, Vec<Vec<u8>>)> {
        // A byte string from GLib ends in a zero.
        if root.last() == Some(&0) {
            root.pop();
        }
        let root = PathBuf::from(std::ffi::OsString::from_vec(root));
        if !root.is_absolute() {
            return Err(failed("the folder must be a full path"));
        }
        let index = lock(&self.0).index.clone();
        let Some(index) = index else {
            // No index: the caller searches everything itself.
            return Ok((Vec::new(), false, vec![(root.as_os_str().as_bytes().to_vec(), "File search is off".into())], Vec::new()));
        };
        let query = query.to_string();
        let limit = limit.clamp(1, MOST) as usize;
        let a = tokio::task::spawn_blocking(move || index.search(&root, &query, show_hidden, limit)).await.map_err(failed)?.map_err(failed)?;
        let hits = a.hits.into_iter().map(|h| (h.path.into_os_string().into_vec(), h.is_dir, h.size, h.mtime.unwrap_or(-1), h.btime.unwrap_or(-1))).collect();
        let uncovered = a.uncovered.into_iter().map(|u| (u.path.into_os_string().into_vec(), u.why)).collect();
        let covered = a.covered.into_iter().map(|p| p.into_os_string().into_vec()).collect();
        Ok((hits, a.more, uncovered, covered))
    }

    /// The index's state as JSON: phase, counts, size, battery, problem.
    async fn status(&self) -> fdo::Result<String> {
        let s = self.0.clone();
        let v = tokio::task::spawn_blocking(move || lock(&s).status()).await.map_err(failed)?;
        Ok(v.to_string())
    }

    async fn settings(&self) -> fdo::Result<String> {
        serde_json::to_string(&lock(&self.0).settings).map_err(failed)
    }

    /// New settings as JSON. Changing the folders, or turning it off or on,
    /// starts the index again; the rest is only kept (stage 2).
    async fn set_settings(&self, json: &str, #[zbus(signal_emitter)] e: SignalEmitter<'_>) -> fdo::Result<()> {
        let new: Settings = serde_json::from_str(json).map_err(failed)?;
        new.save(&Settings::path()).map_err(failed)?;
        let s = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut g = lock(&s);
            let restart = new.enabled != g.settings.enabled || new.folders != g.settings.folders || new.leave_out != g.settings.leave_out || new.leave_out_names != g.settings.leave_out_names;
            g.settings = new;
            if restart {
                g.start();
            }
        })
        .await
        .map_err(failed)?;
        Self::changed(&e).await.map_err(failed)
    }

    /// Catch up now, whatever the battery says.
    async fn index_now(&self, #[zbus(signal_emitter)] e: SignalEmitter<'_>) -> fdo::Result<()> {
        {
            let mut g = lock(&self.0);
            g.kept.paused = false;
            g.kept.save(&Kept::path());
            if let Some(i) = &g.index {
                i.index_now();
            }
        }
        Self::changed(&e).await.map_err(failed)
    }

    async fn pause(&self, on: bool, #[zbus(signal_emitter)] e: SignalEmitter<'_>) -> fdo::Result<()> {
        {
            let mut g = lock(&self.0);
            g.kept.paused = on;
            g.kept.save(&Kept::path());
            if let Some(i) = &g.index {
                i.pause(on);
            }
        }
        Self::changed(&e).await.map_err(failed)
    }

    /// Delete the index and make it again; also after it was damaged twice.
    async fn rebuild(&self, #[zbus(signal_emitter)] e: SignalEmitter<'_>) -> fdo::Result<()> {
        let s = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut g = lock(&s);
            g.index = None;
            g.kept.automatic_rebuilds = 0;
            g.kept.save(&Kept::path());
            delete_index();
            g.start();
        })
        .await
        .map_err(failed)?;
        Self::changed(&e).await.map_err(failed)
    }

    /// Delete the index and turn File search off.
    async fn delete_index(&self, #[zbus(signal_emitter)] e: SignalEmitter<'_>) -> fdo::Result<()> {
        let s = self.0.clone();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let mut g = lock(&s);
            g.settings.enabled = false;
            g.settings.save(&Settings::path()).map_err(|e| e.to_string())?;
            g.start();
            Ok(())
        })
        .await
        .map_err(failed)?
        .map_err(failed)?;
        Self::changed(&e).await.map_err(failed)
    }

    /// The state changed: ask Status again.
    #[zbus(signal)]
    async fn changed(e: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// The computer's own battery, through UPower's display device: it counts
/// only the system's batteries, never a mouse's.
async fn battery_percent(bus: &Connection) -> Option<f64> {
    let p: zbus::Proxy<'_> = zbus::proxy::Builder::new(bus)
        .destination("org.freedesktop.UPower")
        .ok()?
        .path("/org/freedesktop/UPower/devices/DisplayDevice")
        .ok()?
        .interface("org.freedesktop.UPower.Device")
        .ok()?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .ok()?;
    let kind: u32 = p.get_property("Type").await.ok()?;
    let present: bool = p.get_property("IsPresent").await.ok()?;
    if kind != 2 || !present {
        return None;
    }
    p.get_property("Percentage").await.ok()
}

fn live_session() -> bool {
    std::fs::read_to_string("/proc/cmdline").is_ok_and(|l| l.split_whitespace().any(|w| w == "boot=live"))
}

#[tokio::main]
async fn main() -> zbus::Result<()> {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into())).init();
    if live_session() {
        eprintln!("fellowship-indexd: not in the live session");
        return Ok(());
    }
    let service: Shared = Arc::new(Mutex::new(Service {
        index: None,
        settings: Settings::load(&Settings::path()),
        kept: Kept::load(&Kept::path()),
        battery: None,
        problem: None,
    }));
    let bus = Connection::session().await?;
    // The battery before anything is scanned.
    if let Some(p) = battery_percent(&bus).await {
        let mut g = lock(&service);
        g.battery = Some(p);
        g.kept.battery_stopped = battery::stopped(g.kept.battery_stopped, Some(p));
    }
    {
        let s = service.clone();
        tokio::task::spawn_blocking(move || lock(&s).start()).await.map_err(|e| zbus::Error::Failure(e.to_string()))?;
    }
    bus.object_server().at(PATH, Api(service.clone())).await?;
    bus.request_name(BUS).await?;
    let emitter = SignalEmitter::new(&bus, PATH)?;
    let mut last_phase = None;
    let mut tick = 0u64;
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).map_err(|e| zbus::Error::Failure(e.to_string()))?;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = term.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
        }
        tick += 1;
        // The battery, every half minute.
        if tick.is_multiple_of(30) {
            let p = battery_percent(&bus).await;
            let mut g = lock(&service);
            let stopped = battery::stopped(g.kept.battery_stopped, p);
            g.battery = p;
            if stopped != g.kept.battery_stopped {
                g.kept.battery_stopped = stopped;
                g.kept.save(&Kept::path());
            }
            if let Some(i) = &g.index {
                i.set_battery_stopped(stopped);
            }
        }
        // Damaged while running: the one automatic rebuild.
        let damaged = lock(&service).index.as_ref().and_then(|i| i.damaged());
        if let Some(why) = damaged {
            let s = service.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let mut g = lock(&s);
                g.damaged(&why, |s: &Service| Index::start(s.settings.clone(), &db_path(), s.kept.paused, s.kept.battery_stopped));
            })
            .await;
        }
        let phase: Option<Phase> = lock(&service).index.as_ref().map(|i| i.status().phase);
        if phase != last_phase {
            last_phase = phase;
            let _ = Api::changed(&emitter).await;
        }
    }
    let index = lock(&service).index.take();
    drop(index);
    Ok(())
}
