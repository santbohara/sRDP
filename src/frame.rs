//! The remote desktop picture, split into tiles so that a small change redraws a small area.

use slint::{Rgb8Pixel, SharedPixelBuffer};

pub const TILE: u32 = 256;

pub struct Frame {
    width: u32,
    height: u32,
    tiles: Vec<Tile>,
    /// Counts size changes, so the window knows when to lay the tiles out again.
    generation: u64,
}

struct Tile {
    pixels: SharedPixelBuffer<Rgb8Pixel>,
    dirty: bool,
}

/// Position and size of a tile in desktop pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Frame {
    pub fn new() -> Self {
        Self { width: 0, height: 0, tiles: Vec::new(), generation: 0 }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Copies a changed region. `source` holds `0x00RRGGBB` pixels, `width` per row.
    pub fn update(&mut self, desktop: (u32, u32), region: TileRect, source: &[u32]) {
        if desktop != (self.width, self.height) {
            self.resize(desktop);
        }
        let right = (region.x + region.width).min(self.width);
        let bottom = (region.y + region.height).min(self.height);
        if region.x >= right
            || region.y >= bottom
            || source.len() < region.width as usize * region.height as usize
        {
            return;
        }

        let columns = self.width.div_ceil(TILE);
        for row in region.y / TILE..=(bottom - 1) / TILE {
            for column in region.x / TILE..=(right - 1) / TILE {
                let tile = &mut self.tiles[(row * columns + column) as usize];
                let (left, top) = (column * TILE, row * TILE);
                let stride = tile.pixels.width();
                let x0 = region.x.max(left);
                let x1 = right.min(left + stride);
                let y1 = bottom.min(top + tile.pixels.height());
                let pixels = tile.pixels.make_mut_slice();
                for y in region.y.max(top)..y1 {
                    let from = ((y - region.y) * region.width + (x0 - region.x)) as usize;
                    let to = ((y - top) * stride + (x0 - left)) as usize;
                    let count = (x1 - x0) as usize;
                    for (target, value) in pixels[to..to + count].iter_mut().zip(&source[from..from + count])
                    {
                        let [_, r, g, b] = value.to_be_bytes();
                        *target = Rgb8Pixel { r, g, b };
                    }
                }
                tile.dirty = true;
            }
        }
    }

    /// Hands out the tiles changed since the last call. The pixels are shared, not copied.
    pub fn take_dirty(&mut self) -> Vec<(usize, SharedPixelBuffer<Rgb8Pixel>)> {
        self.tiles
            .iter_mut()
            .enumerate()
            .filter_map(|(index, tile)| std::mem::take(&mut tile.dirty).then(|| (index, tile.pixels.clone())))
            .collect()
    }

    fn resize(&mut self, (width, height): (u32, u32)) {
        (self.width, self.height) = (width, height);
        self.generation += 1;
        self.tiles = tile_rects(width, height)
            .map(|rect| Tile { pixels: SharedPixelBuffer::new(rect.width, rect.height), dirty: true })
            .collect();
    }
}

/// The tiles of a desktop, row by row.
pub fn tile_rects(width: u32, height: u32) -> impl Iterator<Item = TileRect> {
    (0..height.div_ceil(TILE)).flat_map(move |row| {
        (0..width.div_ceil(TILE)).map(move |column| {
            let (x, y) = (column * TILE, row * TILE);
            TileRect { x, y, width: TILE.min(width - x), height: TILE.min(height - y) }
        })
    })
}

/// Where the desktop is drawn inside the window, in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    pub x: f64,
    pub y: f64,
    pub scale: f64,
}

impl Placement {
    /// Fits the desktop into the window without distorting it. A desktop that already matches
    /// the window is drawn pixel for pixel.
    pub fn fit(window: (u32, u32), desktop: (u32, u32), stretch: bool) -> Self {
        let (ww, wh) = (f64::from(window.0), f64::from(window.1));
        let (dw, dh) = (f64::from(desktop.0.max(1)), f64::from(desktop.1.max(1)));
        let mut scale = (ww / dw).min(wh / dh);
        // Servers round sizes, so a difference of a few pixels must not blur the picture.
        let close = window.0.abs_diff(desktop.0) < 8 && window.1.abs_diff(desktop.1) < 8;
        if close || scale <= 0.0 || (!stretch && scale > 1.0) {
            scale = 1.0;
        }
        let centre = |window: f64, desktop: f64| ((window - desktop * scale) / 2.0).max(0.0).floor();
        Self { x: centre(ww, dw), y: centre(wh, dh), scale }
    }

