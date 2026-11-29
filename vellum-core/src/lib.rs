//! Vellum's pure-Rust document loading and rasterization core.
//!
//! Loading and editing have no window-system dependency. Native export uses
//! Scarlet filesystem capabilities where its standard library lacks them. It decodes common raster image formats with `image` and rasterizes
//! PDF pages with `hayro`, so the same document model can be used by the
//! ScarletUI frontends and headless tests.

pub mod editing;
mod native_fs;
mod save;

use std::fmt::{Display, Formatter};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use hayro::hayro_interpret::{InterpreterSettings, hayro_syntax::Pdf};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{RenderCache, RenderSettings, render};

// Use 144 DPI for synchronous/headless renders. The UI can request a more
// precise scale based on the physical Canvas dimensions.
pub const DEFAULT_PDF_RENDER_SCALE_MILLI: u32 = 2_000;
const PDF_MAX_DIMENSION: f32 = 4096.0;
const MAX_BITMAP_PIXELS: u64 = 64 * 1024 * 1024;

/// A decoded, row-major RGBA8 bitmap.
#[derive(Clone, Debug)]
pub struct Bitmap {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl Bitmap {
    /// Construct a bitmap from tightly packed RGBA8 pixels.
    pub fn from_rgba(width: u32, height: u32, rgba: Vec<u8>) -> Result<Self, DocumentError> {
        let pixel_count = u64::from(width)
            .checked_mul(u64::from(height))
            .ok_or_else(|| DocumentError::new("bitmap dimensions overflow"))?;
        if pixel_count == 0 {
            return Err(DocumentError::new("bitmap dimensions must be non-zero"));
        }
        if pixel_count > MAX_BITMAP_PIXELS {
            return Err(DocumentError::new("bitmap is too large to display"));
        }
        let expected_len = pixel_count
            .checked_mul(4)
            .and_then(|size| usize::try_from(size).ok())
            .ok_or_else(|| DocumentError::new("bitmap buffer size overflow"))?;
        if rgba.len() != expected_len {
            return Err(DocumentError::new("bitmap buffer has an invalid length"));
        }

        Ok(Self {
            width,
            height,
            rgba,
        })
    }

    /// Return the bitmap width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Return the bitmap height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Return the packed RGBA8 pixels.
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    /// Convert the bitmap to the BGRA words expected by ScarletUI.
    ///
    /// The returned words are in native little-endian byte order, with byte 0
    /// blue, byte 1 green, byte 2 red, and byte 3 alpha.
    pub fn to_bgra_words(&self) -> Vec<u32> {
        self.rgba
            .chunks_exact(4)
            .map(|pixel| {
                (u32::from(pixel[3]) << 24)
                    | (u32::from(pixel[0]) << 16)
                    | (u32::from(pixel[1]) << 8)
                    | u32::from(pixel[2])
            })
            .collect()
    }

