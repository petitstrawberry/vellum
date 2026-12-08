//! ScarletUI frontend for Vellum.

use std::rc::Rc;
use std::sync::{Arc, Mutex};

#[path = "ui_edit.rs"]
mod edit_ui;
#[path = "page_view.rs"]
mod page_view;
use crate::editor::{CanvasMapping, Completion, Drag, Job, Pending, Runtime, Tool};
use page_view::PageView;
pub use page_view::{DisplayTarget, PageTiles};
use vellum_core::{
    Bitmap,
    editing::{EditOperation, EditSession},
};

use scarlet_ui::prelude::*;
use scarlet_ui::{
    Button, CanvasView, Color, KeyCode, KeyEvent, MenuBarModel, PlatformWindow, Rectangle,
    ScrollAxis, ScrollView, Size, State, Text, Window, hstack, vstack, zstack,
};
use scarlet_ui_macros::View;
use vellum_core::Document;

const APP_ID: &str = "org.scarlet-os.vellum";
const WINDOW_WIDTH: f32 = 1000.0;
const WINDOW_HEIGHT: f32 = 760.0;
const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 8.0;
/// How long a new display size must hold before the page is re-rendered.
const RENDER_SETTLE: std::time::Duration = std::time::Duration::from_millis(90);
/// Recent page renders kept as GPU tiles: the current page and neighbours.
const TILE_CACHE_PAGES: usize = 4;

/// Run the Vellum window.
pub fn run(
    document: Option<Arc<Document>>,
    initial_page: usize,
    status: String,
) -> scarlet_ui::Result<()> {
    let mut app = VellumApp::new(document, initial_page, status);
    app.run()
}

#[derive(View, Clone)]
struct VellumApp {
    document: State<Option<Arc<Document>>>,
    current_page: State<usize>,
    render_revision: State<u64>,
    zoom: State<f32>,
    fit_to_window: State<bool>,
    fullscreen: State<bool>,
    fullscreen_applied: State<bool>,
    decorations_hidden: State<bool>,
    status: State<String>,
    edited_bitmap: State<Option<Arc<Bitmap>>>,
    runtime: State<Arc<Mutex<Runtime>>>,
    tool: State<Tool>,
    drag: State<Option<Drag>>,
    canvas_focus: State<bool>,
    annotation_text: State<String>,
    annotation_size: State<String>,
    annotation_color: State<usize>,
    stroke_width: State<String>,
    resize_width: State<String>,
    resize_height: State<String>,
    aspect_lock: State<bool>,
}

impl VellumApp {
    fn new(document: Option<Arc<Document>>, initial_page: usize, status: String) -> Self {
        let page = document
            .as_ref()
            .map(|document| initial_page.min(document.page_count().saturating_sub(1)))
            .unwrap_or(0);
        let app = Self::default();
        app.document.set(document.clone());
        if let Some(document) = document.filter(|d| d.is_image()) {
            if let Ok(Some(bitmap)) = document.cached_page(0) {
                app.edited_bitmap.set(Some(bitmap.clone()));
                app.runtime.get().lock().unwrap().edit = Some(EditSession::new(bitmap));
            }
        }
        app.canvas_focus.set(true);
        app.annotation_size.set("28".into());
        app.stroke_width.set("4".into());
        app.aspect_lock.set(true);
        app.current_page.set(page);
        app.zoom.set(1.0);
        app.fit_to_window.set(true);
        app.status.set(status);
        app.prefetch_neighbors(page);
        app
    }

    fn page_count(&self) -> usize {
        self.document
            .get()
            .map(|document| document.page_count())
            .unwrap_or(0)
    }

    fn current_bitmap(&self) -> Option<Arc<vellum_core::Bitmap>> {
        if let Some(bitmap) = self.edited_bitmap.get() {
            return Some(bitmap);
        }
        let document = self.document.get()?;
        let page = self.current_page.get();
        match document.cached_page(page) {
            Ok(Some(bitmap)) => Some(bitmap),
            Ok(None) => {
                self.request_page(page);
                None
            }
            Err(_) => None,
        }
    }

