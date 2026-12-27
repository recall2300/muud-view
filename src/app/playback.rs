//! Playing the current file when it is a video. The first frame comes from
//! the loader like any picture; once it is on screen a [`Player`] takes over
//! and its frames are drawn in the picture's place.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};

use super::*;
use crate::core::keymap::Cmd;
use crate::core::reading::ReadingMode;
use crate::core::video::{clock, fit_within, is_video};
use crate::platform::video::{Player, State};

/// Seconds moved by the seek keys.
const SEEK: f64 = 5.0;
const VOLUME_STEP: f32 = 0.1;

pub(crate) struct Playback {
    path: PathBuf,
    player: Player,
    texture: Option<TextureHandle>,
    /// The frame on screen, for copying it.
    frame: Option<Arc<ColorImage>>,
    pub state: State,
    /// Pausing takes effect on the player's thread a moment later.
    pub paused: bool,
    error_shown: bool,
}

impl Playback {
    /// Sound or picture is still running.
    pub fn running(&self) -> bool {
        !self.paused && !self.state.ended && self.state.error.is_none()
    }

    /// Position as a fraction of the length.
    pub fn fraction(&self) -> f32 {
        if self.state.duration > 0.0 {
            (self.state.position / self.state.duration).clamp(0.0, 1.0) as f32
        } else {
            0.0
        }
    }

    pub fn clock(&self) -> String {
        let t = |s: f64| clock(Duration::from_secs_f64(s.max(0.0)));
        format!("{} / {}", t(self.state.position), t(self.state.duration))
    }
}

/// Commands that work on the picture file itself and make no sense for a
/// video.
pub(super) fn pictures_only(cmd: Cmd) -> bool {
    matches!(
        cmd,
        Cmd::ShareCopy
            | Cmd::CopyVisible
            | Cmd::SetWallpaper
            | Cmd::Print
            | Cmd::SaveRotation
            | Cmd::PixelInfo
            | Cmd::Compare
            | Cmd::CompareMode
    )
}

/// Commands during which nobody may hold the file open.
pub(super) fn needs_file_free(cmd: Cmd) -> bool {
    matches!(cmd, Cmd::Trash | Cmd::MoveToFolder(_) | Cmd::Undo)
}

impl MuudApp {
    pub(crate) fn current_is_video(&self) -> bool {
        self.lib.current().is_some_and(|p| is_video(p))
    }

    /// The file that should be playing now, with its size on screen.
    fn playable(&self) -> Option<(PathBuf, [usize; 2], bool)> {
        let cur = self.lib.current()?;
        let d = self.lib.current_decoded()?;
        let normal = !self.grid && self.compare.is_none() && self.reading == ReadingMode::Single;
        let pack = d.video.as_ref()?.pack;
        (normal && self.shown.as_ref() == Some(cur) && !self.lib.is_rapid())
            .then(|| (cur.clone(), [d.width as usize, d.height as usize], pack))
    }

    /// Starts, stops and feeds playback; once per frame.
    pub(super) fn update_playback(&mut self, ctx: &egui::Context) {
        let wanted = self.playable();
        if self.playback.as_ref().map(|p| &p.path) != wanted.as_ref().map(|w| &w.0) {
            self.playback = wanted.map(|(path, size, pack)| Playback {
                player: Player::open(
                    &path,
                    pack,
                    ctx.clone(),
                    fit_within(size, self.lib.loader().screen_size()),
                    self.settings.volume,
                    self.settings.muted,
                ),
                path,
                texture: None,
                frame: None,
                state: State::default(),
                paused: false,
                error_shown: false,
            });
        }
        let Some(p) = &mut self.playback else {
            return;
        };
        p.state = p.player.state();
        if let Some(img) = p.player.take_frame() {
            let img = Arc::new(img);
            // No mipmaps: they would be made again for every frame.
            let opts = TextureOptions::LINEAR;
            match &mut p.texture {
                Some(t) => t.set(img.clone(), opts),
                None => p.texture = Some(ctx.load_texture("video", img.clone(), opts)),
            }
            p.frame = Some(img);
        }
        let error = p.state.error.clone().filter(|_| !p.error_shown);
        if let Some(e) = error {
            p.error_shown = true;
            self.notify(format!("CANNOT PLAY · {e}"));
        }
    }

    /// The video frame to draw instead of the picture at `path`.
    pub(crate) fn video_texture(&self, path: &Path) -> Option<egui::TextureId> {
        let p = self.playback.as_ref().filter(|p| p.path == path)?;
        p.texture.as_ref().map(TextureHandle::id)
    }

    /// The video frame on screen.
    pub(crate) fn video_frame(&self) -> Option<Arc<ColorImage>> {
        self.playback.as_ref()?.frame.clone()
    }

    /// Asks for frames as large as they are drawn: the screen normally, the
    /// video's own size when zoomed in past that.
    pub(crate) fn fit_video(&mut self, native: [usize; 2], drawn: f32) {
        let screen = fit_within(native, self.lib.loader().screen_size());
        let limit = self.lib.loader().max_texture_side();
        if let Some(p) = &mut self.playback {
            let long = screen[0].max(screen[1]) as f32;
            p.player.set_size(if drawn > long * 1.02 {
                fit_within(native, [limit, limit])
            } else {
                screen
            });
        }
    }

    /// Stops playback and waits until the file is free.
    pub(crate) fn release_video(&mut self) {
        if let Some(p) = self.playback.take() {
            p.player.close();
        }
    }

    pub(crate) fn seek_video(&mut self, seconds: f64) {
        if let Some(p) = &mut self.playback {
            let t = seconds.clamp(0.0, p.state.duration);
            // Shown at once; the player follows.
            p.state.position = t;
            p.player.seek(t);
        }
    }

    /// Runs a playback command. Without a video only the volume changes.
    pub(super) fn video_command(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::PlayPause => {
                if let Some(p) = &mut self.playback {
                    if p.state.ended {
                        // From the start again.
                        p.player.seek(0.0);
                        p.paused = false;
                    } else {
                        p.paused = !p.paused;
                    }
                    if p.paused {
                        p.player.pause();
                    } else {
                        p.player.play();
                    }
                }
            }
            Cmd::SeekForward | Cmd::SeekBack => {
                if let Some(at) = self.playback.as_ref().map(|p| p.state.position) {
                    let d = if cmd == Cmd::SeekForward { SEEK } else { -SEEK };
                    self.seek_video(at + d);
                }
            }
            Cmd::VolumeUp | Cmd::VolumeDown | Cmd::Mute => {
                if cmd == Cmd::Mute {
                    self.settings.muted = !self.settings.muted;
                } else {
                    let d = if cmd == Cmd::VolumeUp {
                        VOLUME_STEP
                    } else {
                        -VOLUME_STEP
                    };
                    // Whole tenths, so repeated steps end exactly at 0 and 1.
                    let v = ((self.settings.volume + d) * 10.0).round() / 10.0;
                    self.settings.volume = v.clamp(0.0, 1.0);
                    self.settings.muted = false;
                }
                let (v, m) = (self.settings.volume, self.settings.muted);
                if let Some(p) = &self.playback {
                    p.player.set_volume(v, m);
                }
                self.notify(if m {
                    "MUTED".to_string()
                } else {
                    format!("VOLUME · {:.0}%", v * 100.0)
                });
            }
            _ => {}
        }
    }
}