    /// Save the bitmap as a PNG file.
    pub fn save_png(&self, path: impl AsRef<Path>) -> Result<(), DocumentError> {
        // Existing destinations are staged and synchronized before replacement.
        // New paths are exclusively reserved before encoding to prevent a late
        // publication from overwriting a file created by another writer.
        // Directory-entry persistence after power loss is not guaranteed.

        save::save_png(self, path.as_ref())
    }
}

/// Errors returned while opening or rasterizing a document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentError(String);

impl DocumentError {
    /// Create an error for document work, including failures to start a worker.
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl Display for DocumentError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for DocumentError {}

type PrefetchCallback = Box<dyn FnOnce(Result<(), DocumentError>) + Send + 'static>;

struct RenderRequest {
    index: usize,
    render_scale_milli: u32,
    callback: PrefetchCallback,
}

#[derive(Clone)]
struct CachedPage {
    render_scale_milli: u32,
    bitmap: Arc<Bitmap>,
}

/// A rendered PDF page and the render scale it was rasterized at.
#[derive(Clone, Debug)]
pub struct RenderedPage {
    /// Render scale in thousandths: 1000 renders one PDF point per pixel.
    pub render_scale_milli: u32,
    /// Rasterized page pixels.
    pub bitmap: Arc<Bitmap>,
}

/// Shared PDF state. The document owns it, and so does its render worker.
///
/// hayro's `RenderCache` holds `Rc`s and borrows from the parsed PDF, so it
/// cannot be stored here. The single long-lived worker thread owns it for
/// the whole document lifetime instead, so fonts, glyph outlines, color
/// spaces and shadings are parsed once per document, not once per render.
struct PdfState {
    pdf: Arc<Pdf>,
    cache: Mutex<Vec<Option<CachedPage>>>,
    errors: Mutex<Vec<Option<(u32, DocumentError)>>>,
    pending: Mutex<Vec<Option<u32>>>,
    queue: Mutex<Vec<RenderRequest>>,
    wake: Condvar,
    worker_running: AtomicBool,
    shutdown: AtomicBool,
    renders: std::sync::atomic::AtomicUsize,
    render_caches: std::sync::atomic::AtomicUsize,
}

enum DocumentSource {
    Image(Arc<Bitmap>),
    Pdf(Arc<PdfState>),
}

/// A document that can be displayed one page at a time.
pub struct Document {
    path: PathBuf,
    title: String,
    page_count: usize,
    source: DocumentSource,
}

impl Drop for Document {
    fn drop(&mut self) {
        // The worker owns only the shared PDF state, never the document, so
        // dropping the last document handle is what lets it exit.
        if let DocumentSource::Pdf(state) = &self.source {
            state.shutdown.store(true, Ordering::Release);
            if let Ok(queue) = state.queue.lock() {
                drop(queue);
                state.wake.notify_all();
            }
        }
    }
}

impl Document {
    /// Open an image or PDF document from a filesystem path.
    pub fn open(path: impl AsRef<Path>) -> Result<Arc<Self>, DocumentError> {
        let path = path.as_ref();
        // A growing file or a special file must not cause an unbounded read.
        use std::io::Read;
        const MAX_INPUT_BYTES: u64 = 128 * 1024 * 1024;
        let metadata = std::fs::metadata(path)
            .map_err(|error| DocumentError::new(format!("could not read document: {error}")))?;
        if !metadata.is_file() {
            return Err(DocumentError::new("document is not a regular file"));
        }
        if metadata.len() > MAX_INPUT_BYTES {
            return Err(DocumentError::new(
                "documents larger than 128 MiB are not supported",
            ));
        }
        let file = std::fs::File::open(path)
            .map_err(|error| DocumentError::new(format!("could not read document: {error}")))?;
        if !file
            .metadata()
            .map_err(|e| DocumentError::new(e.to_string()))?
            .is_file()
        {
            return Err(DocumentError::new("document is not a regular file"));
        }
        let mut bytes = Vec::new();
        file.take(MAX_INPUT_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| DocumentError::new(format!("could not read document: {error}")))?;
        if bytes.len() as u64 > MAX_INPUT_BYTES {
            return Err(DocumentError::new(
                "documents larger than 128 MiB are not supported",
            ));
        }
        let title = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| String::from("Untitled"));

        if is_pdf(path, &bytes) {
            let pdf = Pdf::new(bytes)
                .map_err(|error| DocumentError::new(format!("could not parse PDF: {error:?}")))?;
            let page_count = pdf.pages().len();
            if page_count == 0 {
                return Err(DocumentError::new("PDF has no pages"));
            }
            return Ok(Arc::new(Self {
                path: path.to_path_buf(),
                title,
                page_count,
                source: DocumentSource::Pdf(Arc::new(PdfState {
                    pdf: Arc::new(pdf),
                    cache: Mutex::new(vec![None; page_count]),
                    errors: Mutex::new(vec![None; page_count]),
                    pending: Mutex::new(vec![None; page_count]),
                    queue: Mutex::new(Vec::new()),
                    wake: Condvar::new(),
                    worker_running: AtomicBool::new(false),
                    shutdown: AtomicBool::new(false),
                    renders: std::sync::atomic::AtomicUsize::new(0),
                    render_caches: std::sync::atomic::AtomicUsize::new(0),
                })),
            }));
        }

        let mut reader = image::ImageReader::new(std::io::Cursor::new(&bytes))
            .with_guessed_format()
            .map_err(|error| DocumentError::new(format!("could not identify image: {error}")))?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(32_768);
        limits.max_image_height = Some(32_768);
        limits.max_alloc = Some(MAX_BITMAP_PIXELS * 4);
        reader.limits(limits);
        let decoded = reader
            .decode()
            .map_err(|error| DocumentError::new(format!("could not decode image: {error}")))?;
        let rgba = decoded.into_rgba8();
        let bitmap = Arc::new(Bitmap::from_rgba(
            rgba.width(),
            rgba.height(),
            rgba.into_raw(),
        )?);

