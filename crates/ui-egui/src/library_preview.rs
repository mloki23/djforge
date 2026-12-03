//! The library browser's track previews (cover art and a section-coloured waveform), made on two
//! threads of their own for the rows on screen ([`soundcraft_engine::cmd::library_preview`]): the
//! newest asked first, so the rows scrolled to come in first. A preview is kept while the app
//! runs (the engine keeps it on disk too); a read of the libraries ending (a re-analysis) asks
//! for each again.

use egui::{Color32, ColorImage, Context, TextureHandle};
use soundcraft_engine::cmd::library_preview::{Preview, PreviewJob};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};

/// Threads making previews.
const WORKERS: usize = 2;
/// Asked previews waiting, at most: the oldest are dropped (asked again when shown again).
const MAX_WAITING: usize = 120;
/// Previews kept, at most.
const MAX_KEPT: usize = 2000;
/// Cover art's size (pixels, square).
const COVER_PX: u32 = 72;

/// A preview ready to draw.
pub struct Ready {
    pub peaks: Vec<u8>,
    pub sections: Vec<(f32, f32, String)>,
    pub cover: Option<TextureHandle>,
}

enum Slot {
    Waiting,
    Ready(Ready),
    Failed,
}

/// What a worker sends back: the preview and its cover decoded.
type Made = (String, Result<(Preview, Option<ColorImage>), String>);

struct Shared {
    /// Jobs waiting, newest last.
    jobs: Mutex<Vec<PreviewJob>>,
    wake: Condvar,
    stop: AtomicBool,
}

/// The previews.
#[derive(Default)]
pub struct Previews {
    slots: HashMap<String, Slot>,
    workers: Option<(Arc<Shared>, Receiver<Made>)>,
    /// The libraries were being read when last looked.
    was_loading: bool,
}

impl std::fmt::Debug for Previews {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Previews({} kept)", self.slots.len())
    }
}

impl Drop for Previews {
    fn drop(&mut self) {
        if let Some((shared, _)) = &self.workers {
            shared.stop.store(true, Ordering::Relaxed);
            shared.wake.notify_all();
        }
    }
}

impl Previews {
    /// The preview of `path` when it is ready; else asks for it (`job` makes it) and gives `None`.
    pub fn get(&mut self, ctx: &Context, path: &str, job: impl FnOnce() -> PreviewJob) -> Option<&Ready> {
        if !self.slots.contains_key(path) {
            if self.slots.len() >= MAX_KEPT {
                self.slots.retain(|_, s| matches!(s, Slot::Waiting));
            }
            self.ask(ctx, job());
            self.slots.insert(path.to_string(), Slot::Waiting);
        }
        match self.slots.get(path) {
            Some(Slot::Ready(r)) => Some(r),
            _ => None,
        }
    }

    /// Whether making `path`'s preview failed (an unreadable file).
    pub fn failed(&self, path: &str) -> bool {
        matches!(self.slots.get(path), Some(Slot::Failed))
    }

    /// Takes the previews made since last time (their covers become textures), and forgets them
    /// all when a read of the libraries ends.
    pub fn poll(&mut self, ctx: &Context, library_loading: bool) {
        if self.was_loading && !library_loading {
            self.slots.retain(|_, s| matches!(s, Slot::Waiting));
        }
        self.was_loading = library_loading;
        let Some((_, rx)) = &self.workers else { return };
        let made: Vec<Made> = rx.try_iter().collect();
        for (path, r) in made {
            let slot = match r {
                Ok((p, cover)) => Slot::Ready(Ready {
                    cover: cover.map(|img| ctx.load_texture(format!("cover {path}"), img, egui::TextureOptions::LINEAR)),
                    peaks: p.peaks,
                    sections: p.sections,
                }),
                Err(why) => {
                    log::debug!("{path}: no preview: {why}");
                    Slot::Failed
                }
            };
            // A preview forgotten meanwhile (the libraries read again) is asked for anew.
            if self.slots.contains_key(&path) {
                self.slots.insert(path, slot);
            }
        }
    }

