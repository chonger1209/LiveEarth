//! Optional desktop screenshot harness. Compiled only with the acceptance feature.
use super::{App, CaptureMode, settings, widgets};
use anyhow::{Result, ensure};
use eframe::egui;
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(clap::Args)]
pub(super) struct Options {
    #[arg(long, requires = "data_dir", conflicts_with = "startup")]
    smoke_screenshot: Option<PathBuf>,
    #[arg(long, default_value = "latest")]
    smoke_view: String,
    #[arg(long)]
    smoke_compact: bool,
}

impl Options {
    pub(super) fn window_size(&self, data: &Path) -> Result<[f32; 2]> {
        if self.smoke_screenshot.is_some() {
            ensure!(
                !settings::load(data).0.automatic,
                "截图验收请使用关闭定时的独立数据目录"
            );
        }
        Ok(if self.smoke_compact {
            widgets::MIN_WINDOW
        } else {
            widgets::DEFAULT_WINDOW
        })
    }

    pub(super) fn prepare(self, mut app: App) -> App {
        if let Some(path) = self.smoke_screenshot {
            app.guide_open = false;
            match self.smoke_view.as_str() {
                "history" => app.mode = CaptureMode::History,
                "settings" => app.settings_open = true,
                "about" => app.about_open = true,
                _ => {}
            }
            app.smoke = Some(Screenshot {
                path,
                started: Instant::now(),
                requested: false,
            });
        }
        app
    }
}

pub(super) struct Screenshot {
    path: PathBuf,
    started: Instant,
    requested: bool,
}
impl Screenshot {
    pub(super) fn capture(&mut self, ctx: &egui::Context, busy: bool) -> Option<Result<()>> {
        if !busy && !self.requested && self.started.elapsed() > Duration::from_secs(3) {
            self.requested = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
        }
        let shot = ctx.input(|i| {
            i.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        })?;
        Some(self.save(&shot))
    }

    fn save(&self, shot: &egui::ColorImage) -> Result<()> {
        let bytes: Vec<u8> = shot.pixels.iter().flat_map(|p| p.to_array()).collect();
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        image::save_buffer(
            &self.path,
            &bytes,
            shot.size[0] as u32,
            shot.size[1] as u32,
            image::ColorType::Rgba8,
        )?;
        Ok(())
    }
}