        Ok(Arc::new(Self {
            path: path.to_path_buf(),
            title,
            page_count: 1,
            source: DocumentSource::Image(bitmap),
        }))
    }

    /// Whether this document is a single raster image, rather than a PDF.
    pub fn is_image(&self) -> bool {
        matches!(&self.source, DocumentSource::Image(_))
    }

    /// Return the original document path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return the display title, normally the filename.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Return the number of pages. Raster images have one page.
    pub fn page_count(&self) -> usize {
        self.page_count
    }

    /// Return the unscaled page dimensions in PDF points or image pixels.
    pub fn page_dimensions(&self, index: usize) -> Result<(f32, f32), DocumentError> {
        if index >= self.page_count {
            return Err(DocumentError::new("page index is out of range"));
        }

        match &self.source {
            DocumentSource::Image(bitmap) => Ok((bitmap.width() as f32, bitmap.height() as f32)),
            DocumentSource::Pdf(state) => state
                .pdf
                .pages()
                .get(index)
                .map(|page| page.render_dimensions())
                .ok_or_else(|| DocumentError::new("page index is out of range")),
        }
    }

    /// Return the PDF render scale needed to cover a physical Canvas size.
    pub fn render_scale_milli_for(
        &self,
        index: usize,
        physical_width: u32,
        physical_height: u32,
    ) -> Result<u32, DocumentError> {
        let (page_width, page_height) = self.page_dimensions(index)?;
        match &self.source {
            DocumentSource::Image(_) => Ok(1_000),
            DocumentSource::Pdf(_) => {
                let scale = (physical_width.max(1) as f32 / page_width.max(1.0))
                    .min(physical_height.max(1) as f32 / page_height.max(1.0));
                Ok(normalize_render_scale_milli(
                    page_width,
                    page_height,
                    (scale * 1_000.0).round() as u32,
                ))
            }
        }
    }

    /// Return the exact pixel size a PDF page renders to at a scale.
    ///
    /// The scale is normalized first, exactly as a render request is, so the
    /// result matches the bitmap that [`Document::prefetch_at_scale`] makes.
    pub fn rendered_page_size(
        &self,
        index: usize,
        render_scale_milli: u32,
    ) -> Result<(u32, u32), DocumentError> {
        let (width, height) = self.page_dimensions(index)?;
        match &self.source {
            DocumentSource::Image(bitmap) => Ok((bitmap.width(), bitmap.height())),
            DocumentSource::Pdf(_) => Ok(rendered_pixel_size(
                width,
                height,
                normalize_render_scale_milli(width, height, render_scale_milli),
            )),
        }
    }

    /// Return a page only when it has already been rendered.
    ///
    /// Unlike [`Document::page`], this method never starts a synchronous PDF
    /// render. It is intended for UI code that must remain responsive while a
    /// background render is in progress.
    pub fn cached_page(&self, index: usize) -> Result<Option<Arc<Bitmap>>, DocumentError> {
        Ok(self.cached_render(index)?.map(|rendered| rendered.bitmap))
    }

    /// Return the most recent render of a page at whatever scale it has.
    ///
    /// UI code shows this, stretched on the GPU, while a render at the
    /// current display scale is still in progress.
    pub fn cached_render(&self, index: usize) -> Result<Option<RenderedPage>, DocumentError> {
        if index >= self.page_count {
            return Err(DocumentError::new("page index is out of range"));
        }

        match &self.source {
            DocumentSource::Image(bitmap) => Ok(Some(RenderedPage {
                render_scale_milli: 1_000,
                bitmap: bitmap.clone(),
            })),
            DocumentSource::Pdf(state) => {
                let cache = state
                    .cache
                    .lock()
                    .map_err(|_| DocumentError::new("PDF page cache is poisoned"))?;
                if let Some(Some(cached)) = cache.get(index) {
                    return Ok(Some(RenderedPage {
                        render_scale_milli: cached.render_scale_milli,
                        bitmap: cached.bitmap.clone(),
                    }));
                }
                drop(cache);

                let errors = state
                    .errors
                    .lock()
                    .map_err(|_| DocumentError::new("PDF render errors are poisoned"))?;
                if let Some(Some((_, error))) = errors.get(index) {
                    return Err(error.clone());
                }
                Ok(None)
            }
        }
    }

