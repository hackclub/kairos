use kairos_core::brand::MARK;

/// The mark alone, in one color. A taskbar can be light or dark, so Windows says which and Linux, where nothing does,
/// gets a violet that shows on both.
#[cfg(any(test, windows))]
pub const ON_LIGHT: [u8; 3] = [0x3a, 0x33, 0xa3];
#[cfg(any(test, windows))]
pub const ON_DARK: [u8; 3] = [0xff, 0xff, 0xff];
#[cfg(any(test, target_os = "linux"))]
pub const ON_ANY: [u8; 3] = [0x7a, 0x70, 0xe6];
/// macOS tints it.
#[cfg(any(test, target_os = "macos"))]
pub const TEMPLATE: [u8; 3] = [0, 0, 0];
const PAUSED_FADE: u32 = 45;
/// Parts a pixel is cut into each way when the mark's cells don't fall on whole pixels.
const PARTS: u32 = 8;

pub struct Image {
    pub size: u32,
    pub rgba: Vec<u8>,
}

/// How much of a pixel the mark covers, 0 to 255. Cells are whole pixels as long as that leaves the mark close to full size.
fn coverage(x: u32, y: u32, size: u32) -> u32 {
    let whole = size / 9 * 9;
    let span = if whole * 5 >= size * 4 { whole } else { size };
    let margin = (size - span) / 2;
    let filled = |x: u32, y: u32| {
        let cell = |v: u32| v.checked_sub(margin * PARTS).map(|v| (v * 9 / (span * PARTS)) as usize);
        let row = cell(y).and_then(|y| MARK.get(y));
        row.zip(cell(x)).and_then(|(row, x)| row.as_bytes().get(x)).is_some_and(|b| *b != b'.')
    };
    let covered = (0..PARTS * PARTS).filter(|i| filled(x * PARTS + i % PARTS, y * PARTS + i / PARTS)).count() as u32;
    covered * 255 / (PARTS * PARTS)
}

pub fn mark(color: [u8; 3], paused: bool, size: u32) -> Image {
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let a = coverage(x, y, size) * if paused { PAUSED_FADE } else { 100 } / 100;
            rgba.extend(color);
            rgba.push(a as u8);
        }
    }
    Image { size, rgba }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha(img: &Image, x: u32, y: u32) -> u8 {
        img.rgba[((y * img.size + x) * 4 + 3) as usize]
    }

    #[test]
    fn nothing_but_the_mark_is_drawn() {
        let img = mark(ON_LIGHT, false, 36);
        // Cells of 4 pixels. Row 0 of the mark is "...o##...", row 4 "oo.....oo".
        assert_eq!([0, 11, 12, 23, 24, 35].map(|x| alpha(&img, x, 1)), [0, 0, 255, 255, 0, 0]);
        assert_eq!([0, 7, 8, 27, 28, 35].map(|x| alpha(&img, x, 17)), [255, 255, 0, 0, 255, 255]);
        assert!(img.rgba.chunks(4).all(|p| p[..3] == ON_LIGHT));
    }

    #[test]
    fn cells_stay_whole_pixels_when_the_mark_can_stay_big() {
        let blurred = |size| mark(ON_ANY, false, size).rgba.chunks(4).any(|p| p[3] > 0 && p[3] < 255);
        assert_eq!([16, 18, 20, 32, 64].map(blurred), [true, false, false, false, false]);
    }

    #[test]
    fn paused_is_fainter() {
        let max = |paused| mark(TEMPLATE, paused, 64).rgba.chunks(4).map(|p| p[3]).max().unwrap();
        assert_eq!((max(false), max(true)), (255, 114));
    }

    #[test]
    fn any_size_is_drawn() {
        for size in [0, 1, 2, 9, 15, 16, 32, 64] {
            assert_eq!(mark(ON_DARK, false, size).rgba.len(), (size * size * 4) as usize);
        }
    }
}
