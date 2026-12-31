use crate::{
    desktop,
    domain::{Observation, Stop},
    engine::{self, Notice, Phase, Report, Selection},
    imaging, journal,
    net::{HttpFailure, Source, SourceDataError},
    settings::{self, Preferences},
    storage,
};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        mpsc::{self, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

mod scheduler;
use scheduler::Scheduler;

#[derive(Clone)]
pub struct Preview {
    pub pixels: image::RgbImage,
    pub observation: Observation,
    pub path: PathBuf,
    pub bytes: u64,
    pub format: String,
}
#[derive(Clone)]
pub struct Feedback {
    pub message: String,
    pub error: bool,
    pub at: Instant,
}
#[derive(Clone)]
pub struct Snapshot {
    pub preferences: Option<Preferences>,
    pub enabled: bool,
    pub busy: bool,
    pub exiting: bool,
    pub exited: bool,
    pub status: String,
    pub error: bool,
    pub phase: Phase,
    pub retrying: bool,
    pub saved: u64,
    pub missing: usize,
    pub next_check: Option<DateTime<Utc>>,
    pub last_check: Option<DateTime<Utc>>,
    pub last_success: Option<DateTime<Utc>>,
    pub preview: Option<Arc<Preview>>,
    pub logs: Arc<VecDeque<String>>,
    pub feedback: Option<Feedback>,
    pub log_error: Option<String>,
}
impl Default for Snapshot {
    fn default() -> Self {
        Self {
            preferences: None,
            enabled: false,
            busy: false,
            exiting: false,
            exited: false,
            status: "就绪".into(),
            error: false,
            phase: Phase::default(),
            retrying: false,
            saved: 0,
            missing: 0,
            next_check: None,
            last_check: None,
            last_success: None,
            preview: None,
            logs: Arc::default(),
            feedback: None,
            log_error: None,
        }
    }
}
impl Snapshot {
    pub fn accepts_commands(&self) -> bool {
        !self.exiting && !self.exited
    }
    pub fn can_configure_capture(&self) -> bool {
        self.accepts_commands() && !self.enabled && !self.busy
    }
    pub fn activity_text(&self) -> &str {
        if self.exiting {
            "正在退出"
        } else if self.exited {
            "后台已停止，请重启程序"
        } else {
            match self.activity() {
                Activity::Working => &self.status,
                Activity::Retrying => "等待重试",
                Activity::Waiting => "定时抓取中",
                Activity::Stopped => "已停止",
            }
        }
    }
    pub fn activity(&self) -> Activity {
        if self.busy {
            Activity::Working
        } else if self.enabled && self.retrying {
            Activity::Retrying
        } else if self.enabled {
            Activity::Waiting
        } else {
            Activity::Stopped
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activity {
    Stopped,
    Waiting,
    Working,
    Retrying,
}
fn capture_editable(enabled: bool, busy: bool, exiting: bool) -> bool {
    !enabled && !busy && !exiting
}
pub enum AfterSave {
    Start,
    Capture(Selection, bool),
}
pub struct ConfigReply {
    pub preferences: Preferences,
    pub error: Option<String>,
}
pub enum Command {
    Configure(Preferences, Option<AfterSave>, Sender<ConfigReply>),
    Capture(Selection, bool),
    SetEnabled(bool),
    Toggle,
    CheckNow,
    Cancel,
    Resume,
    Record(String, bool),
    Shutdown,
}
#[derive(Clone)]
struct Batch {
    report: Report,
    observation: Option<Observation>,
    wallpaper_updated: bool,
    pruned: usize,
    started: Instant,
}
impl Default for Batch {
    fn default() -> Self {
        Self {
            report: Report::default(),
            observation: None,
            wallpaper_updated: false,
            pruned: 0,
            started: Instant::now(),
        }
    }
}
impl Batch {
    fn summary(&self, result: &str, today: Option<u64>) -> String {
        let time = self.observation.as_ref().map_or(String::new(), |o| {
            format!("｜影像 {} UTC", o.time.format("%m-%d %H:%M"))
        });
        let today = today.map_or_else(|| "不可用".into(), |total| total.to_string());
        let counts = journal::counts(self.report.saved, &today, self.report.missing);
        format!(
            "{result}{time}{counts}{}{}｜耗时 {:.1} 秒",
            if self.wallpaper_updated {
                "｜壁纸已更新"
            } else {
                ""
            },
            if self.pruned > 0 {
                format!("｜清理旧图 {}", self.pruned)
            } else {
                String::new()
            },
            self.started.elapsed().as_secs_f32()
        )
    }
}
#[derive(Default)]
struct Accounting {
    // Product is fixed by this application. Satellite labels can be unknown in history.
    missing: HashSet<(DateTime<Utc>, u32)>,
    batch: Batch,
}
struct Shared {
    value: Mutex<Snapshot>,
    journal: Mutex<journal::DailyLog>,
    accounting: Mutex<Accounting>,
    wake: Arc<dyn Fn() + Send + Sync>,
}
impl Shared {
    fn failed(&self, message: String) {
        let first_failure = {
            let mut s = self.value.lock().unwrap_or_else(|p| p.into_inner());
            let first = !s.exited;
            s.enabled = false;
            s.busy = false;
            s.exited = true;
            s.retrying = false;
            s.next_check = None;
            s.error = true;
            s.status = message.clone();
            s.feedback = Some(Feedback {
                message: message.clone(),
                error: true,
                at: Instant::now(),
            });
            first
        };
        if first_failure {
            self.record(message, true);
        } else {
            (self.wake)();
        }
    }
    fn set_log_directory(&self, directory: &std::path::Path) {
        let mut log = self.journal.lock().unwrap_or_else(|p| p.into_inner());
        if log.directory() != directory {
            log.set_directory(directory.to_path_buf());
        }
    }
    fn edit(&self, f: impl FnOnce(&mut Snapshot)) {
        f(&mut self.value.lock().unwrap_or_else(|p| p.into_inner()));
        (self.wake)();
    }
    fn record(&self, message: impl Into<String>, error: bool) {
        self.record_event(error, None, |_| message.into());
    }
    fn record_batch(&self, batch: &Batch, result: &str, error: bool) {
        self.record_event(error, Some(batch.report.saved), |today| {
            batch.summary(result, today)
        });
    }
    fn record_event(
        &self,
        error: bool,
        saved: Option<usize>,
        message: impl FnOnce(Option<u64>) -> String,
    ) {
        let time = Utc::now();
        let (line, written) = self
            .journal
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .record(time, error, saved, message);
        let failure = written.err().map(|e| format!("日志文件操作失败：{e}"));
        self.edit(|s| {
            let logs = Arc::make_mut(&mut s.logs);
            logs.push_back(line);
            if failure != s.log_error {
                if let Some(e) = &failure {
                    logs.push_back(journal::line(time, e, true));
                } else if s.log_error.is_some() {
                    logs.push_back(journal::line(time, "日志文件写入已恢复", false));
                }
            }
            s.log_error = failure;
            while logs.len() > 300 {
                logs.pop_front();
            }
        });
    }
    fn log(&self, message: impl Into<String>, error: bool) {
        let message = message.into();
        self.record(&message, error);
        self.set_status(message, error);
    }
    fn set_status(&self, message: impl Into<String>, error: bool) {
        self.edit(|s| {
            s.status = message.into();
            s.error = error;
        });
    }
    fn feedback(&self, message: impl Into<String>, error: bool) {
        let message = message.into();
        self.record(&message, error);
        self.edit(|s| {
            s.feedback = Some(Feedback {
                message,
                error,
                at: Instant::now(),
            })
        });
    }
    fn notice(&self, notice: Notice) {
        match notice {
            Notice::Stage(phase) => self.edit(|s| {
                s.phase = phase;
                s.status = phase.label().into();
            }),
            Notice::Frame(observation) => {
                self.accounting
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .batch
                    .observation = Some(observation);
            }
            Notice::Progress { report, missing } => {
                let mut a = self.accounting.lock().unwrap_or_else(|p| p.into_inner());
                let added = report.saved.saturating_sub(a.batch.report.saved);
                a.batch.report = report;
                if let Some(observation) = missing {
                    a.missing.insert((observation.time, observation.grid));
                }
                let gaps = a.missing.len();
                drop(a);
                self.edit(|s| {
                    s.saved += added as u64;
                    s.missing = gaps;
                });
            }
            Notice::Tiles { done, total } => self.edit(|s| {
                s.phase = Phase::Downloading;
                s.status = format!("下载与拼接分片 {done}/{total}");
            }),
            Notice::ArchiveMode { degraded } => self.record(
                if degraded {
                    "目录通知不可用，已降级为每批任务扫描一次，批内复用清单"
                } else {
                    "目录通知已恢复，继续增量维护照片清单"
                },
                false,
            ),
            Notice::SourceSwitched => {
                self.record("京都大学返回 HTTP 403，已切换到旧 NICT 下载地址", false)
            }
            Notice::Pruned => {
                self.accounting
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .batch
                    .pruned += 1;
            }
            Notice::WallpaperUpdated => {
                self.accounting
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .batch
                    .wallpaper_updated = true;
            }
        }
    }
}
#[derive(Default)]
struct Gate {
    enabled: bool,
    apply: bool,
    zoom: u16,
    revision: u64,
    last_applied: Option<(String, u16, (u32, u32))>,
}
#[derive(Clone)]
pub struct Handle {
    tx: Sender<Command>,
    shared: Arc<Shared>,
}
impl Handle {
    pub fn configure(
        &self,
        preferences: Preferences,
        then: Option<AfterSave>,
    ) -> mpsc::Receiver<ConfigReply> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::Configure(preferences, then, tx));
        rx
    }
    pub fn send(&self, command: Command) {
        if let Err(error) = self.tx.send(command) {
            if matches!(error.0, Command::Shutdown) {
                self.shared.edit(|s| {
                    s.enabled = false;
                    s.busy = false;
                    s.exiting = true;
                    s.exited = true;
                });
            } else {
                self.shared
                    .failed("后台已停止，操作未执行；请退出后重启程序".into());
            }
        }
    }
    pub fn snapshot(&self) -> Snapshot {
        self.read(Clone::clone)
    }
    pub(crate) fn read<T>(&self, select: impl FnOnce(&Snapshot) -> T) -> T {
        let state = self.shared.value.lock().unwrap_or_else(|p| p.into_inner());
        select(&state)
    }
}
pub struct Service {
    pub handle: Handle,
    join: Option<JoinHandle<()>>,
}
impl Service {
    pub fn spawn(
        data: PathBuf,
        prefs: Preferences,
        load: Option<PathBuf>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let mut capture = None;
        Self::spawn_with(
            data,
            prefs,
            load,
            wake,
            Box::new(move |job, stop, gate, notify| {
                real_job(&mut capture, job, stop, gate, notify)
            }),
            Timing::default(),
        )
    }
    pub fn shutdown(&mut self) {
        self.handle.send(Command::Shutdown);
        if let Some(join) = self.join.take()
            && join.join().is_err()
        {
            self.handle
                .shared
                .failed("后台调度异常结束，请重新启动程序".into());
        }
    }
}
impl Drop for Service {
    fn drop(&mut self) {
        self.shutdown();
    }
}
struct Job {
    prefs: Preferences,
    data: PathBuf,
    selection: Option<Selection>,
    refresh: bool,
    automatic: bool,
    load: Option<PathBuf>,
}
impl Job {
    fn preload(prefs: Preferences, data: PathBuf, path: PathBuf) -> Self {
        Self {
            prefs,
            data,
            selection: None,
            refresh: false,
            automatic: false,
            load: Some(path),
        }
    }
    fn manual(prefs: Preferences, data: PathBuf, selection: Selection, refresh: bool) -> Self {
        Self {
            prefs,
            data,
            selection: Some(selection),
            refresh,
            automatic: false,
            load: None,
        }
    }
    fn automatic(prefs: Preferences, data: PathBuf) -> Self {
        let selection = Selection::Latest(prefs.grid);
        Self {
            automatic: true,
            ..Self::manual(prefs, data, selection, false)
        }
    }
}
#[derive(Default)]
struct Outcome {
    report: Option<Report>,
    preview: Option<Arc<Preview>>,
    warning: Option<String>,
}
type Runner = Box<
    dyn FnMut(Job, &Stop, &Arc<Mutex<Gate>>, &(dyn Fn(Notice) + Sync)) -> Result<Outcome> + Send,
>;
#[derive(Clone, Copy)]
struct Timing {
    retry: Duration,
    poll: Duration,
    interval_override: Option<Duration>,
}
impl Default for Timing {
    fn default() -> Self {
        Self {
            retry: Duration::from_secs(15),
            poll: Duration::from_millis(100),
            interval_override: None,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fault {
    Transient,
    Storage,
    Permanent,
}
pub(crate) fn classify(error: &anyhow::Error) -> Fault {
    if error.downcast_ref::<SourceDataError>().is_some()
        || storage::is_busy(error)
        || error.is::<DownloadInitError>()
        || error.downcast_ref::<reqwest::Error>().is_some()
        || error
            .downcast_ref::<HttpFailure>()
            .is_some_and(|e| (300..400).contains(&e.0) || e.0 == 429 || e.0 >= 500)
    {
        Fault::Transient
    } else if error.downcast_ref::<std::io::Error>().is_some() {
        Fault::Storage
    } else {
        Fault::Permanent
    }
}
fn accept_settings(
    data: &std::path::Path,
    current: &Preferences,
    mut next: Preferences,
    editable: bool,
) -> Result<Preferences> {
    next.automatic = current.automatic;
    next.last = current.last.clone();
    next.validate()?;
    ensure!(
        !next.capture_differs(current) || editable,
        "请先停止定时抓取，等待当前任务结束后再修改抓取设置"
    );
    if next.photos != current.photos {
        settings::validate_photo_directory(&next.photos)?;
    }
    let startup_change = if next.autostart != current.autostart {
        Some(crate::platform::set_autostart(
            next.autostart,
            &std::env::current_exe()?,
            data,
        )?)
    } else {
        None
    };
    persist_settings(data, &next, startup_change)?;
    Ok(next)
}
fn persist_settings(
    data: &std::path::Path,
    next: &Preferences,
    startup_change: Option<crate::platform::AutostartChange>,
) -> Result<()> {
    if let Err(error) = settings::save(data, next) {
        if let Some(change) = startup_change {
            change
                .rollback()
                .context("配置保存失败，恢复原自启动记录也失败；请检查启动设置")?;
        }
        return Err(error.context("设置保存失败"));
    }
    Ok(())
}

impl Service {
    fn spawn_with(
        data: PathBuf,
        prefs: Preferences,
        load: Option<PathBuf>,
        wake: Arc<dyn Fn() + Send + Sync>,
        runner: Runner,
        timing: Timing,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            value: Mutex::new(Snapshot {
                preferences: Some(prefs.clone()),
                enabled: prefs.automatic,
                busy: load.is_some(),
                ..Snapshot::default()
            }),
            journal: Mutex::new(journal::DailyLog::new(prefs.photos.clone())),
            accounting: Mutex::new(Accounting::default()),
            wake,
        });
        let handle = Handle {
            tx,
            shared: shared.clone(),
        };
        let join = thread::spawn(move || {
            let mut scheduler = Scheduler::new(data, prefs, load, shared, rx, runner, timing);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scheduler.run()))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("后台调度发生异常")));
            scheduler.finish(result);
        });
        Self {
            handle,
            join: Some(join),
        }
    }
}

