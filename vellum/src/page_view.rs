//! GPU-scaled PDF page display.
//!
//! A rendered page is uploaded once as a grid of texture tiles and drawn with
//! `draw_buffer_rect_shared`, so the GPU's bilinear sampler scales it. No
//! window-sized CPU canvas is redrawn when the page is shown, scrolled or
//! resized; only a re-render at a new display scale produces new pixels.

use std::any::Any;
use std::sync::{Arc, Mutex};

use scarlet_ui::element::{Element, ElementRenderObject, LayoutConstraints, RenderElement};
use scarlet_ui::renderer::PaintContext;
use scarlet_ui::{Buffer, Color, Point, Rect, Size, View};
use vellum_core::Bitmap;

/// Texture side of a full tile. A power of two, so the SGFX renderer's
/// power-of-two texture capacity wastes nothing, and 4 MiB, well under the
/// Switch GM20B per-object limit.
pub const TILE_TEXTURE: u32 = 1024;
/// Page pixels a tile shows. The remaining row and column on each side are
/// copied from the neighbouring tiles, so bilinear filtering at a tile edge
/// blends the same pixels it would inside one large texture: no seams.
pub const TILE_CONTENT: u32 = TILE_TEXTURE - 2;

/// One texture tile of a rendered page.
pub struct PageTile {
    buffer: Arc<Buffer>,
    /// Shown page pixels, `[x0, y0, x1, y1)` in bitmap coordinates.
    content: [u32; 4],
    /// Shown region inside `buffer`, excluding the copied gutter.
    source: Rect,
}

/// A rendered page split into GPU tiles.
pub struct PageTiles {
    bitmap: Arc<Bitmap>,
    tiles: Vec<PageTile>,
}

impl PageTiles {
    /// Split a rendered page into tiles. This is the only per-render CPU
    /// pixel pass, and it runs once per render, not per frame.
    pub fn new(bitmap: Arc<Bitmap>) -> Self {
        let width = bitmap.width();
        let height = bitmap.height();
        let rgba = bitmap.rgba();
        let mut tiles = Vec::new();
        for (y0, y1) in tile_spans(height) {
            for (x0, x1) in tile_spans(width) {
                let gx0 = x0.saturating_sub(1);
                let gy0 = y0.saturating_sub(1);
                let gx1 = (x1 + 1).min(width);
                let gy1 = (y1 + 1).min(height);
                let tile_width = gx1 - gx0;
                let mut buffer = Buffer::from_dimensions(tile_width, gy1 - gy0);
                let words = buffer.as_mut_slice();
                for (row, y) in (gy0..gy1).enumerate() {
                    let start = (y as usize * width as usize + gx0 as usize) * 4;
                    let source = &rgba[start..start + tile_width as usize * 4];
                    let target = &mut words[row * tile_width as usize..][..tile_width as usize];
                    for (word, pixel) in target.iter_mut().zip(source.chunks_exact(4)) {
                        *word = (u32::from(pixel[3]) << 24)
                            | (u32::from(pixel[0]) << 16)
                            | (u32::from(pixel[1]) << 8)
                            | u32::from(pixel[2]);
                    }
                }
                tiles.push(PageTile {
                    buffer: Arc::new(buffer),
                    content: [x0, y0, x1, y1],
                    source: Rect::from_xywh(
                        (x0 - gx0) as f32,
                        (y0 - gy0) as f32,
                        (x1 - x0) as f32,
                        (y1 - y0) as f32,
                    ),
                });
            }
        }
        Self { bitmap, tiles }
    }

    pub fn bitmap(&self) -> &Arc<Bitmap> {
        &self.bitmap
    }
    pub fn tiles(&self) -> &[PageTile] {
        &self.tiles
    }
    fn size(&self) -> (u32, u32) {
        (self.bitmap.width(), self.bitmap.height())
    }
}

/// Split `len` pixels into consecutive tile content spans.
pub fn tile_spans(len: u32) -> Vec<(u32, u32)> {
    (0..len.div_ceil(TILE_CONTENT))
        .map(|index| {
            let start = index * TILE_CONTENT;
            (start, (start + TILE_CONTENT).min(len))
        })
        .collect()
}