    fn request_page(&self, page: usize) {
        let Some(document) = self.document.get() else {
            return;
        };

        let shared = self.runtime.get();
        let generation = shared.lock().unwrap().document;
        document.prefetch(page, move |result| {
            shared.lock().unwrap().results.push(Completion::Page {
                document: generation,
                page,
                result,
            });
        });
    }

    fn request_page_at_scale(&self, page: usize, render_scale_milli: u32) {
        let Some(document) = self.document.get() else {
            return;
        };
        if document.is_image() {
            return;
        }
        let shared = self.runtime.get();
        let generation = shared.lock().unwrap().document;
        let weak = Arc::downgrade(&document);
        document.prefetch_at_scale(page, render_scale_milli, move |result| {
            // Split the new render into GPU tiles here, on the render
            // worker, so the UI thread only uploads finished tiles.
            let tiles = result
                .as_ref()
                .ok()
                .and_then(|_| weak.upgrade())
                .and_then(|document| document.cached_render(page).ok().flatten())
                .map(|rendered| Arc::new(PageTiles::new(rendered.bitmap)));
            let mut rt = shared.lock().unwrap();
            if let Some(tiles) = tiles
                && rt.document == generation
            {
                remember_tiles(&mut rt.page_tiles, tiles);
            }
            rt.results.push(Completion::Page {
                document: generation,
                page,
                result,
            });
        });
    }

    fn prefetch_neighbors(&self, page: usize) {
        let Some(document) = self.document.get() else {
            return;
        };
        if !document.is_image() {
            // PDF pages are rendered at the size the page view lays out at.
            // Before the first layout that size is unknown, and a render at
            // a guessed scale would only delay the real one.
            // Only fitted pages are cheap enough to render ahead: a zoomed
            // page can be 4096 px and would delay the next zoom's render.
            if self.fit_to_window.get()
                && let Some(display) = self.display_box()
            {
                self.prefetch_pdf_neighbours(&document, page, display);
            }
            return;
        }
        if page > 0 {
            self.request_page(page - 1);
        }
        if page + 1 < self.page_count() {
            self.request_page(page + 1);
        }
        self.request_page(page);
    }

    /// The physical page box the PDF page view last laid out at.
    fn display_box(&self) -> Option<(u32, u32)> {
        let display = self.runtime.get().lock().unwrap().display.clone();
        let target = *display.lock().unwrap();
        target.map(|(_, width, height)| (width, height))
    }

    fn prefetch_pdf_neighbours(&self, document: &Document, page: usize, display: (u32, u32)) {
        // The worker renders the newest request first, so queue the page
        // being looked at last.
        let neighbours = [page.checked_sub(1), Some(page + 1), Some(page)];
        for neighbour in neighbours.into_iter().flatten() {
            if neighbour >= document.page_count() {
                continue;
            }
            if let Ok(scale) = document.render_scale_milli_for(neighbour, display.0, display.1) {
                self.request_page_at_scale(neighbour, scale);
            }
        }
    }