    /// Return a page only when the requested render scale is cached.
    pub fn cached_page_at_scale(
        &self,
        index: usize,
        render_scale_milli: u32,
    ) -> Result<Option<Arc<Bitmap>>, DocumentError> {
        if index >= self.page_count {
            return Err(DocumentError::new("page index is out of range"));
        }

        match &self.source {
            DocumentSource::Image(bitmap) => Ok(Some(bitmap.clone())),
            DocumentSource::Pdf(state) => {
                let render_scale_milli =
                    normalized_render_scale_for_page(&state.pdf, index, render_scale_milli)?;
                let cache = state
                    .cache
                    .lock()
                    .map_err(|_| DocumentError::new("PDF page cache is poisoned"))?;
                if let Some(Some(cached)) = cache.get(index)
                    && cached.render_scale_milli == render_scale_milli
                {
                    return Ok(Some(cached.bitmap.clone()));
                }
                drop(cache);

                let errors = state
                    .errors
                    .lock()
                    .map_err(|_| DocumentError::new("PDF render errors are poisoned"))?;
                if let Some(Some((failed_scale, error))) = errors.get(index)
                    && *failed_scale == render_scale_milli
                {
                    return Err(error.clone());
                }
                Ok(None)
            }
        }
    }

    /// Return the scale a page is being rendered at, if a render is queued
    /// or in progress.
    pub fn pending_render_scale(&self, index: usize) -> Option<u32> {
        match &self.source {
            DocumentSource::Image(_) => None,
            DocumentSource::Pdf(state) => state
                .pending
                .lock()
                .ok()
                .and_then(|pending| pending.get(index).copied().flatten()),
        }
    }

    /// Request a page to be rendered in the document's background worker.
    ///
    /// Repeated requests for a cached or in-flight page are ignored. The
    /// callback is called once after a newly queued request finishes.
    pub fn prefetch<F>(self: &Arc<Self>, index: usize, callback: F)
    where
        F: FnOnce(Result<(), DocumentError>) + Send + 'static,
    {
        self.prefetch_at_scale(index, DEFAULT_PDF_RENDER_SCALE_MILLI, callback);
    }

    /// Request a page at a specific PDF render scale in the background.
    ///
    /// A request is ignored while the same page is already queued or in
    /// progress at any scale; callers re-request the latest scale once that
    /// render finishes, so a live resize renders only its final size.
    pub fn prefetch_at_scale<F>(
        self: &Arc<Self>,
        index: usize,
        render_scale_milli: u32,
        callback: F,
    ) where
        F: FnOnce(Result<(), DocumentError>) + Send + 'static,
    {
        if index >= self.page_count {
            callback(Err(DocumentError::new("page index is out of range")));
            return;
        }

        let DocumentSource::Pdf(state) = &self.source else {
            return;
        };
        let render_scale_milli =
            match normalized_render_scale_for_page(&state.pdf, index, render_scale_milli) {
                Ok(render_scale_milli) => render_scale_milli,
                Err(error) => {
                    callback(Err(error));
                    return;
                }
            };
        let mut pending = match state.pending.lock() {
            Ok(pending) => pending,
            Err(_) => {
                callback(Err(DocumentError::new("PDF render state is poisoned")));
                return;
            }
        };

        if pending.get(index).is_some_and(|pending| pending.is_some()) {
            return;
        }

        let cache = match state.cache.lock() {
            Ok(cache) => cache,
            Err(_) => {
                callback(Err(DocumentError::new("PDF page cache is poisoned")));
                return;
            }
        };

        if cache
            .get(index)
            .and_then(Option::as_ref)
            .is_some_and(|cached| cached.render_scale_milli == render_scale_milli)
        {
            return;
        }

        let errors = match state.errors.lock() {
            Ok(errors) => errors,
            Err(_) => {
                callback(Err(DocumentError::new("PDF render errors are poisoned")));
                return;
            }
        };
        if let Some(Some((failed_scale, error))) = errors.get(index)
            && *failed_scale == render_scale_milli
        {
            callback(Err(error.clone()));
            return;
        }

        let Some(slot) = pending.get_mut(index) else {
            callback(Err(DocumentError::new("page index is out of range")));
            return;
        };
        *slot = Some(render_scale_milli);
        drop(errors);
        drop(cache);
        drop(pending);

        if let Err(callback) = state.enqueue(RenderRequest {
            index,
            render_scale_milli,
            callback: Box::new(callback),
        }) {
            let result = Err(DocumentError::new("PDF render queue is poisoned"));
            state.finish_prefetch(index, render_scale_milli, &result);
            callback(result);
        }
    }