/// A rectangle in whole physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// The page size that fits a physical box, preserving the aspect ratio.
pub fn contain_size(
    box_width: u32,
    box_height: u32,
    page_width: f32,
    page_height: f32,
) -> (u32, u32) {
    let page_width = page_width.max(1.0);
    let page_height = page_height.max(1.0);
    let scale = (box_width as f32 / page_width).min(box_height as f32 / page_height);
    (
        ((page_width * scale).round() as u32).max(1),
        ((page_height * scale).round() as u32).max(1),
    )
}

/// Place a page, in physical pixels, centered in a physical box.
///
/// A bitmap rendered for (nearly) this exact slot is shown at its own pixel
/// size, so it maps 1:1 to the screen. Any other bitmap, such as one from a
/// previous zoom or window size, is stretched to the fitted page size.
pub fn place_page(
    box_width: u32,
    box_height: u32,
    page_width: f32,
    page_height: f32,
    bitmap: Option<(u32, u32)>,
) -> PixelRect {
    let (mut width, mut height) = contain_size(box_width, box_height, page_width, page_height);
    if let Some((bitmap_width, bitmap_height)) = bitmap {
        let close = |shown: u32, rendered: u32| shown.abs_diff(rendered) <= (shown / 100).max(2);
        if close(width, bitmap_width) && close(height, bitmap_height) {
            width = bitmap_width;
            height = bitmap_height;
        }
    }
    PixelRect {
        x: (box_width as i32 - width as i32) / 2,
        y: (box_height as i32 - height as i32) / 2,
        width,
        height,
    }
}

/// Split a placed page into each tile's physical destination.
///
/// Tile edges are computed once per page edge, so adjacent tiles share the
/// exact same pixel boundary and can never leave a gap or overlap.
pub fn tile_destinations(
    page: PixelRect,
    bitmap: (u32, u32),
    tiles: &[PageTile],
) -> Vec<PixelRect> {
    let edge = |offset: i32, shown: u32, rendered: u32, value: u32| {
        offset
            + ((u64::from(value) * u64::from(shown) + u64::from(rendered) / 2)
                / u64::from(rendered.max(1))) as i32
    };
    tiles
        .iter()
        .map(|tile| {
            let [x0, y0, x1, y1] = tile.content;
            let left = edge(page.x, page.width, bitmap.0, x0);
            let right = edge(page.x, page.width, bitmap.0, x1);
            let top = edge(page.y, page.height, bitmap.1, y0);
            let bottom = edge(page.y, page.height, bitmap.1, y1);
            PixelRect {
                x: left,
                y: top,
                width: (right - left).max(0) as u32,
                height: (bottom - top).max(0) as u32,
            }
        })
        .collect()
}

/// Convert a physical rectangle to the logical rectangle the SGFX lowering
/// truncates back to exactly that rectangle.
///
/// The lowering truncates origin and size separately, so each value is
/// nudged a quarter pixel inward of the next integer to survive rounding.
fn logical_rect(rect: PixelRect, scale: f32) -> Rect {
    // Truncation rounds toward zero, so a negative origin (a page scrolled
    // past the top or left edge) is nudged the other way.
    let nudge = |value: i32| value as f32 + if value < 0 { -0.25 } else { 0.25 };
    Rect::from_xywh(
        nudge(rect.x) / scale,
        nudge(rect.y) / scale,
        (rect.width as f32 + 0.25) / scale,
        (rect.height as f32 + 0.25) / scale,
    )
}

/// Where a page view reports the physical size it wants its page rendered at.
pub type DisplayTarget = Arc<Mutex<Option<(usize, u32, u32)>>>;

/// A view showing one PDF page from GPU tiles.
#[derive(Clone)]
pub struct PageView {
    page: usize,
    page_size: (f32, f32),
    preferred: Size,
    tiles: Option<Arc<PageTiles>>,
    target: DisplayTarget,
}

impl PageView {
    pub fn new(
        page: usize,
        page_size: (f32, f32),
        preferred: Size,
        tiles: Option<Arc<PageTiles>>,
        target: DisplayTarget,
    ) -> Self {
        Self {
            page,
            page_size,
            preferred,
            tiles,
            target,
        }
    }
}

