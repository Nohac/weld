//! Launch identity follows exec/fork through the environment. Scan off the host
//! thread after the original child exits, retaining listeners while descendants
//! or admitted Wayland connections remain. Inconclusive scans retain resources.

use crate::host::ClientRuntimeNotifier;
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::Path,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(in crate::runtime) const CONTEXT_ENV: &str = "WELD_LAUNCH_CONTEXT";
const INTERVAL: Duration = Duration::from_secs(1);

pub(in crate::runtime) fn context(id: u64) -> String {
    format!("{}:{id:016x}", std::process::id())
}

/// Native retirement is observable by admission policy without retaining native
/// sockets or audio resources. The callback wakes policy to release its record.
#[derive(Clone)]
pub struct LaunchLifetime(Arc<Retirement>);
struct Retirement {
    retired: AtomicBool,
    notify: Box<dyn Fn() + Send + Sync>,
}
impl std::fmt::Debug for LaunchLifetime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchLifetime")
            .field("retired", &self.is_retired())
            .finish()
    }
}
impl Default for LaunchLifetime {
    fn default() -> Self {
        Self::new(|| {})
    }
}
impl LaunchLifetime {
    pub fn new(notify: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(Retirement {
            retired: AtomicBool::new(false),
            notify: Box::new(notify),
        }))
    }
    pub fn is_retired(&self) -> bool {
        self.0.retired.load(Ordering::Acquire)
    }
    pub(super) fn retire(&self) {
        if !self.0.retired.swap(true, Ordering::AcqRel) {
            (self.0.notify)();
        }
    }
}

/// Unique owner of a prepared or running native launch. Dropping rejected,
/// expired, or completed work also retires its admission policy.
#[derive(Debug, Default)]
pub struct LaunchOwner(LaunchLifetime);
impl LaunchOwner {
    pub fn new(notify: impl Fn() + Send + Sync + 'static) -> Self {
        Self(LaunchLifetime::new(notify))
    }
    pub fn lifetime(&self) -> LaunchLifetime {
        self.0.clone()
    }
}
impl Drop for LaunchOwner {
    fn drop(&mut self) {
        self.0.retire();
    }
}

#[derive(Clone, Default)]
pub(crate) struct LaunchActivity {
    pub(in crate::runtime) root_alive: Arc<AtomicBool>,
    connections: Arc<AtomicUsize>,
    retirement_ready: Arc<AtomicBool>,
    started: Arc<OnceLock<u64>>,
}
impl LaunchActivity {
    pub(in crate::runtime) fn start_process(&self, pid: u32) {
        // ChildProcesses has not reaped this child yet, so even a fast exit
        // retains its stat record. Zero conservatively handles inspection failure.
        let started = process_start(&std::path::PathBuf::from(format!("/proc/{pid}")))
            .unwrap_or_else(|error| {
                tracing::warn!(%error, pid, "could not inspect launched process start time");
                0
            });
        let _ = self.started.set(started);
        self.root_alive.store(true, Ordering::Release);
    }

    pub(crate) fn connect(&self) -> LaunchConnection {
        self.retirement_ready.store(false, Ordering::Release);
        self.connections.fetch_add(1, Ordering::AcqRel);
        LaunchConnection {
            connections: self.connections.clone(),
            connected: AtomicBool::new(true),
        }
    }
    pub(super) fn retirement_ready(&self) -> bool {
        self.retirement_ready.load(Ordering::Acquire) && !self.busy()
    }
    pub(super) fn busy(&self) -> bool {
        self.root_alive.load(Ordering::Acquire) || self.connections.load(Ordering::Acquire) != 0
    }
}

pub(crate) struct LaunchConnection {
    connections: Arc<AtomicUsize>,
    connected: AtomicBool,
}
impl LaunchConnection {
    pub(crate) fn disconnect(&self) {
        if self.connected.swap(false, Ordering::AcqRel) {
            self.connections.fetch_sub(1, Ordering::AcqRel);
        }
    }
}
impl Drop for LaunchConnection {
    fn drop(&mut self) {
        self.disconnect();
    }
}

struct ObservedLaunch {
    activity: LaunchActivity,
    absent: u8,
}
enum Command {
    Add(u64, LaunchActivity),
    Remove(u64),
    Stop,
}

