//! Turns JPEG bytes into textures off the UI thread, keeping recently used ones.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Condvar, Mutex, PoisonError, mpsc},
};

use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use ingot_core::{AssetKey, preview};
use ingot_develop::orient_exif;

const DECODE_THREADS: usize = 3;
/// Graphics memory for textures before the least recently used go. Counted in bytes
/// because a preview is 130 times the size of a header thumbnail: a limit of 400 images
/// let a pass through the loupe take 4 GB.
const TEXTURE_BUDGET: usize = 768 * 1024 * 1024;
/// Images waiting to be decoded. A fast scroll asks for far more than anyone will look
/// at, so the oldest requests are dropped, and asked for again if they come back.
const MAX_QUEUED: usize = 160;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tier {
    /// The tiny image in the file header, there immediately.
    Header,
    Grid,
    Preview,
}

type ImageId = (AssetKey, Tier);

struct Job {
    id: ImageId,
    /// Which opened folder this belongs to. Two cards reuse the same paths.
    generation: u64,
    bytes: Vec<u8>,
    orientation: u16,
}

struct Decoded {
    id: ImageId,
    generation: u64,
    image: Option<ColorImage>,
}

pub fn decode_jpeg(bytes: &[u8], orientation: u16) -> Result<ColorImage, String> {
    let image = preview::decompress(bytes, usize::MAX).map_err(|err| err.to_string())?;
    let upright = orient_exif(image.pixels, image.width, image.height, orientation);
    Ok(ColorImage::from_rgb(
        [upright.width, upright.height],
        &upright.rgb,
    ))
}

/// Newest request first, so the photos on screen now never wait behind the ones that
/// were scrolled past.
#[derive(Default)]
struct DecodeQueue {
    jobs: Mutex<(Vec<Job>, bool)>,
    wake: Condvar,
}

impl DecodeQueue {
    /// Adds a job, and returns the one dropped to make room, if any.
    fn push(&self, job: Job) -> Option<ImageId> {
        let mut state = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        state.0.push(job);
        let dropped = (state.0.len() > MAX_QUEUED).then(|| state.0.remove(0).id);
        drop(state);
        self.wake.notify_one();
        dropped
    }