    /// Re-render the current PDF page once its display size settles.
    ///
    /// The page view reports its physical size from layout; this runs from
    /// `on_idle`. A request made while another render of the page is in
    /// flight is retried on a later tick, so the latest size always wins.
    pub(super) fn schedule_page_render(&self) {
        if self.edited_bitmap.get().is_some() {
            return;
        }
        let Some(document) = self.document.get().filter(|document| !document.is_image()) else {
            return;
        };
        let shared = self.runtime.get();
        let mut rt = shared.lock().unwrap();
        let target = *rt.display.lock().unwrap();
        let Some((page, width, height)) = target else {
            return;
        };
        if page != self.current_page.get() {
            return;
        }
        let Ok(scale) = document.render_scale_milli_for(page, width, height) else {
            return;
        };
        let generation = rt.document;
        let now = std::time::Instant::now();
        let shown = document.cached_render(page).ok().flatten();
        let since = match rt.wanted {
            Some((g, p, s, since)) if (g, p, s) == (generation, page, scale) => since,
            _ => {
                rt.wanted = Some((generation, page, scale, now));
                now
            }
        };
        if shown
            .as_ref()
            .is_some_and(|shown| shown.render_scale_milli == scale)
        {
            let prefetch =
                self.fit_to_window.get() && rt.neighbours != Some((generation, page, scale));
            if prefetch {
                rt.neighbours = Some((generation, page, scale));
            }
            drop(rt);
            // A page that was already rendered produces no completion, so
            // clear its "rendering" status here.
            self.mark_page_rendered(&document, page);
            if prefetch {
                self.prefetch_pdf_neighbours(&document, page, (width, height));
            }
            return;
        }
        // Wait for a live resize or zoom to settle before re-rendering. The
        // first render of a page is not delayed: nothing is shown yet.
        if shown.is_some() && now.duration_since(since) < RENDER_SETTLE {
            return;
        }
        if document.pending_render_scale(page).is_some() {
            return;
        }
        drop(rt);
        self.request_page_at_scale(page, scale);
    }

    /// Replace the "rendering page N" status once page N is shown.
    pub(super) fn mark_page_rendered(&self, document: &Document, page: usize) {
        let rendering = format!(
            "{} — rendering page {} of {}",
            document.title(),
            page + 1,
            document.page_count()
        );
        if self.status.get() == rendering {
            self.status.set(format!(
                "{} — page {} of {}",
                document.title(),
                page + 1,
                document.page_count()
            ));
        }
    }

    /// The GPU tiles of the current render of a PDF page, built once per render.
    fn page_tiles(&self, page: usize) -> Option<Arc<PageTiles>> {
        let document = self.document.get()?;
        let rendered = document.cached_render(page).ok().flatten()?;
        let shared = self.runtime.get();
        if let Some(tiles) = shared
            .lock()
            .unwrap()
            .page_tiles
            .iter()
            .find(|tiles| Arc::ptr_eq(tiles.bitmap(), &rendered.bitmap))
        {
            return Some(tiles.clone());
        }
        let tiles = Arc::new(PageTiles::new(rendered.bitmap));
        remember_tiles(&mut shared.lock().unwrap().page_tiles, tiles.clone());
        Some(tiles)
    }

    fn move_page(&self, delta: isize) {
        let Some(document) = self.document.get() else {
            return;
        };
        let current = self.current_page.get();
        let last = document.page_count().saturating_sub(1);
        let target = if delta.is_negative() {
            current.saturating_sub(delta.unsigned_abs())
        } else {
            current.saturating_add(delta as usize).min(last)
        };
        if target == current {
            return;
        }

        self.current_page.set(target);
        self.status.set(format!(
            "{} — rendering page {} of {}",
            document.title(),
            target + 1,
            document.page_count()
        ));
        self.prefetch_neighbors(target);
    }

    fn set_zoom(&self, zoom: f32) {
        let dimensions = self
            .edited_bitmap
            .get()
            .map(|b| (b.width() as f32, b.height() as f32))
            .or_else(|| {
                self.document
                    .get()
                    .and_then(|d| d.page_dimensions(self.current_page.get()).ok())
            });
        let limit = dimensions
            .map(|(w, h)| (8_388_608.0 / (w * h).max(1.0)).sqrt().min(MAX_ZOOM))
            .unwrap_or(MAX_ZOOM);
        let zoom = if zoom.is_finite() {
            zoom.max(MIN_ZOOM).min(limit)
        } else {
            1.0f32.min(limit)
        };
        self.fit_to_window.set(false);
        self.zoom.set(zoom);
    }