    /// Return a rasterized page, rendering and caching PDF pages on demand.
    pub fn page(&self, index: usize) -> Result<Arc<Bitmap>, DocumentError> {
        if index >= self.page_count {
            return Err(DocumentError::new("page index is out of range"));
        }

        match &self.source {
            DocumentSource::Image(bitmap) => Ok(bitmap.clone()),
            DocumentSource::Pdf(state) => {
                state.render_blocking(index, DEFAULT_PDF_RENDER_SCALE_MILLI)
            }
        }
    }

    /// Return how many PDF pages were rasterized and how many hayro render
    /// caches were created for them. Intended for tests and diagnostics.
    pub fn render_stats(&self) -> (usize, usize) {
        match &self.source {
            DocumentSource::Image(_) => (0, 0),
            DocumentSource::Pdf(state) => (
                state.renders.load(Ordering::Acquire),
                state.render_caches.load(Ordering::Acquire),
            ),
        }
    }
}

thread_local! {
    static ON_RENDER_WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl PdfState {
    /// Queue a request and make sure the worker is running.
    ///
    /// On failure the request's callback is handed back uncalled.
    fn enqueue(self: &Arc<Self>, request: RenderRequest) -> Result<(), PrefetchCallback> {
        let mut queue = match self.queue.lock() {
            Ok(queue) => queue,
            Err(_) => return Err(request.callback),
        };
        queue.push(request);
        drop(queue);
        self.wake.notify_one();

        if self
            .worker_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let state = Arc::clone(self);
            let started = thread::Builder::new()
                .name(String::from("vellum-pdf-render"))
                .spawn(move || state.render_worker());
            if started.is_err() {
                self.worker_running.store(false, Ordering::Release);
                // Without a worker, fail every queued request rather than
                // leaving its page pending forever.
                let requests = self
                    .queue
                    .lock()
                    .map(|mut queue| std::mem::take(&mut *queue))
                    .unwrap_or_default();
                for request in requests {
                    let result = Err(DocumentError::new("could not start the PDF render worker"));
                    self.finish_prefetch(request.index, request.render_scale_milli, &result);
                    (request.callback)(result);
                }
            }
        }
        Ok(())
    }

    /// Render a page synchronously, sharing the worker's render cache.
    fn render_blocking(
        self: &Arc<Self>,
        index: usize,
        render_scale_milli: u32,
    ) -> Result<Arc<Bitmap>, DocumentError> {
        let render_scale_milli =
            normalized_render_scale_for_page(&self.pdf, index, render_scale_milli)?;
        if let Some(bitmap) = self.cached_exact(index, render_scale_milli)? {
            return Ok(bitmap);
        }
        if ON_RENDER_WORKER.with(|flag| flag.get()) {
            // A callback running on the worker cannot wait for the worker.
            let cache = RenderCache::new();
            self.render_cache_created();
            return self.render_into_cache(index, render_scale_milli, &cache);
        }

        // A synchronous request bypasses the pending de-duplication, so it is
        // never dropped behind an in-flight render at another scale.
        let (sender, receiver) = std::sync::mpsc::channel();
        let request = RenderRequest {
            index,
            render_scale_milli,
            callback: Box::new(move |result| {
                let _ = sender.send(result);
            }),
        };
        if self.enqueue(request).is_err() {
            return Err(DocumentError::new("PDF render queue is poisoned"));
        }
        receiver
            .recv()
            .map_err(|_| DocumentError::new("PDF render worker stopped"))??;
        self.cached_exact(index, render_scale_milli)?
            .ok_or_else(|| DocumentError::new("rendered page was evicted"))
    }

    fn cached_exact(
        &self,
        index: usize,
        render_scale_milli: u32,
    ) -> Result<Option<Arc<Bitmap>>, DocumentError> {
        {
            let errors = self
                .errors
                .lock()
                .map_err(|_| DocumentError::new("PDF render errors are poisoned"))?;
            if let Some(Some((failed_scale, error))) = errors.get(index)
                && *failed_scale == render_scale_milli
            {
                return Err(error.clone());
            }
        }
        let cache = self
            .cache
            .lock()
            .map_err(|_| DocumentError::new("PDF page cache is poisoned"))?;
        Ok(cache
            .get(index)
            .and_then(Option::as_ref)
            .filter(|cached| cached.render_scale_milli == render_scale_milli)
            .map(|cached| cached.bitmap.clone()))
    }

    fn render_cache_created(&self) {
        self.render_caches.fetch_add(1, Ordering::AcqRel);
    }

    fn render_into_cache<'a>(
        &'a self,
        index: usize,
        render_scale_milli: u32,
        render_cache: &RenderCache<'a>,
    ) -> Result<Arc<Bitmap>, DocumentError> {
        if let Some(bitmap) = self.cached_exact(index, render_scale_milli)? {
            return Ok(bitmap);
        }
        let result = render_pdf_page(&self.pdf, index, render_scale_milli, render_cache);
        self.renders.fetch_add(1, Ordering::AcqRel);
        let bitmap = Arc::new(result?);
        let mut cache = self
            .cache
            .lock()
            .map_err(|_| DocumentError::new("PDF page cache is poisoned"))?;
        if let Some(slot) = cache.get_mut(index) {
            *slot = Some(CachedPage {
                render_scale_milli,
                bitmap: bitmap.clone(),
            });
        }
        // Keep nearby pages, with a hard byte cap for long PDFs.
        trim_pdf_cache(&mut cache, index, 128 * 1024 * 1024);
        if let Ok(mut errors) = self.errors.lock()
            && let Some(slot) = errors.get_mut(index)
        {
            *slot = None;
        }
        Ok(bitmap)
    }

