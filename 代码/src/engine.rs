use crate::{
    domain::{Observation, Stop, TILE},
    imaging::{Assembly, decode},
    net::{Source, SourceDataError, status_is},
    storage,
};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    io::Cursor,
    path::{Path, PathBuf},
};
use tokio::task::JoinSet;

#[derive(Clone)]
pub enum Selection {
    Latest(u32),
    History(Vec<Observation>),
}
#[derive(Clone, Debug)]
pub enum Notice {
    Stage(Phase),
    Frame(Observation),
    Tiles {
        done: usize,
        total: usize,
    },
    Progress {
        report: Report,
        missing: Option<Observation>,
    },
    WallpaperUpdated,
    Pruned,
    ArchiveMode {
        degraded: bool,
    },
    SourceSwitched,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Checking,
    Downloading,
    Saving,
    Reading,
    Wallpaper,
}
impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Checking => "检查最新影像",
            Self::Downloading => "下载与拼接影像",
            Self::Saving => "压缩并保存原图",
            Self::Reading => "读取并校验原图",
            Self::Wallpaper => "生成并应用壁纸",
        }
    }
}
#[derive(Clone, Default, Debug, Serialize)]
pub struct Report {
    pub planned: usize,
    pub saved: usize,
    pub existed: usize,
    pub missing: usize,
    pub last: Option<PathBuf>,
}

pub async fn run(
    source: Source,
    selection: Selection,
    directory: &Path,
    refresh: bool,
    stop: &Stop,
    notify: &(dyn Fn(Notice) + Sync),
) -> Result<Report> {
    run_as(
        source,
        selection,
        directory,
        refresh,
        storage::ArchiveFormat::Webp,
        stop,
        notify,
    )
    .await
}
pub async fn run_as(
    source: Source,
    selection: Selection,
    directory: &Path,
    refresh: bool,
    format: storage::ArchiveFormat,
    stop: &Stop,
    notify: &(dyn Fn(Notice) + Sync),
) -> Result<Report> {
    let (report, _) = capture(source, selection, directory, refresh, format, stop, notify).await?;
    Ok(report)
}

pub(crate) async fn capture(
    source: Source,
    selection: Selection,
    directory: &Path,
    refresh: bool,
    format: storage::ArchiveFormat,
    stop: &Stop,
    notify: &(dyn Fn(Notice) + Sync),
) -> Result<(Report, Option<storage::Verified>)> {
    let _lease = storage::lock_for_capture(directory, stop).await?;
    if let Some(degraded) = crate::archive_index::begin_batch(directory, stop)? {
        notify(Notice::ArchiveMode { degraded });
    }
    // Check destination before any download.
    tempfile::NamedTempFile::new_in(directory).context("照片目录不可写")?;
    let on_switch = || notify(Notice::SourceSwitched);
    let frames = match selection {
        Selection::Latest(grid) => {
            notify(Notice::Stage(Phase::Checking));
            let (observation, _) = source
                .request(stop, on_switch, async |endpoint| {
                    endpoint.latest(grid, stop).await
                })
                .await?;
            vec![observation]
        }
        Selection::History(frames) => frames,
    };
    ensure!(
        !frames.is_empty() && frames.len() <= 10000,
        "任务帧数须为 1–10000"
    );
    let mut report = Report {
        planned: frames.len(),
        ..Default::default()
    };
    let mut reused = None;
    for (index, observation) in frames.into_iter().enumerate() {
        stop.check()?;
        observation.validate()?;
        notify(Notice::Frame(observation.clone()));
        let saved = if !refresh
            && let Some((path, verified)) = storage::find_verified(directory, &observation, stop)?
        {
            // Retain only the final frame. Never hold a previous canvas during a download.
            if index + 1 == report.planned {
                reused = Some(verified);
            }
            storage::Saved {
                path,
                existing: true,
            }
        } else {
            notify(Notice::Stage(Phase::Downloading));
            let fetched = source
                .request(stop, on_switch, async |endpoint| {
                    fetch_frame(endpoint, observation.clone(), stop, notify).await
                })
                .await;
            let (frame, origin) = match fetched {
                Ok(value) => value,
                Err(error) if status_is(&error, 404) => {
                    report.missing += 1;
                    notify(Notice::Progress {
                        report: report.clone(),
                        missing: Some(observation),
                    });
                    continue;
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("剩余 {} 张未完成，已存照片保留", report.planned - index)
                    });
                }
            };
            notify(Notice::Stage(Phase::Saving));
            storage::save_from(directory, &frame, format, origin, stop)?
        };
        if saved.existing {
            report.existed += 1;
        } else {
            report.saved += 1;
        }
        report.last = Some(saved.path);
        notify(Notice::Progress {
            report: report.clone(),
            missing: None,
        });
    }
    if let Some(degraded) = crate::archive_index::take_mode_change() {
        notify(Notice::ArchiveMode { degraded });
    }
    stop.check()?;
    Ok((report, reused))
}

async fn fetch_frame(
    source: &Source,
    observation: Observation,
    stop: &Stop,
    notify: &(dyn Fn(Notice) + Sync),
) -> Result<crate::imaging::Frame> {
    let count = (observation.grid * observation.grid) as usize;
    let mut assembly = Assembly::new(observation.clone())?;
    let mut workers = JoinSet::new();
    let mut next = 0;
    let mut completed = 0;
    loop {
        while workers.len() < 4 && next < count {
            let x = next as u32 % observation.grid;
            let y = next as u32 / observation.grid;
            let source = source.clone();
            let frame = observation.clone();
            let stop = stop.clone();
            workers.spawn(async move {
                Ok::<_, anyhow::Error>((x, y, source.tile(&frame, x, y, &stop).await?))
            });
            next += 1;
        }
        let Some(result) = workers.join_next().await else {
            break;
        };
        let (x, y, bytes) = match result.context("下载工作任务异常").and_then(|result| result)
        {
            Ok(tile) => tile,
            Err(error) => {
                workers.shutdown().await;
                return Err(error);
            }
        };
        stop.check()?;
        let tile = decode(Cursor::new(bytes), TILE)
            .context(SourceDataError("源站分片图像无效"))
            .with_context(|| format!("分片 ({x},{y}) 校验失败"))?;
        assembly
            .insert(x, y, tile, stop)
            .context(SourceDataError("源站分片尺寸或色彩不一致"))?;
        completed += 1;
        notify(Notice::Tiles {
            done: completed,
            total: count,
        });
    }
    stop.check()?;
    assembly.finish()
}