    fn change_zoom(&self, factor: f32) {
        self.set_zoom(self.zoom.get() * factor);
    }

    fn fit_to_window(&self) {
        self.fit_to_window.set(true);
    }

    fn set_fullscreen_mode(&self, fullscreen: bool) {
        self.fullscreen.set(fullscreen);
    }

    fn toggle_fullscreen(&self) {
        self.set_fullscreen_mode(!self.fullscreen.get());
    }

    /// Draw the editable raster image. PDF pages use [`PageView`] instead.
    fn draw_canvas(&self, buffer: &mut [u8], width: u32, height: u32) {
        if let Some(bitmap) = self.edited_bitmap.get() {
            let scale = scarlet_ui::graphics::current_scale_milli().max(1) as f32 / 1000.0;
            let mapping = CanvasMapping {
                width: width as f32 / scale,
                height: height as f32 / scale,
                image_width: bitmap.width(),
                image_height: bitmap.height(),
            };
            self.runtime.get().lock().unwrap().mapping = mapping;
            draw_bitmap_to_canvas(buffer, width, height, Some(&bitmap));
            self.draw_selection(buffer, width, height, mapping);
            return;
        }
        fill_canvas(buffer, [38, 40, 46, 255]);
    }

    fn capture_key(&self, event: KeyEvent) -> bool {
        if matches!(
            event,
            KeyEvent::Pressed {
                keycode: KeyCode::F(11) | KeyCode::Escape,
                ..
            }
        ) || matches!(event, KeyEvent::Pressed { modifiers, .. } if modifiers.primary())
        {
            self.handle_key(event)
        } else {
            false
        }
    }

    fn handle_key(&self, event: KeyEvent) -> bool {
        if self.edit_key(event.clone()) {
            return true;
        }
        match event {
            KeyEvent::Pressed { keycode, .. } => match keycode {
                KeyCode::F(11) => {
                    self.toggle_fullscreen();
                    true
                }
                KeyCode::Escape if self.fullscreen.get() => {
                    self.set_fullscreen_mode(false);
                    true
                }
                KeyCode::Left | KeyCode::PageUp => {
                    self.move_page(-1);
                    true
                }
                KeyCode::Right | KeyCode::PageDown | KeyCode::Space => {
                    self.move_page(1);
                    true
                }
                KeyCode::Home => {
                    let current = self.current_page.get();
                    self.move_page(-(current as isize));
                    true
                }
                KeyCode::End => {
                    let remaining = self
                        .page_count()
                        .saturating_sub(1)
                        .saturating_sub(self.current_page.get());
                    self.move_page(remaining as isize);
                    true
                }
                _ => false,
            },
            KeyEvent::Char { c: '+' | '=' } => {
                self.change_zoom(1.25);
                true
            }
            KeyEvent::Char { c: '-' | '_' } => {
                self.change_zoom(0.8);
                true
            }
            KeyEvent::Char { c: '0' } => {
                self.set_zoom(1.0);
                true
            }
            _ => false,
        }
    }

