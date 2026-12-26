//! Reads the frames' pictures off the window's thread, at the size they are shown.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;

use image::imageops::{self, FilterType};
use image::{ImageDecoder, ImageFormat, ImageReader, RgbImage};
use slint::{Rgb8Pixel, SharedPixelBuffer};

const WORKERS: usize = 2;

pub type Pixels = SharedPixelBuffer<Rgb8Pixel>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Size {
    /// Fills this many pixels, from the top of the picture.
    Fill(u32, u32),
    /// Fits in this many pixels, never larger than the picture is.
    Within(u32, u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub day: PathBuf,
    pub picture: String,
    pub size: Size,
}

#[derive(Default)]
struct Wanted {
    first: Option<Job>,
    /// The next one is the last.
    rest: Vec<Job>,
}

#[derive(Clone)]
pub struct Loader(Arc<(Mutex<Wanted>, Condvar)>);

impl Loader {
    pub fn new(done: impl Fn(Job, Option<Pixels>) + Clone + Send + 'static) -> Loader {
        let loader = Loader(Arc::default());
        for _ in 0..WORKERS {
            let (loader, done) = (loader.clone(), done.clone());
            thread::spawn(move || loop {
                let job = loader.next();
                let px = read(&job);
                done(job, px);
            });
        }
        loader
    }

    /// Before everything else, in place of the one asked for before.
    pub fn first(&self, job: Job) {
        self.wanted().first = Some(job);
        self.0 .1.notify_one();
    }

    /// In place of those asked for before that weren't started.
    pub fn rest(&self, mut jobs: Vec<Job>) {
        jobs.reverse();
        self.wanted().rest = jobs;
        self.0 .1.notify_all();
    }

    fn wanted(&self) -> MutexGuard<'_, Wanted> {
        self.0 .0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn next(&self) -> Job {
        let mut wanted = self.wanted();
        loop {
            if let Some(job) = wanted.first.take().or_else(|| wanted.rest.pop()) {
                return job;
            }
            wanted = self.0 .1.wait(wanted).unwrap_or_else(|e| e.into_inner());
        }
    }
}

fn read(job: &Job) -> Option<Pixels> {
    let img = decode(&job.day.join(format!("{}.jpg", job.picture)))?;
    let img = sized(img, job.size);
    Some(Pixels::clone_from_slice(img.as_raw(), img.width(), img.height()))
}

fn decode(file: &Path) -> Option<RgbImage> {
    let decoder = ImageReader::with_format(Cursor::new(std::fs::read(file).ok()?), ImageFormat::Jpeg).into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    (w > 0 && h > 0).then_some(())?;
    Some(image::DynamicImage::from_decoder(decoder).ok()?.into_rgb8())
}

fn sized(img: RgbImage, size: Size) -> RgbImage {
    let (w, h) = img.dimensions();
    match size {
        Size::Fill(tw, th) => {
            let (tw, th) = (tw.max(1), th.max(1));
            let part = (f64::from(w) / f64::from(tw)).min(f64::from(h) / f64::from(th));
            let across = |n: u32, most: u32| ((f64::from(n) * part).round() as u32).clamp(1, most);
            let (cw, ch) = (across(tw, w), across(th, h));
            imageops::thumbnail(&*imageops::crop_imm(&img, (w - cw) / 2, 0, cw, ch), tw, th)
        }
        Size::Within(tw, th) => {
            let by = (f64::from(tw) / f64::from(w)).min(f64::from(th) / f64::from(h));
            if by >= 1.0 {
                return img;
            }
            let to = |n: u32| ((f64::from(n) * by).round() as u32).max(1);
            imageops::resize(&img, to(w), to(h), FilterType::Triangle)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use image::Rgb;

    use super::*;

    const RED: Rgb<u8> = Rgb([200, 0, 0]);
    const BLUE: Rgb<u8> = Rgb([0, 0, 200]);

    #[test]
    fn a_small_one_keeps_the_top_and_the_middle_of_the_picture() {
        let tall = RgbImage::from_fn(100, 400, |_, y| if y < 60 { RED } else { BLUE });
        let small = sized(tall, Size::Fill(50, 30));
        assert_eq!(small.dimensions(), (50, 30));
        assert!(small.pixels().all(|p| *p == RED));
        let wide = RgbImage::from_fn(400, 50, |x, _| if (160..240).contains(&x) { RED } else { BLUE });
        assert!(sized(wide, Size::Fill(32, 20)).pixels().all(|p| *p == RED));
    }

    #[test]
    fn a_large_one_fits_and_is_never_blown_up() {
        let img = || RgbImage::new(960, 600);
        assert_eq!(sized(img(), Size::Within(480, 900)).dimensions(), (480, 300));
        assert_eq!(sized(img(), Size::Within(2000, 300)).dimensions(), (480, 300));
        assert_eq!(sized(img(), Size::Within(2000, 2000)).dimensions(), (960, 600));
    }

    #[test]
    fn what_scrolled_away_before_its_turn_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let job = |name: &str| Job { day: dir.path().into(), picture: name.into(), size: Size::Fill(16, 10) };
        RgbImage::from_pixel(64, 40, RED).save_with_format(dir.path().join("a.jpg"), ImageFormat::Jpeg).unwrap();
        let loader = Loader(Arc::default());
        loader.rest(vec![job("gone"), job("too")]);
        loader.rest(vec![job("a"), job("b")]);
        loader.first(job("big"));
        assert_eq!([loader.next(), loader.next(), loader.next()].map(|j| j.picture), ["big", "a", "b"]);

        let (tx, rx) = mpsc::channel();
        let loader = Loader::new(move |job, px| drop(tx.send((job.picture, px.map(|p| (p.width(), p.height()))))));
        loader.rest(vec![job("a"), job("missing")]);
        let mut got = [0; 2].map(|_| rx.recv_timeout(Duration::from_secs(10)).unwrap());
        got.sort();
        assert_eq!(got, [("a".to_string(), Some((16, 10))), ("missing".to_string(), None)]);
    }
}