    fn finish_prefetch(
        &self,
        index: usize,
        render_scale_milli: u32,
        result: &Result<(), DocumentError>,
    ) {
        if let Ok(mut pending) = self.pending.lock()
            && let Some(slot) = pending.get_mut(index)
            && *slot == Some(render_scale_milli)
        {
            *slot = None;
        }
        if let Err(error) = result
            && let Ok(mut errors) = self.errors.lock()
            && let Some(slot) = errors.get_mut(index)
        {
            *slot = Some((render_scale_milli, error.clone()));
        }
    }

    /// The document's single render worker.
    ///
    /// It lives until the document is dropped and owns one hayro
    /// `RenderCache` for that whole time.
    fn render_worker(self: Arc<Self>) {
        ON_RENDER_WORKER.with(|flag| flag.set(true));
        let render_cache = RenderCache::new();
        self.render_cache_created();
        loop {
            let request = {
                let Ok(mut queue) = self.queue.lock() else {
                    break;
                };
                loop {
                    if let Some(request) = queue.pop() {
                        break Some(request);
                    }
                    if self.shutdown.load(Ordering::Acquire) {
                        break None;
                    }
                    queue = match self.wake.wait(queue) {
                        Ok(queue) => queue,
                        Err(_) => break None,
                    };
                }
            };
            let Some(request) = request else {
                break;
            };
            let result = self
                .render_into_cache(request.index, request.render_scale_milli, &render_cache)
                .map(|_| ());
            self.finish_prefetch(request.index, request.render_scale_milli, &result);
            (request.callback)(result);
        }
        self.worker_running.store(false, Ordering::Release);
    }
}

fn is_pdf(path: &Path, bytes: &[u8]) -> bool {
    bytes.starts_with(b"%PDF-")
        || path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
}

/// Return the integer bitmap size of a page rendered at a normalized scale.
///
/// The size is rounded, not floored, and the render uses the exact
/// per-axis scale for it, so a bitmap meant for an N-pixel display slot is
/// exactly N pixels and can be drawn without resampling.
fn rendered_pixel_size(width: f32, height: f32, render_scale_milli: u32) -> (u32, u32) {
    let scale = render_scale_milli as f32 / 1_000.0;
    let side =
        |points: f32| ((points.max(1.0) * scale).round() as u32).clamp(1, PDF_MAX_DIMENSION as u32);
    (side(width), side(height))
}

