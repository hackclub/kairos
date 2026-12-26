//! The pixel pictures: the clock, the mark and the strips. Each is drawn at the screen's own pixels so its cells stay sharp.

use kairos_core::brand::MARK;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

use crate::data::{mostly, Day, Session};

type Rgb = [u8; 3];

const FACE: Rgb = [0x1d, 0x16, 0x33];
const WHITE: Rgb = [0xff, 0xff, 0xff];
const FADED: f32 = 0.2;

struct Canvas {
    px: SharedPixelBuffer<Rgba8Pixel>,
}

impl Canvas {
    fn new(w: u32, h: u32) -> Canvas {
        Canvas { px: SharedPixelBuffer::new(w.max(1), h.max(1)) }
    }

    fn fill(&mut self, x: u32, y: u32, w: u32, h: u32, c: Rgb) {
        let (cw, ch) = (self.px.width(), self.px.height());
        let row = cw as usize;
        let px = self.px.make_mut_slice();
        for y in y..(y + h).min(ch) {
            for x in x..(x + w).min(cw) {
                px[y as usize * row + x as usize] = Rgba8Pixel { r: c[0], g: c[1], b: c[2], a: 255 };
            }
        }
    }

    fn image(self) -> Image {
        Image::from_rgba8(self.px)
    }
}

fn mix(from: Rgb, to: Rgb, t: f32) -> Rgb {
    std::array::from_fn(|i| (from[i] as f32 + (to[i] as f32 - from[i] as f32) * t).round() as u8)
}

/// The day as a 24-hour clock on a 25x25 grid, like the dashboard's. `lit` fades everything outside it.
pub fn dial(day: &Day, now: f64, lit: Option<(f64, f64)>, cell: u32) -> Image {
    let mut c = Canvas::new(25 * cell, 25 * cell);
    let at = |x: u32, y: u32| ((x as f64 - 12.0), (y as f64 - 12.0));
    for y in 0..25 {
        for x in 0..25 {
            let (dx, dy) = at(x, y);
            if dx.hypot(dy) <= 12.45 {
                c.fill(x * cell, y * cell, cell, cell, FACE);
            }
        }
    }
    let edge = (cell as f32 * 0.1).round().max(if cell > 3 { 1.0 } else { 0.0 }) as u32;
    let dot = ((cell as f32 * 0.22).round() as u32).max(1);
    let len = day.end - day.start;
    for y in 0..25 {
        for x in 0..25 {
            let (dx, dy) = at(x, y);
            if !(8.3..=11.5).contains(&dx.hypot(dy)) {
                continue;
            }
            let turn = dx.atan2(-dy).rem_euclid(std::f64::consts::TAU) / std::f64::consts::TAU;
            let t = day.start + turn * len;
            let (px, py) = (x * cell, y * cell);
            match mostly(&day.spans, t - 612.0, t + 612.0, None) {
                Some(w) => {
                    let out = lit.is_some_and(|(a, b)| t < a - 400.0 || t > b + 400.0);
                    let color = if out { mix(FACE, w.color(), FADED) } else { w.color() };
                    c.fill(px + edge, py + edge, cell - 2 * edge, cell - 2 * edge, color);
                }
                None => {
                    let color = if t > now { [0x2e, 0x27, 0x58] } else { [0x4a, 0x41, 0x80] };
                    c.fill(px + (cell - dot) / 2, py + (cell - dot) / 2, dot, dot, color);
                }
            }
        }
    }
    if (day.start..day.end).contains(&now) {
        let a = (now - day.start) / len * std::f64::consts::TAU;
        let (x, y) = ((12.0 + a.sin() * 12.0).round() as u32, (12.0 - a.cos() * 12.0).round() as u32);
        c.fill(x * cell + edge, y * cell + edge, cell - 2 * edge, cell - 2 * edge, WHITE);
    }
    c.image()
}

pub fn mark(cell: u32, color: Rgb) -> Image {
    let mut c = Canvas::new(9 * cell, 9 * cell);
    for (y, row) in MARK.iter().enumerate() {
        for (x, _) in row.bytes().enumerate().filter(|(_, b)| *b != b'.') {
            c.fill(x as u32 * cell, y as u32 * cell, cell, cell, color);
        }
    }
    c.image()
}

pub const STRIP_CELLS: usize = 42;
const CELL: f32 = 8.0;
const GAP: f32 = 2.0;
/// Of the cells, the space under them and the line where an agent ran.
const STRIP: [f32; 3] = [12.0, 3.0, 3.0];
pub const STRIP_HEIGHT: f32 = STRIP[0] + STRIP[1] + STRIP[2];

/// Seconds one cell stands for, the same for every session of the day, so the longest one fits.
pub fn strip_step(sessions: &[Session]) -> f64 {
    let longest = sessions.iter().map(|s| s.end - s.start).fold(0.0, f64::max);
    (longest / 60.0 / STRIP_CELLS as f64).ceil().max(3.0) * 60.0
}

/// A session laid out flat. Gives the picture and its width in logical pixels.
pub fn strip(day: &Day, s: &Session, step: f64, scale: f32) -> (Image, f32) {
    let n = (((s.end - s.start) / step).ceil() as usize).clamp(1, STRIP_CELLS);
    let px = |v: f32| (v * scale).round() as u32;
    let width = n as f32 * (CELL + GAP) - GAP;
    let mut c = Canvas::new(px(width), px(STRIP_HEIGHT));
    for i in 0..n {
        let (a, b) = (s.start + i as f64 * step, s.start + (i + 1) as f64 * step);
        let x = px(i as f32 * (CELL + GAP));
        match mostly(&day.spans, a, b, Some(s.project.as_deref())) {
            Some(w) => c.fill(x, 0, px(CELL), px(STRIP[0]), w.color()),
            None => c.fill(x + px(2.5), px(4.5), px(3.0), px(3.0), [0xc6, 0xc3, 0xd6]),
        }
        let ran: f64 = day.agents.iter().filter(|(_, p)| *p == s.project).map(|(iv, _)| (iv.1.min(b) - iv.0.max(a)).max(0.0)).sum();
        if ran >= step / 2.0 {
            c.fill(x, px(STRIP[0] + STRIP[1]), px(CELL), px(STRIP[2]), [0xa2, 0x97, 0xf5]);
        }
    }
    (c.image(), width)
}