    fn ask(&mut self, ctx: &Context, job: PreviewJob) {
        let (shared, _) = self.workers.get_or_insert_with(|| start(ctx));
        let dropped: Vec<String> = match shared.jobs.lock() {
            Ok(mut jobs) => {
                jobs.push(job);
                let over = jobs.len().saturating_sub(MAX_WAITING);
                jobs.drain(..over).map(|j| j.path().to_string()).collect()
            }
            Err(_) => Vec::new(),
        };
        shared.wake.notify_one();
        for p in dropped {
            self.slots.remove(&p);
        }
    }
}

fn start(ctx: &Context) -> (Arc<Shared>, Receiver<Made>) {
    let shared = Arc::new(Shared { jobs: Mutex::new(Vec::new()), wake: Condvar::new(), stop: AtomicBool::new(false) });
    let (tx, rx) = channel();
    for i in 0..WORKERS {
        let (shared, tx, ctx) = (Arc::clone(&shared), tx.clone(), ctx.clone());
        let spawned = std::thread::Builder::new().name(format!("preview-{i}")).spawn(move || work(&shared, &tx, &ctx));
        if let Err(e) = spawned {
            log::warn!("could not start a preview thread: {e}");
        }
    }
    (shared, rx)
}

fn work(shared: &Shared, tx: &Sender<Made>, ctx: &Context) {
    loop {
        let job = {
            let Ok(mut jobs) = shared.jobs.lock() else { return };
            loop {
                if shared.stop.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(j) = jobs.pop() {
                    break j;
                }
                jobs = match shared.wake.wait(jobs) {
                    Ok(j) => j,
                    Err(_) => return,
                };
            }
        };
        let made = job.run(&shared.stop).map(|p| {
            let cover = p.cover.as_deref().and_then(cover_image);
            (p, cover)
        });
        if tx.send((job.path().to_string(), made)).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

/// Cover art's bytes as a small square image.
fn cover_image(bytes: &[u8]) -> Option<ColorImage> {
    let img = image::load_from_memory(bytes).ok()?;
    let img = img.resize_to_fill(COVER_PX, COVER_PX, image::imageops::FilterType::Triangle).to_rgba8();
    let size = [img.width() as usize, img.height() as usize];
    Some(ColorImage::from_rgba_unmultiplied(size, img.as_raw()))
}

/// Draws a preview in `r`: the waveform's peaks rising from the bottom, each in its section's
/// colour (dim where no section is known), and a strip of the section colours beneath.
pub fn draw(p: &egui::Painter, r: egui::Rect, ready: &Ready, dim: Color32) {
    let strip = 3.0;
    let wave = egui::Rect::from_min_max(r.min, egui::pos2(r.max.x, r.max.y - strip - 1.0));
    let n = ready.peaks.len();
    let w = r.width().max(1.0);
    let colour_at = |f: f32| ready.sections.iter().find(|(a, b, _)| f >= *a && f < *b).map_or(dim, |(_, _, l)| crate::deck_wave::section_colour(l));
    let px = w.floor() as usize;
    if n > 0 {
        for x in 0..px {
            let (a, b) = (x * n / px.max(1), ((x + 1) * n / px.max(1)).max(x * n / px.max(1) + 1).min(n));
            let peak = ready.peaks.get(a..b).and_then(|s| s.iter().copied().max()).unwrap_or(0);
            let h = (f32::from(peak) / 255.0 * wave.height()).max(1.0);
            let xf = wave.min.x + x as f32 + 0.5;
            let c = colour_at((x as f32 + 0.5) / w);
            p.line_segment([egui::pos2(xf, wave.max.y), egui::pos2(xf, wave.max.y - h)], egui::Stroke::new(1.0, c));
        }
    }
    for (a, b, l) in &ready.sections {
        let s = egui::Rect::from_min_max(egui::pos2(r.min.x + a * w, r.max.y - strip), egui::pos2(r.min.x + b * w, r.max.y));
        p.rect_filled(s, 0.0, crate::deck_wave::section_colour(l));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn cover_art_becomes_a_small_square() {
        let mut png = Vec::new();
        let img = image::RgbaImage::from_pixel(300, 200, image::Rgba([200, 10, 10, 255]));
        image::DynamicImage::ImageRgba8(img).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        let c = cover_image(&png).unwrap();
        assert_eq!(c.size, [COVER_PX as usize, COVER_PX as usize]);
        assert_eq!(c.pixels[0], Color32::from_rgb(200, 10, 10));
        assert!(cover_image(b"not an image").is_none());
    }
}