    /// Waits for the newest job. `None` once the app has gone.
    fn pop(&self) -> Option<Job> {
        let mut state = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if state.1 {
                return None;
            }
            if let Some(job) = state.0.pop() {
                return Some(job);
            }
            state = self
                .wake
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Moves a job that is still waiting to the front.
    fn hurry(&self, id: &ImageId) {
        let mut state = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(at) = state.0.iter().position(|job| job.id == *id)
            && at + 1 != state.0.len()
        {
            let job = state.0.remove(at);
            state.0.push(job);
        }
    }

    fn clear(&self) {
        let mut state = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        state.0.clear();
    }

    fn close(&self) {
        let mut state = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        state.1 = true;
        drop(state);
        self.wake.notify_all();
    }
}

struct Cached {
    texture: TextureHandle,
    used: u64,
    bytes: usize,
}

pub struct ImageCache {
    textures: HashMap<ImageId, Cached>,
    pending: HashSet<ImageId>,
    failed: HashSet<ImageId>,
    queue: Arc<DecodeQueue>,
    done: mpsc::Receiver<Decoded>,
    clock: u64,
    /// The clock when the current frame began. Anything used since is on screen.
    frame_began: u64,
    generation: u64,
    budget: usize,
}

impl Drop for ImageCache {
    fn drop(&mut self) {
        self.queue.close();
    }
}

impl ImageCache {
    pub fn new(ctx: &egui::Context) -> Self {
        let queue = Arc::new(DecodeQueue::default());
        let (done_tx, done) = mpsc::channel();
        for _ in 0..DECODE_THREADS {
            let (queue, done_tx, ctx) = (Arc::clone(&queue), done_tx.clone(), ctx.clone());
            std::thread::spawn(move || {
                while let Some(job) = queue.pop() {
                    let image = decode_jpeg(&job.bytes, job.orientation).ok();
                    let sent = done_tx.send(Decoded {
                        id: job.id,
                        generation: job.generation,
                        image,
                    });
                    if sent.is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            });
        }
        ImageCache {
            textures: HashMap::new(),
            pending: HashSet::new(),
            failed: HashSet::new(),
            queue,
            done,
            clock: 0,
            frame_began: 0,
            generation: 0,
            budget: TEXTURE_BUDGET,
        }
    }

    /// Forgets every image. Called when another folder opens, because images are found
    /// by path, and a second card has different photos at the same paths.
    pub fn clear(&mut self) {
        self.generation += 1;
        self.queue.clear();
        self.textures.clear();
        self.pending.clear();
        self.failed.clear();
    }

    /// Moves finished decodes to the GPU and drops the oldest textures. Call once at the
    /// start of a frame.
    pub fn collect(&mut self, ctx: &egui::Context) {
        while let Ok(decoded) = self.done.try_recv() {
            if decoded.generation != self.generation {
                continue;
            }
            self.pending.remove(&decoded.id);
            match decoded.image {
                Some(image) => {
                    let bytes = image.pixels.len() * 4;
                    let name = format!("{:?}-{:?}", decoded.id.0.stem, decoded.id.1);
                    let texture = ctx.load_texture(name, image, TextureOptions::LINEAR);
                    self.clock += 1;
                    self.textures.insert(
                        decoded.id,
                        Cached {
                            texture,
                            used: self.clock,
                            bytes,
                        },
                    );
                }
                None => {
                    self.failed.insert(decoded.id);
                }
            }
        }
        self.evict();
        self.frame_began = self.clock;
    }

    /// Drops the least recently used textures until the rest fit the budget. Anything
    /// used in the last frame stays, or a large grid would reload itself forever.
    fn evict(&mut self) {
        let mut total: usize = self.textures.values().map(|cached| cached.bytes).sum();
        if total <= self.budget {
            return;
        }
        let mut oldest: Vec<(u64, ImageId, usize)> = self
            .textures
            .iter()
            .filter(|(_, cached)| cached.used <= self.frame_began)
            .map(|(id, cached)| (cached.used, id.clone(), cached.bytes))
            .collect();
        oldest.sort_unstable_by_key(|(used, ..)| *used);
        for (_, id, bytes) in oldest {
            if total <= self.budget {
                break;
            }
            self.textures.remove(&id);
            total -= bytes;
        }
    }

    /// The texture if it is ready. If not, `source` is called for the image and its
    /// orientation, which is queued for decoding unless there is none yet.
    pub fn get(
        &mut self,
        key: &AssetKey,
        tier: Tier,
        source: impl FnOnce() -> Option<(Vec<u8>, u16)>,
    ) -> Option<TextureHandle> {
        let id = (key.clone(), tier);
        self.clock += 1;
        if let Some(cached) = self.textures.get_mut(&id) {
            cached.used = self.clock;
            return Some(cached.texture.clone());
        }
        if self.pending.contains(&id) {
            self.queue.hurry(&id);
        } else if !self.failed.contains(&id)
            && let Some((bytes, orientation)) = source()
        {
            self.pending.insert(id.clone());
            let dropped = self.queue.push(Job {
                id,
                generation: self.generation,
                bytes,
                orientation,
            });
            if let Some(dropped) = dropped {
                self.pending.remove(&dropped);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, time::Duration};

    use super::*;

    fn jpeg(width: usize, height: usize, grey: u8) -> Vec<u8> {
        preview::compress(turbojpeg::Image {
            pixels: vec![grey; width * height * 3],
            width,
            pitch: width * 3,
            height,
            format: turbojpeg::PixelFormat::RGB,
        })
        .unwrap()
    }

    fn key(stem: &str) -> AssetKey {
        AssetKey {
            dir: PathBuf::from("/Volumes/EOS_DIGITAL/DCIM"),
            stem: stem.to_string(),
        }
    }

    /// Asks until the image arrives, as frames do.
    fn load(cache: &mut ImageCache, ctx: &egui::Context, stem: &str, bytes: &[u8]) -> [usize; 2] {
        for _ in 0..400 {
            cache.collect(ctx);
            if let Some(texture) = cache.get(&key(stem), Tier::Grid, || Some((bytes.to_vec(), 1))) {
                return texture.size();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("{stem} never arrived");
    }

    #[test]
    fn decoding_applies_the_orientation() {
        let bytes = jpeg(40, 20, 128);
        assert_eq!(decode_jpeg(&bytes, 1).unwrap().size, [40, 20]);
        assert_eq!(decode_jpeg(&bytes, 6).unwrap().size, [20, 40]);
        assert_eq!(decode_jpeg(&bytes, 8).unwrap().size, [20, 40]);
    }

    #[test]
    fn broken_bytes_are_an_error_not_a_panic() {
        assert!(decode_jpeg(b"not a jpeg", 1).is_err());
    }

    #[test]
    fn a_second_card_never_shows_the_first_cards_photo() {
        let ctx = egui::Context::default();
        let mut cache = ImageCache::new(&ctx);
        assert_eq!(
            load(&mut cache, &ctx, "img_0001", &jpeg(40, 20, 0)),
            [40, 20]
        );
        cache.clear();
        // Same path, different card, different photo.
        assert_eq!(
            load(&mut cache, &ctx, "img_0001", &jpeg(30, 30, 0)),
            [30, 30]
        );
    }

    #[test]
    fn an_image_still_decoding_when_the_card_changes_is_thrown_away() {
        let ctx = egui::Context::default();
        let mut cache = ImageCache::new(&ctx);
        cache.get(&key("img_0001"), Tier::Grid, || {
            Some((jpeg(900, 600, 0), 1))
        });
        cache.clear();
        std::thread::sleep(Duration::from_millis(200));
        cache.collect(&ctx);
        assert!(cache.textures.is_empty());
        assert!(cache.pending.is_empty());
    }

    #[test]
    fn textures_stay_within_the_memory_budget_but_never_drop_what_is_on_screen() {
        let ctx = egui::Context::default();
        let mut cache = ImageCache::new(&ctx);
        let bytes = jpeg(100, 100, 90);
        // Room for three images of 40,000 bytes.
        cache.budget = 120_000;
        for stem in ["a", "b", "c", "d", "e"] {
            load(&mut cache, &ctx, stem, &bytes);
        }
        cache.collect(&ctx);
        let total: usize = cache.textures.values().map(|cached| cached.bytes).sum();
        assert!(total <= 120_000, "{total}");
        assert!(cache.textures.contains_key(&(key("e"), Tier::Grid)));
        assert!(!cache.textures.contains_key(&(key("a"), Tier::Grid)));

        // A screen that needs more than the budget keeps all of it.
        cache.budget = 1;
        let shown: Vec<ImageId> = cache.textures.keys().cloned().collect();
        cache.collect(&ctx);
        for (key, tier) in &shown {
            cache.get(key, *tier, || None);
        }
        let on_screen = cache.textures.len();
        cache.frame_began = cache.clock - on_screen as u64;
        cache.evict();
        assert_eq!(cache.textures.len(), on_screen);
    }

    #[test]
    fn the_newest_request_is_decoded_first_and_the_oldest_is_dropped() {
        let queue = DecodeQueue::default();
        let job = |stem: &str| Job {
            id: (key(stem), Tier::Grid),
            generation: 0,
            bytes: vec![],
            orientation: 1,
        };
        for stem in ["a", "b", "c"] {
            assert!(queue.push(job(stem)).is_none());
        }
        queue.hurry(&(key("a"), Tier::Grid));
        assert_eq!(queue.pop().unwrap().id.0.stem, "a");
        assert_eq!(queue.pop().unwrap().id.0.stem, "c");

        for index in 0..MAX_QUEUED - 1 {
            assert!(queue.push(job(&index.to_string())).is_none());
        }
        assert_eq!(queue.push(job("last")).unwrap().0.stem, "b");
    }
}