pub(super) struct LaunchMonitor {
    commands: Sender<Command>,
    pub retired: Receiver<u64>,
    thread: Option<JoinHandle<()>>,
}
impl LaunchMonitor {
    pub fn new(wake: ClientRuntimeNotifier) -> io::Result<Self> {
        let (commands, receiver) = mpsc::channel();
        let (retire, retired) = mpsc::sync_channel(super::MAX_ATTRIBUTED_LAUNCHES);
        let thread = thread::Builder::new()
            .name("weld-launches".into())
            .spawn(move || monitor(receiver, retire, wake))?;
        Ok(Self {
            commands,
            retired,
            thread: Some(thread),
        })
    }
    pub fn add(&self, id: u64, activity: LaunchActivity) {
        let _ = self.commands.send(Command::Add(id, activity));
    }
    pub fn remove(&self, id: u64) {
        let _ = self.commands.send(Command::Remove(id));
    }
}
impl Drop for LaunchMonitor {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn monitor(receiver: Receiver<Command>, retire: SyncSender<u64>, wake: ClientRuntimeNotifier) {
    let mut launches = HashMap::<u64, ObservedLaunch>::new();
    let mut scan_failed = false;
    let mut next_scan = Instant::now() + INTERVAL;
    loop {
        match receiver.recv_timeout(next_scan.saturating_duration_since(Instant::now())) {
            Ok(Command::Add(id, activity)) => {
                launches.insert(
                    id,
                    ObservedLaunch {
                        activity,
                        absent: 0,
                    },
                );
            }
            Ok(Command::Remove(id)) => {
                launches.remove(&id);
            }
            Ok(Command::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if Instant::now() < next_scan {
            continue;
        }
        next_scan = Instant::now() + INTERVAL;
        if launches.values().all(|launch| launch.activity.busy()) {
            continue;
        }
        let present = match descendants(Path::new("/proc"), rustix::process::geteuid().as_raw()) {
            Ok(present) => {
                scan_failed = false;
                present
            }
            Err(error) => {
                if !scan_failed {
                    tracing::warn!(%error, "could not inspect launch descendants; retaining launch resources");
                }
                scan_failed = true;
                for launch in launches.values_mut() {
                    launch.observe(true);
                }
                continue;
            }
        };
        for (&id, launch) in &mut launches {
            if launch
                .observe(present.retains(id, launch.activity.started.get().copied().unwrap_or(0)))
                && retire.try_send(id).is_ok()
            {
                let _ = wake.notify();
            }
        }
    }
}

impl ObservedLaunch {
    fn observe(&mut self, descendant_present: bool) -> bool {
        self.absent = if self.activity.busy() || descendant_present {
            0
        } else {
            self.absent.saturating_add(1)
        };
        // Require two separated, complete observations. An admitted connection
        // also invalidates queued retirement before the host can remove its socket.
        let ready = self.absent >= 2;
        self.activity
            .retirement_ready
            .store(ready, Ordering::Release);
        ready
    }
}

#[derive(Default)]
struct ProcessSnapshot {
    present: HashSet<u64>,
    unreadable_since: Vec<u64>,
}
impl ProcessSnapshot {
    fn retains(&self, id: u64, launch_started: u64) -> bool {
        self.present.contains(&id)
            || self
                .unreadable_since
                .iter()
                .any(|started| *started >= launch_started)
    }
}

fn process_start(process: &Path) -> io::Result<u64> {
    let stat = fs::read_to_string(process.join("stat"))?;
    let started = stat
        .rsplit_once(')')
        .and_then(|(_, fields)| fields.split_whitespace().nth(19))
        .and_then(|ticks| ticks.parse().ok());
    started.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing process start time"))
}

fn descendants(proc: &Path, uid: u32) -> io::Result<ProcessSnapshot> {
    let prefix = format!("{CONTEXT_ENV}={}:", std::process::id());
    let mut snapshot = ProcessSnapshot::default();
    for entry in fs::read_dir(proc)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
            .is_none()
        {
            continue;
        }
        let result = (|| -> io::Result<()> {
            let status = fs::read_to_string(entry.path().join("status"))?;
            let effective_uid = status
                .lines()
                .find_map(|line| line.strip_prefix("Uid:"))
                .and_then(|ids| ids.split_whitespace().nth(1))
                .and_then(|id| id.parse::<u32>().ok())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing process UID"))?;
            if effective_uid != uid {
                return Ok(());
            }
            let environment = match fs::read(entry.path().join("environ")) {
                Ok(environment) => environment,
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    snapshot
                        .unreadable_since
                        .push(process_start(&entry.path())?);
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            for value in environment.split(|byte| *byte == 0) {
                if let Some(id) = value
                    .strip_prefix(prefix.as_bytes())
                    .and_then(|id| std::str::from_utf8(id).ok())
                    .and_then(|id| u64::from_str_radix(id, 16).ok())
                {
                    snapshot.present.insert(id);
                }
            }
            Ok(())
        })();
        match result {
            Ok(()) => {}
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as ProcessCommand;

    #[test]
    fn retirement_requires_complete_idle_observations_and_invalidates_stale_events() {
        let activity = LaunchActivity::default();
        let mut launch = ObservedLaunch {
            activity: activity.clone(),
            absent: 0,
        };
        activity.root_alive.store(true, Ordering::Release);
        assert!(!launch.observe(false));
        activity.root_alive.store(false, Ordering::Release);
        assert!(!launch.observe(true));
        assert!(!launch.observe(false));
        assert!(launch.observe(false));
        let connection = activity.connect();
        connection.disconnect();
        assert!(!activity.retirement_ready());
        assert!(!launch.observe(true));
        assert!(!launch.observe(false));
        assert!(launch.observe(false));
    }

    #[test]
    fn owner_drop_retires_prepared_work_and_notifies_policy_once() {
        let notifications = Arc::new(AtomicUsize::new(0));
        let observed = notifications.clone();
        let owner = LaunchOwner::new(move || {
            observed.fetch_add(1, Ordering::Relaxed);
        });
        let lifetime = owner.lifetime();
        assert!(!lifetime.is_retired());
        drop(owner);
        assert!(lifetime.is_retired());
        assert_eq!(notifications.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn monitor_keeps_delayed_descendant_after_parent_exit_then_retires() {
        let directory = tempfile::tempdir().expect("descendant fixture");
        let stop = directory.path().join("stop");
        let ready = directory.path().join("ready");
        // The orphan inherits identity across exec. Bounded lifetime also cleans
        // it up if an assertion fails before the stop file is written.
        let status = ProcessCommand::new("sh")
            .args(["-c", "sh -c 'touch \"$2\"; n=0; while [ ! -e \"$1\" ] && [ $n -lt 100 ]; do sleep 0.1; n=$((n+1)); done' child \"$1\" \"$2\" &", "parent"])
            .args([&stop, &ready])
            .env(CONTEXT_ENV, context(0x1234))
            .status().expect("spawn launcher");
        assert!(status.success());
        let deadline = Instant::now() + Duration::from_secs(2);
        while !ready.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(ready.exists());
        let (wake, _source) = crate::host::client_runtime_notifier().expect("wake");
        let monitor = LaunchMonitor::new(wake).expect("monitor");
        monitor.add(0x1234, LaunchActivity::default());
        assert!(matches!(
            monitor.retired.recv_timeout(Duration::from_millis(2500)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        fs::write(&stop, []).expect("release descendant");
        assert_eq!(
            monitor
                .retired
                .recv_timeout(Duration::from_secs(5))
                .expect("retire after descendant exit"),
            0x1234
        );
        monitor.remove(0x1234);
    }

    #[test]
    fn protected_processes_only_retain_launches_they_could_descend_from() {
        let snapshot = ProcessSnapshot {
            present: HashSet::from([7]),
            unreadable_since: vec![100],
        };
        assert!(snapshot.retains(7, 200));
        assert!(snapshot.retains(8, 99));
        assert!(snapshot.retains(8, 100));
        assert!(!snapshot.retains(8, 101));
    }

    #[test]
    fn disconnected_clients_release_activity_even_if_client_data_is_retained() {
        let activity = LaunchActivity::default();
        let connection = activity.connect();
        assert!(activity.busy());
        connection.disconnect();
        assert!(!activity.busy());
        drop(connection);
        assert!(!activity.busy());
    }
    #[test]
    fn process_scan_matches_exact_inherited_context_and_ignores_vanished_processes() {
        let proc = tempfile::tempdir().expect("proc fixture");
        fs::create_dir(proc.path().join("101")).expect("process");
        let uid = rustix::process::geteuid().as_raw();
        fs::write(
            proc.path().join("101/status"),
            format!("Uid: {uid} {uid} {uid} {uid}\n"),
        )
        .expect("process status");
        fs::write(
            proc.path().join("101/environ"),
            format!("OTHER=value\0{CONTEXT_ENV}={}\0", context(7)),
        )
        .expect("environment");
        fs::create_dir(proc.path().join("102")).expect("vanished process");
        assert_eq!(
            descendants(proc.path(), rustix::process::geteuid().as_raw())
                .expect("scan")
                .present,
            HashSet::from([7])
        );
        fs::remove_file(proc.path().join("101/environ")).expect("exit");
        assert!(
            descendants(proc.path(), rustix::process::geteuid().as_raw())
                .expect("scan after exit")
                .present
                .is_empty()
        );
    }
}