fn render_pdf_page<'a>(
    pdf: &'a Pdf,
    index: usize,
    render_scale_milli: u32,
    render_cache: &RenderCache<'a>,
) -> Result<Bitmap, DocumentError> {
    let page = pdf
        .pages()
        .get(index)
        .ok_or_else(|| DocumentError::new("page index is out of range"))?;
    let (width, height) = page.render_dimensions();
    let (pixel_width, pixel_height) = rendered_pixel_size(width, height, render_scale_milli);
    let pixmap = render(
        page,
        render_cache,
        &InterpreterSettings::default(),
        &RenderSettings {
            x_scale: pixel_width as f32 / width.max(1.0),
            y_scale: pixel_height as f32 / height.max(1.0),
            width: Some(pixel_width as u16),
            height: Some(pixel_height as u16),
            bg_color: WHITE,
        },
    );

    Bitmap::from_rgba(
        u32::from(pixmap.width()),
        u32::from(pixmap.height()),
        pixmap.data_as_u8_slice().to_vec(),
    )
}

fn normalized_render_scale_for_page(
    pdf: &Pdf,
    index: usize,
    render_scale_milli: u32,
) -> Result<u32, DocumentError> {
    let page = pdf
        .pages()
        .get(index)
        .ok_or_else(|| DocumentError::new("page index is out of range"))?;
    let (width, height) = page.render_dimensions();
    Ok(normalize_render_scale_milli(
        width,
        height,
        render_scale_milli,
    ))
}

fn trim_pdf_cache(cache: &mut [Option<CachedPage>], keep: usize, limit: usize) {
    let mut bytes: usize = cache.iter().flatten().map(|p| p.bitmap.rgba().len()).sum();
    if bytes <= limit {
        return;
    }
    let mut candidates: Vec<_> = cache
        .iter()
        .enumerate()
        .filter_map(|(i, p)| (i != keep && p.is_some()).then_some(i))
        .collect();
    candidates.sort_unstable_by_key(|i| std::cmp::Reverse(i.abs_diff(keep)));
    for i in candidates {
        if bytes <= limit {
            break;
        }
        if let Some(page) = cache[i].take() {
            bytes = bytes.saturating_sub(page.bitmap.rgba().len());
        }
    }
}

fn normalize_render_scale_milli(width: f32, height: f32, render_scale_milli: u32) -> u32 {
    let max_scale = (PDF_MAX_DIMENSION / width.max(height).max(1.0)).max(0.01);
    let max_scale_milli = (max_scale * 1_000.0).round().max(1.0) as u32;
    render_scale_milli.max(1).min(max_scale_milli)
}

#[cfg(test)]
mod tests {
    use super::Bitmap;

    #[test]
    fn converts_rgba_to_scarlet_bgra_words() {
        let bitmap = Bitmap::from_rgba(2, 1, vec![10, 20, 30, 40, 50, 60, 70, 80])
            .expect("bitmap should be valid");

        assert_eq!(bitmap.to_bgra_words(), vec![0x280a141e, 0x50323c46]);
    }

    #[test]
    fn rejects_invalid_pixel_buffer_length() {
        assert!(Bitmap::from_rgba(1, 1, vec![0, 1, 2]).is_err());
    }
    #[test]
    fn pdf_cache_evicts_farthest_pages_with_a_byte_budget() {
        let bitmap = std::sync::Arc::new(Bitmap::from_rgba(2, 1, vec![0; 8]).unwrap());
        let mut pages = vec![
            Some(super::CachedPage {
                render_scale_milli: 1000,
                bitmap
            });
            4
        ];
        super::trim_pdf_cache(&mut pages, 1, 16);
        assert!(pages[1].is_some());
        assert_eq!(pages.iter().flatten().count(), 2);
        assert!(pages[3].is_none());
    }
    /// Write a minimal two-page PDF: a 200x100 pt page with a black square
    /// and a 100x100 pt page.
    fn write_pdf(name: &str) -> std::path::PathBuf {
        let content = b"0 0 0 rg 10 10 50 50 re f";
        let objects = [
            String::from("<< /Type /Catalog /Pages 2 0 R >>"),
            String::from("<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >>"),
            String::from("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 4 0 R >>"),
            format!(
                "<< /Length {} >>\nstream\n{}\nendstream",
                content.len(),
                String::from_utf8_lossy(content)
            ),
            String::from("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R >>"),
        ];
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", index + 1).as_bytes());
        }
        let xref = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for offset in offsets {
            pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        let path = std::env::temp_dir().join(format!("vellum-{name}-{}.pdf", std::process::id()));
        std::fs::write(&path, pdf).unwrap();
        path
    }