struct DownloadSession {
    runtime: tokio::runtime::Runtime,
    source: Source,
}

#[derive(Debug)]
struct DownloadInitError;
impl std::fmt::Display for DownloadInitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("初始化下载连接失败")
    }
}

impl DownloadSession {
    fn new() -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        Ok(Self {
            runtime,
            source: Source::new()?,
        })
    }

    fn capture(
        &self,
        job: &Job,
        selection: Selection,
        stop: &Stop,
        notify: &(dyn Fn(Notice) + Sync),
    ) -> Result<(Report, Option<storage::Verified>)> {
        let result = self.runtime.block_on(engine::capture(
            self.source.clone(),
            selection,
            &job.prefs.photos,
            job.refresh,
            storage::ArchiveFormat::Webp,
            stop,
            notify,
        ));
        if let Some(degraded) = crate::archive_index::take_mode_change() {
            notify(Notice::ArchiveMode { degraded });
        }
        result
    }
}

fn real_job(
    session: &mut Option<DownloadSession>,
    mut job: Job,
    stop: &Stop,
    gate: &Arc<Mutex<Gate>>,
    notify: &(dyn Fn(Notice) + Sync),
) -> Result<Outcome> {
    let mut out = Outcome::default();
    let trim_latest = matches!(job.selection, Some(Selection::Latest(_)));
    let (path, reused) = if let Some(selection) = job.selection.take() {
        let session = match session {
            Some(session) => session,
            None => session.insert(DownloadSession::new().context(DownloadInitError)?),
        };
        let (report, reused) = session.capture(&job, selection, stop, notify)?;
        let path = report.last.clone();
        out.report = Some(report);
        (path, reused)
    } else {
        (job.load.take(), None)
    };
    let Some(path) = path else { return Ok(out) };
    notify(Notice::Stage(Phase::Reading));
    let verified = match reused {
        Some(verified) => verified,
        None => storage::load_verified(&path, stop)?,
    };
    if trim_latest && job.prefs.photo_limit > 0 && out.report.as_ref().is_some_and(|r| r.saved > 0)
    {
        let result = storage::trim(
            &job.prefs.photos,
            job.prefs.photo_limit,
            &path,
            stop,
            || notify(Notice::Pruned),
        );
        if let Some(degraded) = crate::archive_index::take_mode_change() {
            notify(Notice::ArchiveMode { degraded });
        }
        if let Err(e) = result {
            stop.check()?;
            out.warning = Some(format!("原图已保存，清理旧图失败：{e:#}"));
        }
    }
    if job.automatic
        && let Err(e) = apply_wallpaper(&job, &verified, stop, gate, notify)
    {
        stop.check()?;
        let previous = out
            .warning
            .take()
            .map_or(String::new(), |w| format!("{w}；"));
        out.warning = Some(format!("{previous}原图已保存，壁纸未更新：{e:#}"));
    }
    out.preview = Some(Arc::new(make_preview(path, verified.frame, stop)?));
    Ok(out)
}