impl View for PageView {
    fn create_element(&self) -> Box<dyn Element> {
        Box::new(RenderElement::new(
            self.clone(),
            PageRenderObject {
                view: self.clone(),
                size: Size::new(0.0, 0.0),
            },
        ))
    }

    fn listenables(&self) -> Vec<&dyn scarlet_ui::state::Listenable> {
        Vec::new()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct PageRenderObject {
    view: PageView,
    size: Size,
}

impl PageRenderObject {
    fn physical_box(&self, scale: f32) -> (u32, u32) {
        (
            ((self.size.width * scale).round() as u32).max(1),
            ((self.size.height * scale).round() as u32).max(1),
        )
    }

    fn report_target(&self) {
        let scale = scarlet_ui::graphics::current_scale_milli().max(1) as f32 / 1000.0;
        let (box_width, box_height) = self.physical_box(scale);
        let (width, height) = contain_size(
            box_width,
            box_height,
            self.view.page_size.0,
            self.view.page_size.1,
        );
        if let Ok(mut target) = self.view.target.lock() {
            *target = Some((self.view.page, width, height));
        }
    }
}

impl ElementRenderObject for PageRenderObject {
    fn layout(&mut self, constraints: LayoutConstraints) -> Size {
        let axis = |max: f32, min: f32, preferred: f32| {
            if max.is_finite() && max > 0.0 {
                max.max(min)
            } else {
                preferred.max(min)
            }
        };
        self.size = Size::new(
            axis(
                constraints.max_width,
                constraints.min_width,
                self.view.preferred.width,
            ),
            axis(
                constraints.max_height,
                constraints.min_height,
                self.view.preferred.height,
            ),
        );
        self.report_target();
        self.size
    }

    fn size(&self) -> Size {
        self.size
    }

    fn render(&mut self) {}

    fn paint<'a>(&'a self, ctx: &mut PaintContext<'a>, origin: Point) -> bool {
        let scale = scarlet_ui::graphics::current_scale_milli().max(1) as f32 / 1000.0;
        let (box_width, box_height) = self.physical_box(scale);
        let mut page = place_page(
            box_width,
            box_height,
            self.view.page_size.0,
            self.view.page_size.1,
            self.view.tiles.as_ref().map(|tiles| tiles.size()),
        );
        page.x += (origin.x * scale).round() as i32;
        page.y += (origin.y * scale).round() as i32;
        match self.view.tiles.as_ref() {
            Some(tiles) => {
                let destinations = tile_destinations(page, tiles.size(), tiles.tiles());
                for (tile, destination) in tiles.tiles().iter().zip(destinations) {
                    ctx.draw_buffer_rect_shared(
                        logical_rect(destination, scale),
                        tile.source,
                        tile.buffer.clone(),
                        1.0,
                    );
                }
            }
            // Show blank paper while the first render is in flight.
            None => ctx.fill_rect(logical_rect(page, scale), Color::WHITE),
        }
        true
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn update(&mut self, new_view: &dyn View) -> scarlet_ui::element::UpdateResult {
        let Some(view) = new_view.as_any().downcast_ref::<PageView>() else {
            return scarlet_ui::element::UpdateResult::Replaced;
        };
        self.view = view.clone();
        self.report_target();
        scarlet_ui::element::UpdateResult::Updated
    }

    fn update_needs_layout(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bitmap(width: u32, height: u32) -> Arc<Bitmap> {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                rgba.extend_from_slice(&[(x % 256) as u8, (y % 256) as u8, 7, 255]);
            }
        }
        Arc::new(Bitmap::from_rgba(width, height, rgba).unwrap())
    }

    #[test]
    fn tile_spans_cover_every_pixel_once() {
        assert_eq!(tile_spans(1), vec![(0, 1)]);
        assert_eq!(tile_spans(TILE_CONTENT), vec![(0, TILE_CONTENT)]);
        assert_eq!(
            tile_spans(2500),
            vec![(0, 1022), (1022, 2044), (2044, 2500)]
        );
    }

    #[test]
    fn tiles_stay_power_of_two_sized_and_carry_neighbour_gutters() {
        let tiles = PageTiles::new(bitmap(2100, 1030));
        assert_eq!(tiles.tiles().len(), 3 * 2);
        for tile in tiles.tiles() {
            assert!(tile.buffer.width() <= TILE_TEXTURE);
            assert!(tile.buffer.height() <= TILE_TEXTURE);
        }
        // The second column starts at page x 1022 but its texture starts one
        // pixel earlier, so the sampler sees the left neighbour's last column.
        let second = &tiles.tiles()[1];
        assert_eq!(second.content, [1022, 0, 2044, 1022]);
        assert_eq!(second.buffer.width(), TILE_TEXTURE);
        assert_eq!(second.source, Rect::from_xywh(1.0, 0.0, 1022.0, 1022.0));
        let first_word = second.buffer.as_slice()[0];
        // RGBA (1021 % 256, 0, 7, 255) as BGRA words.
        assert_eq!(first_word, 0xff00_0000 | ((1021 % 256) << 16) | 7);
    }

    #[test]
    fn a_bitmap_rendered_for_the_slot_is_shown_one_to_one() {
        // A 2:3 page in a 1000x1404 box fits as 936x1404.
        assert_eq!(contain_size(1000, 1404, 400.0, 600.0), (936, 1404));
        let exact = place_page(1000, 1404, 400.0, 600.0, Some((935, 1403)));
        assert_eq!((exact.width, exact.height), (935, 1403));
        // A fallback from another zoom is stretched to the fitted size.
        let fallback = place_page(1000, 1404, 400.0, 600.0, Some((468, 702)));
        assert_eq!((fallback.width, fallback.height), (936, 1404));
        assert_eq!((fallback.x, fallback.y), (32, 0));
    }

    #[test]
    fn tile_destinations_share_edges_without_gaps() {
        let tiles = PageTiles::new(bitmap(2100, 30));
        // Stretch to a size where per-tile rounding would differ.
        let page = PixelRect {
            x: 3,
            y: 5,
            width: 1333,
            height: 19,
        };
        let destinations = tile_destinations(page, (2100, 30), tiles.tiles());
        assert_eq!(destinations[0].x, 3);
        for pair in destinations.windows(2) {
            assert_eq!(pair[0].x + pair[0].width as i32, pair[1].x);
        }
        let last = destinations.last().unwrap();
        assert_eq!(last.x + last.width as i32, 3 + 1333);
    }

    #[test]
    fn logical_rects_truncate_back_to_the_physical_rect() {
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0, 2.604] {
            for value in [0, 1, 7, 333, 1021, 1404, 2604] {
                let rect = logical_rect(
                    PixelRect {
                        x: value,
                        y: value,
                        width: value as u32,
                        height: value as u32,
                    },
                    scale,
                );
                assert_eq!((rect.origin.x * scale) as i32, value, "scale {scale}");
                assert_eq!((rect.size.width * scale) as i32, value, "scale {scale}");
            }
            // A page scrolled past the top-left edge has negative origins.
            for value in [-1, -7, -500, -1021, -2604] {
                let rect = logical_rect(
                    PixelRect {
                        x: value,
                        y: value,
                        width: 10,
                        height: 10,
                    },
                    scale,
                );
                assert_eq!((rect.origin.x * scale) as i32, value, "scale {scale}");
                assert_eq!((rect.origin.y * scale) as i32, value, "scale {scale}");
            }
        }
    }

    #[test]
    fn repainting_reuses_the_same_uploaded_buffers() {
        let tiles = Arc::new(PageTiles::new(bitmap(64, 64)));
        let view = PageView::new(
            0,
            (64.0, 64.0),
            Size::new(64.0, 64.0),
            Some(tiles.clone()),
            Arc::default(),
        );
        let rebuilt = view.clone();
        let identity = |view: &PageView| {
            view.tiles
                .as_ref()
                .unwrap()
                .tiles()
                .iter()
                .map(|tile| (tile.buffer.identity(), tile.buffer.revision()))
                .collect::<Vec<_>>()
        };
        assert_eq!(identity(&view), identity(&rebuilt));
    }
}