    /// Converts a window position to a desktop pixel, clamped to the desktop.
    pub fn to_desktop(self, position: (f64, f64), desktop: (u32, u32)) -> (u16, u16) {
        let axis = |value: f64, origin: f64, size: u32| {
            let limit = f64::from(size.saturating_sub(1).min(u32::from(u16::MAX)));
            ((value - origin) / self.scale).floor().clamp(0.0, limit) as u16
        };
        (axis(position.0, self.x, desktop.0), axis(position.1, self.y, desktop.1))
    }

    /// A tile's edges on whole physical pixels: left, top, right, bottom. Neighbours share edges.
    pub fn edges(self, rect: TileRect) -> [f64; 4] {
        let x = |value: u32| (self.x + f64::from(value) * self.scale).round();
        let y = |value: u32| (self.y + f64::from(value) * self.scale).round();
        [x(rect.x), y(rect.y), x(rect.x + rect.width), y(rect.y + rect.height)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(frame: &Frame, x: u32, y: u32) -> [u8; 3] {
        let tile = &frame.tiles[(y / TILE * frame.width.div_ceil(TILE) + x / TILE) as usize];
        let p = tile.pixels.as_slice()[(y % TILE * tile.pixels.width() + x % TILE) as usize];
        [p.r, p.g, p.b]
    }

    #[test]
    fn updates_cross_tile_borders_and_mark_only_those_tiles() {
        let mut frame = Frame::new();
        let full = TileRect { x: 0, y: 0, width: 600, height: 300 };
        frame.update((600, 300), full, &vec![0x0010_2030; 600 * 300]);
        assert_eq!(frame.take_dirty().len(), 6);
        assert!(frame.take_dirty().is_empty());

        let region = TileRect { x: 250, y: 100, width: 10, height: 4 };
        let source: Vec<u32> = (0..40).collect();
        frame.update((600, 300), region, &source);
        let dirty: Vec<usize> = frame.take_dirty().into_iter().map(|(index, _)| index).collect();
        assert_eq!(dirty, [0, 1]);
        assert_eq!(pixel(&frame, 250, 100), [0, 0, 0]);
        assert_eq!(pixel(&frame, 256, 100), [0, 0, 6]);
        assert_eq!(pixel(&frame, 259, 103), [0, 0, 39]);
        assert_eq!(pixel(&frame, 260, 103), [0x10, 0x20, 0x30]);
        assert_eq!(pixel(&frame, 599, 299), [0x10, 0x20, 0x30]);
    }

    #[test]
    fn bad_regions_are_ignored() {
        let mut frame = Frame::new();
        frame.update((100, 100), TileRect { x: 90, y: 90, width: 20, height: 20 }, &[7; 400]);
        assert_eq!(pixel(&frame, 99, 99), [0, 0, 7]);
        frame.update((100, 100), TileRect { x: 200, y: 0, width: 5, height: 5 }, &[1; 25]);
        frame.update((100, 100), TileRect { x: 0, y: 0, width: 50, height: 50 }, &[1; 3]);
        assert_eq!(pixel(&frame, 0, 0), [0, 0, 0]);
    }

    #[test]
    fn matching_sizes_are_not_scaled() {
        let exact = Placement::fit((1920, 1080), (1920, 1080), true);
        assert_eq!(exact, Placement { x: 0.0, y: 0.0, scale: 1.0 });
        assert_eq!(Placement::fit((1921, 1080), (1920, 1080), true).scale, 1.0);
        assert_eq!(Placement::fit((3840, 2160), (1920, 1080), false).scale, 1.0);
        assert_eq!(Placement::fit((3840, 2160), (1920, 1080), true).scale, 2.0);
    }

    #[test]
    fn scaled_tiles_have_no_gaps_and_the_mouse_maps_back() {
        let desktop = (1920, 1080);
        let place = Placement::fit((1366, 700), desktop, true);
        let rects: Vec<_> = tile_rects(desktop.0, desktop.1).collect();
        for pair in rects.windows(2).filter(|pair| pair[0].y == pair[1].y) {
            assert_eq!(place.edges(pair[0])[2], place.edges(pair[1])[0]);
        }
        assert_eq!(place.to_desktop((-5.0, -5.0), desktop), (0, 0));
        assert_eq!(place.to_desktop((5000.0, 5000.0), desktop), (1919, 1079));
        let middle = place.to_desktop((683.0, 350.0), desktop);
        assert!(middle.0.abs_diff(960) <= 1 && middle.1.abs_diff(540) <= 1, "{middle:?}");
    }
}