    fn content(&self) -> impl View + Clone + use<> {
        let is_pdf = self.edited_bitmap.get().is_none()
            && self
                .document
                .get()
                .is_some_and(|document| !document.is_image());
        let bitmap = if is_pdf { None } else { self.current_bitmap() };
        let zoom = self.zoom.get();
        let fit_to_window = self.fit_to_window.get();
        let page = self.current_page.get();
        let (page_width, page_height) = bitmap
            .as_ref()
            .filter(|_| self.edited_bitmap.get().is_some())
            .map(|b| (b.width() as f32, b.height() as f32))
            .or_else(|| {
                self.document
                    .get()
                    .and_then(|d| d.page_dimensions(page).ok())
            })
            .unwrap_or((640.0, 480.0));
        let (canvas_width, canvas_height, content_width, content_height) =
            canvas_layout_dimensions(page_width, page_height, zoom, fit_to_window);

        let key_app = self.clone();
        let navigation_app = self.clone();
        let page_count = self.page_count();
        let fullscreen_mode = self.fullscreen.get();
        let zoom_label = if fit_to_window {
            String::from("Fit")
        } else {
            format!("{}%", (zoom * 100.0).round() as u32)
        };
        let document_info = if let Some(bitmap) = self.edited_bitmap.get() {
            format!("{} × {} px · {zoom_label}", bitmap.width(), bitmap.height())
        } else if page_count > 0 {
            format!("{} / {} · {zoom_label}", page + 1, page_count)
        } else {
            String::new()
        };
        let canvas_app = self.clone();
        let pointer = self.clone();
        let canvas = CanvasView::new(
            canvas_width,
            canvas_height,
            Rc::new(move |buffer, width, height| {
                canvas_app.draw_canvas(buffer, width, height);
            }),
        )
        .on_event(move |event| pointer.image_event(event))
        .focusable(self.canvas_focus.clone());
        let page_view = PageView::new(
            page,
            (page_width, page_height),
            Size::new(canvas_width, canvas_height),
            if is_pdf { self.page_tiles(page) } else { None },
            self.runtime.get().lock().unwrap().display.clone(),
        )
        .focusable(self.canvas_focus.clone());
        let canvas_content = scarlet_ui::if_view!(
            is_pdf,
            zstack! {
                page_view.frame(content_width, content_height),
            }
            .alignment(Alignment::Center),
            zstack! {
                canvas.frame(content_width, content_height),
            }
            .alignment(Alignment::Center)
        );
        let scroll = ScrollView::new(canvas_content).axes(ScrollAxis::Both);
        let scroll = if fit_to_window {
            scroll
        } else {
            scroll.content_size(content_width, content_height)
        };

        let hidden_status = Rectangle::new()
            .fill(Color::TRANSPARENT)
            .frame(f32::INFINITY, 0.0);
        let status = scarlet_ui::if_view!(
            !fullscreen_mode,
            hstack! {
                Text::from_state(self.status.clone()).font_size(12.0),
                Spacer::new(),
                Text::new(document_info).font_size(11.0)
                    .color(ColorPalette::default().text_secondary()),
            }
            .spacing(12.0)
            .padding(6.0)
            .frame(f32::INFINITY, 28.0),
            hidden_status
        );
        let document_view = scarlet_ui::if_view!(page_count > 0,
            scroll.frame(f32::INFINITY, f32::INFINITY),
            vstack! {
                Spacer::new(),
                Text::new("Open an image or PDF").font_size(24.0).color(ColorPalette::default().text_primary()),
                Text::new("View documents, crop images, and add annotations.").font_size(12.0).color(ColorPalette::default().text_secondary()),
                Text::new("File → Open…").font_size(13.0),
                Text::from_state(self.status.clone()).font_size(12.0).color(ColorPalette::default().text_secondary()),
                Spacer::new(),
            }.spacing(18.0).padding(28.0).frame(f32::INFINITY, f32::INFINITY)
                .background(ColorPalette::default().surface_variant())
        );
        vstack! {
            document_view.background(Color::rgb(38, 40, 46)),
            status,
        }
        .frame(f32::INFINITY, f32::INFINITY)
        .on_event_capture(move |event| {
            if let scarlet_ui::Event::Keyboard(event) = event {
                key_app.capture_key(event.clone())
            } else {
                false
            }
        })
        .on_event(move |event| {
            if let scarlet_ui::Event::Keyboard(event) = event {
                navigation_app.handle_key(event.clone())
            } else {
                false
            }
        })
    }
}

