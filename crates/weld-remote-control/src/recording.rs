//! Session-owned recording leases retain their original occupant's View grant.

use super::{GrantState, RemoteControlClient, ViewPermission};
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    fs::File,
    io::BufReader,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use weld_recording::{
    Clip, FrameOptions, IDLE_RETENTION_MS, Image, Info, Inspection, SheetOptions, Status, Timeline,
    Video, VideoFile,
};

const IDLE_LEASE: Duration = Duration::from_millis(IDLE_RETENTION_MS as u64);
const MAX_RECORDINGS: usize = 4;

struct Entry {
    permission: ViewPermission,
    live: Arc<AtomicBool>,
    expires: Instant,
    info: Info,
    timeline: Timeline,
    clip: Option<Arc<Clip>>,
    video: Arc<Mutex<Option<VideoFile>>>,
}
impl Drop for Entry {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
    }
}

#[derive(Clone, Default)]
pub(super) struct Archive(Arc<Mutex<HashMap<String, Entry>>>, Arc<Condvar>);
impl Archive {
    pub fn ensure_capacity(&self) -> Result<()> {
        self.cleanup(Instant::now());
        ensure!(
            self.0
                .lock()
                .map_err(|_| anyhow::anyhow!("recording archive unavailable"))?
                .len()
                < MAX_RECORDINGS,
            "recording capacity reached; release an existing recording"
        );
        Ok(())
    }
    pub fn insert(&self, grant: Arc<GrantState>, info: Info, timeline: Timeline) -> Result<()> {
        let mut entries = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("recording archive unavailable"))?;
        ensure!(entries.len() < MAX_RECORDINGS, "recording capacity reached");
        entries.insert(
            info.id.clone(),
            Entry {
                permission: ViewPermission(grant),
                live: Arc::new(AtomicBool::new(true)),
                expires: Instant::now() + IDLE_LEASE,
                info,
                timeline,
                clip: None,
                video: Arc::new(Mutex::new(None)),
            },
        );
        Ok(())
    }
    pub fn active(&self, id: &str) -> bool {
        self.0.lock().ok().is_some_and(|entries| {
            entries.get(id).is_some_and(|entry| {
                entry.permission.validate().is_ok() && entry.expires > Instant::now()
            })
        })
    }
    pub fn update(&self, info: Info, clip: Option<Clip>) {
        self.update_at(info, clip, Instant::now());
    }
    fn update_at(&self, info: Info, clip: Option<Clip>, now: Instant) {
        if let Ok(mut entries) = self.0.lock()
            && let Some(entry) = entries.get_mut(&info.id)
        {
            entry.info = info;
            if let Some(clip) = clip {
                entry.expires = now + IDLE_LEASE;
                entry.clip = Some(Arc::new(clip));
                self.1.notify_all();
            }
        }
    }
    pub fn fail(&self, id: &str, error: String) {
        if let Ok(mut entries) = self.0.lock()
            && let Some(entry) = entries.get_mut(id)
        {
            entry.expires = Instant::now() + IDLE_LEASE;
            entry.timeline = Timeline::default();
            entry.info.status = Status::Failed;
            entry.info.error = Some(error);
            self.1.notify_all();
        }
    }
    pub fn cleanup(&self, now: Instant) {
        if let Ok(mut entries) = self.0.lock() {
            let previous = entries.len();
            entries.retain(|_, entry| entry.expires > now && entry.permission.validate().is_ok());
            if previous != entries.len() {
                self.1.notify_all();
            }
        }
    }
    pub fn next_deadline(&self) -> Option<Instant> {
        self.0
            .lock()
            .ok()?
            .values()
            .map(|entry| entry.expires)
            .min()
    }
    fn read<T>(&self, id: &str, read: impl FnOnce(&Entry) -> Result<T>) -> Result<T> {
        let mut entries = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("recording archive unavailable"))?;
        let entry = entries
            .get_mut(id)
            .context("recording unavailable or expired")?;
        ensure!(entry.expires > Instant::now(), "recording expired");
        entry.permission.validate()?;
        entry.expires = Instant::now() + IDLE_LEASE;
        read(entry)
    }
}