    fn wait_for(document: &std::sync::Arc<super::Document>, page: usize, scale: u32) {
        let (sender, receiver) = std::sync::mpsc::channel();
        document.prefetch_at_scale(page, scale, move |result| {
            sender.send(result).unwrap();
        });
        receiver
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("render finished")
            .expect("render succeeded");
    }

    #[test]
    fn pdf_renders_share_one_render_cache_per_document() {
        let path = write_pdf("render-cache");
        let document = super::Document::open(&path).unwrap();
        wait_for(&document, 0, 1_000);
        wait_for(&document, 0, 2_000);
        wait_for(&document, 1, 1_500);
        // The synchronous path renders on the same worker.
        let bitmap = document.page(1).unwrap();
        assert_eq!((bitmap.width(), bitmap.height()), (200, 200));
        assert_eq!(document.render_stats(), (4, 1));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn pdf_renders_are_exactly_the_requested_pixel_size() {
        let path = write_pdf("exact-size");
        let document = super::Document::open(&path).unwrap();
        // 200 pt at 1.668 is 333.6 px: hayro would floor it to 333 and the
        // GPU would resample it into a 334 px slot. It renders as 334.
        let scale = 1_668;
        let expected = document.rendered_page_size(0, scale).unwrap();
        assert_eq!(expected, (334, 167));
        wait_for(&document, 0, scale);
        let rendered = document.cached_render(0).unwrap().unwrap();
        assert_eq!(rendered.render_scale_milli, scale);
        assert_eq!(
            (rendered.bitmap.width(), rendered.bitmap.height()),
            expected
        );
        // The black square is drawn: 10..60 pt from the bottom-left.
        let rgba = rendered.bitmap.rgba();
        let at = |x: u32, y: u32| rgba[((y * expected.0 + x) * 4) as usize];
        assert_eq!(at(50, expected.1 - 50), 0);
        assert_eq!(at(200, 20), 255);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_new_scale_is_ignored_while_the_page_is_in_flight_and_then_accepted() {
        let path = write_pdf("latest-wins");
        let document = super::Document::open(&path).unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let first = sender.clone();
        document.prefetch_at_scale(0, 3_000, move |result| first.send(result).unwrap());
        // Dropped while scale 3000 is pending; the UI retries later.
        document.prefetch_at_scale(0, 1_000, move |result| sender.send(result).unwrap());
        receiver
            .recv_timeout(std::time::Duration::from_secs(20))
            .unwrap()
            .unwrap();
        assert!(
            receiver
                .recv_timeout(std::time::Duration::from_millis(200))
                .is_err()
        );
        assert_eq!(document.pending_render_scale(0), None);
        wait_for(&document, 0, 1_000);
        assert_eq!(
            document
                .cached_render(0)
                .unwrap()
                .unwrap()
                .render_scale_milli,
            1_000
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn dropping_a_document_stops_its_render_worker() {
        let path = write_pdf("worker-exit");
        let document = super::Document::open(&path).unwrap();
        wait_for(&document, 0, 1_000);
        let super::DocumentSource::Pdf(state) = &document.source else {
            panic!("expected a PDF");
        };
        let state = std::sync::Arc::clone(state);
        drop(document);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while state
            .worker_running
            .load(std::sync::atomic::Ordering::Acquire)
        {
            assert!(std::time::Instant::now() < deadline, "worker kept running");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn nonregular_and_oversized_inputs_are_rejected_before_decoding() {
        let dir = std::env::temp_dir().join(format!("vellum-input-limits-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(super::Document::open(&dir).is_err());
        let path = dir.join("sparse.png");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(128 * 1024 * 1024 + 1).unwrap();
        drop(file);
        let error = super::Document::open(path).err().unwrap().to_string();
        assert!(error.contains("128 MiB"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