fn canvas_layout_dimensions(
    page_width: f32,
    page_height: f32,
    zoom: f32,
    fit_to_window: bool,
) -> (f32, f32, f32, f32) {
    let page_width = if page_width.is_finite() && page_width > 0.0 {
        page_width
    } else {
        640.0
    };
    let page_height = if page_height.is_finite() && page_height > 0.0 {
        page_height
    } else {
        480.0
    };

    if fit_to_window {
        let cap = (8_388_608.0 / (page_width * page_height)).sqrt().min(1.0);
        return (
            page_width * cap,
            page_height * cap,
            f32::INFINITY,
            f32::INFINITY,
        );
    }

    let zoom = if zoom.is_finite() && zoom > 0.0 {
        zoom
    } else {
        1.0
    };
    let width = (page_width * zoom).max(1.0);
    let height = (page_height * zoom).max(1.0);
    let cap = (8_388_608.0 / (width * height)).sqrt().min(1.0);
    let width = width * cap;
    let height = height * cap;
    (width, height, width, height)
}

fn fill_canvas(buffer: &mut [u8], color: [u8; 4]) {
    for pixel in buffer.chunks_exact_mut(4) {
        pixel.copy_from_slice(&color);
    }
}

/// Keep a render's tiles, dropping the oldest beyond the cache size.
fn remember_tiles(cache: &mut Vec<Arc<PageTiles>>, tiles: Arc<PageTiles>) {
    cache.retain(|cached| !Arc::ptr_eq(cached.bitmap(), tiles.bitmap()));
    cache.push(tiles);
    let excess = cache.len().saturating_sub(TILE_CACHE_PAGES);
    cache.drain(..excess);
}