fn apply_wallpaper(
    job: &Job,
    verified: &storage::Verified,
    stop: &Stop,
    gate: &Mutex<Gate>,
    notify: &(dyn Fn(Notice) + Sync),
) -> Result<()> {
    let (zoom, revision) = {
        let g = gate.lock().unwrap_or_else(|p| p.into_inner());
        if !g.enabled || !g.apply {
            return Ok(());
        }
        (g.zoom, g.revision)
    };
    let screen = desktop::primary_size()?;
    let key = (verified.digest.clone(), zoom, screen);
    if gate
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .last_applied
        .as_ref()
        == Some(&key)
    {
        return Ok(());
    }
    notify(Notice::Stage(Phase::Wallpaper));
    let pixels = imaging::compose(&verified.frame, screen.0, screen.1, zoom, stop)?;
    let mut g = gate.lock().unwrap_or_else(|p| p.into_inner());
    if !g.enabled || !g.apply || g.revision != revision {
        return Ok(());
    }
    let bmp = job.data.join("wallpaper-A.bmp");
    storage::write_bmp(&bmp, &pixels, true, stop)?;
    stop.publish(|| desktop::apply(&bmp))
        .context("设置桌面壁纸失败")?;
    g.last_applied = Some(key);
    drop(g);
    notify(Notice::WallpaperUpdated);
    Ok(())
}

fn make_preview(path: PathBuf, frame: imaging::Frame, stop: &Stop) -> Result<Preview> {
    stop.check()?;
    let pixels = image::imageops::thumbnail(frame.pixels(), 1100, 1100);
    stop.check()?;
    Ok(Preview {
        pixels,
        observation: frame.observation().clone(),
        bytes: std::fs::metadata(&path)?.len(),
        format: if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("webp"))
        {
            "WebP 无损"
        } else {
            "PNG"
        }
        .into(),
        path,
    })
}

#[cfg(test)]
mod tests;