fn run_inspection(
    clip: &Clip,
    request: Inspection,
    validate: &dyn Fn() -> Result<()>,
) -> Result<File> {
    let (manifest, spool) = clip.inspection_files(request)?;
    validate()?;
    weld_media_process::inspect(manifest, spool, validate)
}

impl RemoteControlClient {
    pub fn recording_cursor(&self, id: &str, include_cursor: bool) -> Result<Info> {
        let control = self
            .recordings
            .read(id, |entry| Ok(entry.permission.0.id.clone()))?;
        match self.request(
            &control,
            crate::Operation::RecordingCursor {
                recording: id.into(),
                include_cursor,
            },
        )? {
            crate::Reply::Recording(info) => Ok(info),
            _ => anyhow::bail!("cursor update returned unexpected work"),
        }
    }

    pub fn wait_recording(&self, id: &str, timeout: Duration) -> Result<Info> {
        let deadline = Instant::now() + timeout;
        let mut entries = self
            .recordings
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("recording archive unavailable"))?;
        loop {
            let entry = entries
                .get_mut(id)
                .context("recording released or expired")?;
            entry.permission.validate()?;
            ensure!(entry.expires > Instant::now(), "recording expired");
            entry.expires = Instant::now() + IDLE_LEASE;
            if !matches!(entry.info.status, Status::Recording) {
                return Ok(entry.info.clone());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            ensure!(
                !remaining.is_zero(),
                "recording wait timed out; inspect its ID for status"
            );
            (entries, _) = self
                .recordings
                .1
                .wait_timeout(entries, remaining)
                .map_err(|_| anyhow::anyhow!("recording archive unavailable"))?;
        }
    }
    pub fn recording_info(
        &self,
        id: &str,
        include_frames: bool,
        include_events: bool,
    ) -> Result<Info> {
        self.recordings.read(id, |entry| {
            let mut info = entry.info.summary();
            if include_frames {
                info.frames = match &entry.clip {
                    Some(clip) => clip.info.frames.clone(),
                    None => entry.timeline.frames()?,
                };
            }
            if include_events {
                info.events = match &entry.clip {
                    Some(clip) => clip.info.events.clone(),
                    None => entry.timeline.events()?,
                };
            }
            Ok(info)
        })
    }
    fn inspect_recording<T>(
        &self,
        id: &str,
        inspect: impl FnOnce(&Clip, &dyn Fn() -> Result<()>) -> Result<T>,
    ) -> Result<T> {
        let (clip, permission, live) = self.recordings.read(id, |entry| {
            Ok((
                entry.clip.clone().context("recording is not complete")?,
                entry.permission.clone(),
                entry.live.clone(),
            ))
        })?;
        let validate = || {
            ensure!(
                live.load(Ordering::Acquire),
                "recording released or expired"
            );
            permission.validate()
        };
        validate()?;
        let result = inspect(&clip, &validate)?;
        validate()?;
        Ok(result)
    }
    pub fn recording_frame(&self, id: &str, options: FrameOptions) -> Result<Image> {
        self.inspect_recording(id, |clip, validate| {
            let file = run_inspection(clip, Inspection::Frame(options), validate)?;
            Ok(serde_json::from_reader(BufReader::new(file))?)
        })
    }
    pub fn recording_sheet(&self, id: &str, options: SheetOptions) -> Result<Image> {
        self.inspect_recording(id, |clip, validate| {
            let file = run_inspection(clip, Inspection::Sheet(options), validate)?;
            Ok(serde_json::from_reader(BufReader::new(file))?)
        })
    }
    pub fn recording_video(&self, id: &str, offset: u64) -> Result<Video> {
        let cache = self.recordings.read(id, |entry| Ok(entry.video.clone()))?;
        self.inspect_recording(id, |clip, validate| {
            let mut cache = cache
                .lock()
                .map_err(|_| anyhow::anyhow!("recording export unavailable"))?;
            if cache.is_none() {
                *cache = Some(run_inspection(clip, Inspection::Video, validate)?.into());
            }
            cache
                .as_ref()
                .context("recording export unavailable")?
                .chunk(offset)
        })
    }
    pub fn recording_release(&self, id: &str) -> Result<()> {
        self.recordings
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("recording archive unavailable"))?
            .remove(id)
            .context("recording unavailable")?;
        self.recordings.1.notify_all();
        (self.wake)();
        Ok(())
    }
}