fn draw_bitmap_to_canvas(
    buffer: &mut [u8],
    canvas_width: u32,
    canvas_height: u32,
    bitmap: Option<&vellum_core::Bitmap>,
) {
    fill_canvas(buffer, [38, 40, 46, 255]);

    let Some(bitmap) = bitmap else {
        return;
    };
    let source_width = bitmap.width();
    let source_height = bitmap.height();
    if source_width == 0 || source_height == 0 || canvas_width == 0 || canvas_height == 0 {
        return;
    }

    let scale_x = canvas_width as f32 / source_width as f32;
    let scale_y = canvas_height as f32 / source_height as f32;
    let scale = scale_x.min(scale_y).max(0.001);
    let draw_width = ((source_width as f32 * scale).round() as u32)
        .max(1)
        .min(canvas_width);
    let draw_height = ((source_height as f32 * scale).round() as u32)
        .max(1)
        .min(canvas_height);
    let offset_x = (canvas_width - draw_width) / 2;
    let offset_y = (canvas_height - draw_height) / 2;
    let source = bitmap.rgba();

    for y in 0..draw_height {
        let source_y = ((u64::from(y) * u64::from(source_height)) / u64::from(draw_height))
            .min(u64::from(source_height - 1)) as usize;
        for x in 0..draw_width {
            let source_x = ((u64::from(x) * u64::from(source_width)) / u64::from(draw_width))
                .min(u64::from(source_width - 1)) as usize;
            let source_offset = (source_y * source_width as usize + source_x) * 4;
            let destination_offset = ((u64::from(offset_y + y) * u64::from(canvas_width)
                + u64::from(offset_x + x))
                * 4) as usize;
            let Some(pixel) = source.get(source_offset..source_offset + 4) else {
                continue;
            };
            let Some(destination) = buffer.get_mut(destination_offset..destination_offset + 4)
            else {
                continue;
            };
            destination.copy_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::canvas_layout_dimensions;
    use super::*;

    #[test]
    fn space_activates_focused_controls_before_viewer_navigation() {
        use scarlet_ui::event::KeyModifiers;
        use scarlet_ui::pipeline::RenderingPipeline;
        let app = VellumApp::new(None, 0, String::new());
        let capture = app.clone();
        let navigation = app.clone();
        let activations = State::new(scarlet_ui::StateId::new(0x76656c6c), 0usize);
        let clicked = activations.clone();
        let view = Button::new("Rotate")
            .on_click(move || clicked.update(|count| *count += 1))
            .on_event_capture(move |event| {
                matches!(event, scarlet_ui::Event::Keyboard(key) if capture.capture_key(*key))
            })
            .on_event(move |event| {
                matches!(event, scarlet_ui::Event::Keyboard(key) if navigation.handle_key(*key))
            });
        let mut pipeline = RenderingPipeline::new();
        pipeline.set_root(
            Window::new("test", view)
                .decorated(false)
                .size(Size::new(200.0, 80.0))
                .create_element(),
        );
        pipeline.layout_initial();
        pipeline.handle_event(&scarlet_ui::Event::Keyboard(KeyEvent::Pressed {
            keycode: KeyCode::Tab,
            modifiers: KeyModifiers::empty(),
        }));
        pipeline.handle_event(&scarlet_ui::Event::Keyboard(KeyEvent::Pressed {
            keycode: KeyCode::Space,
            modifiers: KeyModifiers::empty(),
        }));
        pipeline.handle_event(&scarlet_ui::Event::Keyboard(KeyEvent::Released {
            keycode: KeyCode::Space,
            modifiers: KeyModifiers::empty(),
        }));
        assert_eq!(activations.get(), 1);
    }

    fn two_page_pdf() -> std::path::PathBuf {
        let content = "0 0 0 rg 10 10 50 50 re f";
        let objects = [
            String::from("<< /Type /Catalog /Pages 2 0 R >>"),
            String::from("<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >>"),
            String::from("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 4 0 R >>"),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
            String::from("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 4 0 R >>"),
        ];
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", index + 1).as_bytes());
        }
        let xref = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 6\n0000000000 65535 f \n").as_bytes());
        for offset in offsets {
            pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
        );
        let path =
            std::env::temp_dir().join(format!("vellum-ui-schedule-{}.pdf", std::process::id()));
        std::fs::write(&path, pdf).unwrap();
        path
    }

    /// Tick the scheduler until the current page shows `scale`.
    fn settle(app: &VellumApp, page: usize, scale: u32) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            app.poll_editor();
            app.schedule_page_render();
            let document = app.document.get().unwrap();
            if document
                .cached_render(page)
                .unwrap()
                .is_some_and(|shown| shown.render_scale_milli == scale)
                && document.pending_render_scale(page).is_none()
            {
                app.poll_editor();
                app.schedule_page_render();
                return;
            }
            assert!(std::time::Instant::now() < deadline, "render never settled");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn page_renders_follow_the_settled_display_size() {
        let path = two_page_pdf();
        let document = Document::open(&path).unwrap();
        let app = VellumApp::new(Some(document.clone()), 0, String::new());
        let display = app.runtime.get().lock().unwrap().display.clone();

        // The page view lays out at 400x200 physical pixels: scale 2.
        *display.lock().unwrap() = Some((0, 400, 200));
        settle(&app, 0, 2_000);
        let shown = document.cached_render(0).unwrap().unwrap();
        assert_eq!((shown.bitmap.width(), shown.bitmap.height()), (400, 200));
        // Fitted pages prefetch their neighbour at the same display size.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while document
            .cached_render(1)
            .unwrap()
            .is_none_or(|next| next.render_scale_milli != 2_000)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "neighbour not prefetched"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        // A resize re-renders once the new size settles, latest size wins.
        *display.lock().unwrap() = Some((0, 300, 150));
        app.schedule_page_render();
        *display.lock().unwrap() = Some((0, 500, 250));
        settle(&app, 0, 2_500);
        // Page 0 at 2.0 and 2.5, page 1 at 2.0: the 1.5 size never rendered.
        assert_eq!(document.render_stats(), (3, 1));

        // Moving to an already rendered page clears its "rendering" status.
        app.move_page(1);
        *display.lock().unwrap() = Some((1, 400, 200));
        settle(&app, 1, 2_000);
        assert!(
            !app.status.get().contains("rendering"),
            "{}",
            app.status.get()
        );
        drop(app);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn fit_canvas_keeps_a_finite_preferred_size() {
        let (canvas_width, canvas_height, frame_width, frame_height) =
            canvas_layout_dimensions(424.0, 424.0, 1.0, true);

        assert_eq!((canvas_width, canvas_height), (424.0, 424.0));
        assert!(frame_width.is_infinite());
        assert!(frame_height.is_infinite());
    }

    #[test]
    fn invalid_document_dimensions_use_a_finite_fallback() {
        let (canvas_width, canvas_height, _, _) =
            canvas_layout_dimensions(f32::INFINITY, f32::NAN, f32::NAN, true);

        assert_eq!((canvas_width, canvas_height), (640.0, 480.0));
    }
}

impl Application for VellumApp {
    fn on_window_sync(&mut self, ctx: &WindowContext, window: &mut dyn PlatformWindow) {
        if ctx.scene_key.as_str() != "main" {
            return;
        }
        self.sync_title(window);
        let desired = self.fullscreen.get();
        let applied = self.fullscreen_applied.get();

        if desired == applied {
            return;
        }

        if window.set_fullscreen(desired).is_ok() {
            self.fullscreen_applied.set(desired);
        } else {
            self.fullscreen.set(applied);
            self.status.set(if desired {
                String::from("Could not enter fullscreen")
            } else {
                String::from("Could not leave fullscreen")
            });
        }
    }

    fn on_window_fullscreen_changed(&mut self, ctx: &WindowContext, fullscreen: bool) {
        if ctx.scene_key.as_str() != "main" {
            return;
        }
        self.fullscreen.set(fullscreen);
        self.fullscreen_applied.set(fullscreen);
        self.decorations_hidden.set(fullscreen);
    }

    fn on_window_resize(&mut self, ctx: &WindowContext, _width: u32, _height: u32) {
        if ctx.scene_key.as_str() != "main" {
            return;
        }
        let fullscreen = self.fullscreen.get();

        if self.fullscreen_applied.get() == fullscreen
            && self.decorations_hidden.get() != fullscreen
        {
            self.decorations_hidden.set(fullscreen);
        }
    }

    fn on_window_created(&mut self, ctx: &WindowContext, _: &mut dyn PlatformWindow) {
        if ctx.scene_key.as_str() == "main" {
            self.runtime.get().lock().unwrap().owner = Some(ctx.window_id);
        }
    }
    fn on_window_close_requested(&mut self, ctx: &WindowContext) -> bool {
        if ctx.scene_key.as_str() == "main" {
            self.request_transition(Pending::Close);
            false
        } else {
            if ctx.scene_key.as_str() == "confirm" {
                self.cancel_pending();
            }
            true
        }
    }
    fn on_idle(&mut self) {
        self.poll_editor();
        self.schedule_page_render();
    }
    fn scenes(&self) -> impl Scene {
        scarlet_ui::scenes! {
            Window::new(self.window_title(), self.content()).scene_key("main")
                .app_id(APP_ID).menu_bar(self.editor_menu())
                .decorated(!self.decorations_hidden.get())
                .min_size(Size::new(850.0,560.0))
                .size(Size::new(WINDOW_WIDTH,WINDOW_HEIGHT)),
            Window::new("Save Changes — Vellum",self.confirm_content()).scene_key("confirm")
                .open_at_launch(false).app_id(APP_ID).size(Size::new(560.0,230.0)),
            Window::new("Resize Image — Vellum",self.resize_content()).scene_key("resize")
                .open_at_launch(false).app_id(APP_ID).size(Size::new(440.0,340.0))
                .min_size(Size::new(440.0,340.0)),
            Window::new("Text Annotation — Vellum",self.text_content()).scene_key("text")
                .open_at_launch(false).app_id(APP_ID).size(Size::new(540.0,340.0))
                .min_size(Size::new(540.0,340.0)),
        }
    }

    fn debug_logging(&self) -> bool {
        false
    }
}
