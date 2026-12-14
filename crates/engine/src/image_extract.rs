//! Custom PDF-to-image extraction pipeline.
//!
//! Isolated from the built-in [`crate::export`] path so extraction options
//! (format selection, DPI or explicit pixel sizing, optional aspect lock,
//! per-file size limits, naming modes, subfolder creation, worker counts, and
//! mid-run cancellation) evolve independently of upstream export changes.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use craft_docpath::names::safe_file_stem;
use craft_image_codecs::{ChannelLayout, EncodeOptions, Format as CodecFormat, Image, PngCompression, TiffCompression};
use icu_properties::CodePointMapData;
use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};
use image::RgbImage;
use image::imageops::{FilterType, resize};
use pdfcraft_render::{MAX_PIXELS, MAX_SIDE, PageRenderer, RenderRequest, device_pixels, effective_scale};
use thiserror::Error;

use crate::export::ExportSource;

/// Lowest selectable DPI.
pub const MIN_DPI: u32 = 36;
/// Highest selectable DPI.
pub const MAX_DPI: u32 = 1200;
/// Default rendering DPI.
pub const DEFAULT_DPI: u32 = 150;
/// Quick DPI presets presented by the UI.
pub const DPI_PRESETS: [u32; 4] = [72, 150, 300, 600];

/// Default JPEG quality (1..=100).
pub const DEFAULT_JPEG_QUALITY: u8 = 90;
/// Highest JPEG quality tried when a target file-size limit is active.
pub const JPEG_CAPPED_MAX_QUALITY: u8 = 91;
/// Lowest JPEG quality tried before falling back to pixel downscaling.
pub const JPEG_MIN_QUALITY: u8 = 30;
/// Single-side pixel cap enforced in v1 (`pdfcraft_render::MAX_SIDE`).
pub const MAX_IMAGE_SIDE: u32 = MAX_SIDE as u32;
/// Total pixel cap enforced in v1 (`pdfcraft_render::MAX_PIXELS`).
pub const MAX_IMAGE_PIXELS: u64 = MAX_PIXELS as u64;
/// Upper bound on selectable parallel page workers.
pub const MAX_WORKERS: usize = 8;

/// Downscale factors applied from the original raster when size limits are tight.
const DOWNSCALE_FACTORS: [f64; 3] = [0.8, 0.65, 0.5];
/// Approximate working memory budget across in-flight page renders (1 GiB).
const WORKER_MEMORY_BUDGET: u64 = 1 << 30;

/// Supported output raster formats.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ExtractFormat {
    #[default]
    Jpg,
    Jpeg,
    Png,
    Tiff,
}

impl ExtractFormat {
    /// All selectable formats in UI display order.
    pub const ALL: [Self; 4] = [Self::Jpg, Self::Jpeg, Self::Png, Self::Tiff];

    /// Lowercase file extension without a leading dot.
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Jpg => "jpg",
            Self::Jpeg => "jpeg",
            Self::Png => "png",
            Self::Tiff => "tif",
        }
    }

    /// Short uppercase label shown in controls.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Jpg => "JPG",
            Self::Jpeg => "JPEG",
            Self::Png => "PNG",
            Self::Tiff => "TIFF",
        }
    }

    /// Parse a format string case-insensitively (`jpg`, `jpeg`, `png`, `tif`, `tiff`).
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "jpg" => Some(Self::Jpg),
            "jpeg" => Some(Self::Jpeg),
            "png" => Some(Self::Png),
            "tif" | "tiff" => Some(Self::Tiff),
            _ => None,
        }
    }

    /// Underlying `craft_image_codecs` container format.
    pub const fn codec_format(self) -> CodecFormat {
        match self {
            Self::Jpg | Self::Jpeg => CodecFormat::Jpeg,
            Self::Png => CodecFormat::Png,
            Self::Tiff => CodecFormat::Tiff,
        }
    }

    /// Whether the format uses lossy JPEG compression and quality search.
    pub const fn is_jpeg(self) -> bool {
        matches!(self, Self::Jpg | Self::Jpeg)
    }

    /// Whether the format uses lossless compression.
    pub const fn is_lossless(self) -> bool {
        matches!(self, Self::Png | Self::Tiff)
    }
}

/// Binary unit for per-file output size caps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SizeUnit {
    #[default]
    Kb,
    Mb,
}

impl SizeUnit {
    /// Short display label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Kb => "KB",
            Self::Mb => "MB",
        }
    }
}

/// Optional per-file byte budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizeLimit {
    pub value: u32,
    pub unit: SizeUnit,
}

impl SizeLimit {
    /// Construct and validate a positive byte limit.
    pub fn new(value: u32, unit: SizeUnit) -> Result<Self, ExtractError> {
        let limit = Self { value, unit };
        match limit.max_bytes() {
            Some(bytes) if bytes > 0 => Ok(limit),
            _ => Err(ExtractError::InvalidSizeLimit),
        }
    }

    /// Maximum allowed file size in bytes (`Kb = 1024`, `Mb = 1024 * 1024`).
    pub const fn max_bytes(self) -> Option<u64> {
        if self.value == 0 {
            return None;
        }
        let mult: u64 = match self.unit {
            SizeUnit::Kb => 1024,
            SizeUnit::Mb => 1024 * 1024,
        };
        (self.value as u64).checked_mul(mult)
    }
}

/// Output filename pattern.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NamingMode {
    /// `<PdfName>_001.<ext>`
    #[default]
    DocumentName,
    /// `Page_001.<ext>`
    PagePrefix,
}

/// Exact integer pixel dimensions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelDimensions {
    pub width: u32,
    pub height: u32,
}

/// Configuration for a page-to-image extraction batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageExtractOptions {
    pub format: ExtractFormat,
    pub dpi: u32,
    pub jpeg_quality: u8,
    /// Optional explicit pixel dimensions tied to `reference_page` when `lock_aspect_ratio` is true,
    /// or applied directly to every page when false.
    pub custom_dimensions: Option<PixelDimensions>,
    /// 0-based page index used to derive scale from `custom_dimensions` when aspect ratio is locked.
    pub reference_page: Option<usize>,
    pub lock_aspect_ratio: bool,
    pub size_limit: Option<SizeLimit>,
    pub naming: NamingMode,
    /// Source document filename or title used to derive `<PdfName>` and subfolder name.
    pub document_name: String,
    pub create_subfolder: bool,
    /// `None` picks an automatic memory-bounded worker count; `Some(n)` requests `n` workers (`1..=8`).
    pub workers: Option<usize>,
    /// Whether PNG files write a `pHYs` DPI chunk (off by default to match built-in `export.image`).
    pub png_embed_dpi: bool,
}

impl Default for ImageExtractOptions {
    fn default() -> Self {
        Self {
            format: ExtractFormat::Jpg,
            dpi: DEFAULT_DPI,
            jpeg_quality: DEFAULT_JPEG_QUALITY,
            custom_dimensions: None,
            reference_page: None,
            lock_aspect_ratio: true,
            size_limit: None,
            naming: NamingMode::DocumentName,
            document_name: String::new(),
            create_subfolder: true,
            workers: None,
            png_embed_dpi: false,
        }
    }
}

/// Errors returned when validating or running image extraction.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ExtractError {
    #[error("no pages selected for extraction")]
    NoPages,
    #[error("page {0} does not exist (document has {1} pages)")]
    InvalidPage(usize, usize),
    #[error("DPI must be between {MIN_DPI} and {MAX_DPI} (got {0})")]
    InvalidDpi(u32),
    #[error("JPEG quality must be between 1 and 100 (got {0})")]
    InvalidQuality(u8),
    #[error("dimensions {width}×{height} exceed the 8192 px / 64 MP limit or are zero")]
    InvalidDimensions { width: u32, height: u32 },
    #[error("file-size limit must be at least 1 KB")]
    InvalidSizeLimit,
    #[error("failed to render page {0}: {1}")]
    Render(usize, String),
    #[error("failed to encode page {0}: {1}")]
    Encode(usize, String),
    #[error("failed to write output for page {0}: {1}")]
    Output(usize, String),
    #[error("extraction cancelled")]
    Cancelled,
}

/// Resolved render and resize plan for a single page.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageTarget {
    pub render_scale: f32,
    pub output_dimensions: Option<(u32, u32)>,
    pub dpi_metadata: (f32, f32),
    pub capped_to_limit: bool,
    pub estimated_pixels: u64,
}

/// Pre-planned non-overwriting file names and optional subfolder for a batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedOutputs {
    pub subfolder: Option<String>,
    pub prefix: String,
    pub digits: usize,
    pub file_names: Vec<String>,
}

/// Single rendered and encoded page returned by [`extract_one_page`] or yielded to callbacks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedPageOutput {
    /// 0-based PDF page index.
    pub page: usize,
    pub file_name: String,
    pub width: u32,
    pub height: u32,
    pub bytes: Vec<u8>,
    pub downscaled: bool,
    pub over_limit: bool,
    pub capped_resolution: bool,
}

/// Summary reported after finishing or cancelling an extraction batch.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExtractReport {
    pub written_count: usize,
    pub subfolder: Option<String>,
    pub first_file: Option<String>,
    pub last_file: Option<String>,
    /// 1-based page numbers downscaled to respect `size_limit`.
    pub downscaled_pages: Vec<usize>,
    /// 1-based page numbers whose smallest encoded file still exceeded `size_limit`.
    pub oversize_pages: Vec<usize>,
    /// True when `size_limit` was set with a lossless format (`PNG`/`TIFF`).
    pub lossless_size_note: bool,
    /// Lowest effective DPI when the 8192 px / 64 MP limit capped one or more pages.
    pub lower_dpi: Option<f32>,
    pub cancelled: bool,
}

/// Validate explicit pixel dimensions against v1 `8192 px` and `64 MP` limits.
pub fn validate_dimensions(width: u32, height: u32) -> Result<PixelDimensions, ExtractError> {
    if width == 0 || height == 0 || width > MAX_IMAGE_SIDE || height > MAX_IMAGE_SIDE {
        return Err(ExtractError::InvalidDimensions { width, height });
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_IMAGE_PIXELS {
        return Err(ExtractError::InvalidDimensions { width, height });
    }
    Ok(PixelDimensions { width, height })
}

/// Parse a user-entered page range (e.g. `"1-3, 5"` or page labels) into 0-based page indices.
pub fn parse_page_range(text: &str, page_count: usize, labels: &[String]) -> Result<Vec<usize>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("enter one or more page numbers (e.g. 1-3, 5)".to_string());
    }
    pdfcraft_print::select_pages(page_count, Some(trimmed), labels, pdfcraft_print::Subset::All, false).map_err(|e| e.to_string())
}

/// Compute rendered pixel dimensions for a page (`pt_w`, `pt_h` in points) at `dpi`,
/// respecting the `8192 px / 64 MP` renderer limit.
pub fn dimensions_from_dpi(pt_w: f32, pt_h: f32, dpi: u32) -> Result<PixelDimensions, ExtractError> {
    if !(MIN_DPI..=MAX_DPI).contains(&dpi) {
        return Err(ExtractError::InvalidDpi(dpi));
    }
    let scale = effective_scale(pt_w, pt_h, dpi as f32 / 72.0);
    Ok(PixelDimensions { width: device_pixels(pt_w, scale), height: device_pixels(pt_h, scale) })
}

/// Proportional height in pixels for a given pixel `width` on a page `(pt_w, pt_h)`.
pub fn proportional_height(pt_w: f32, pt_h: f32, width: u32) -> Result<u32, ExtractError> {
    if width == 0 || width > MAX_IMAGE_SIDE || !pt_w.is_finite() || !pt_h.is_finite() || pt_w <= 0.0 || pt_h <= 0.0 {
        return Err(ExtractError::InvalidDimensions { width, height: 0 });
    }
    let raw_h = (f64::from(width) * f64::from(pt_h) / f64::from(pt_w)).round().clamp(1.0, f64::from(MAX_IMAGE_SIDE)) as u32;
    validate_dimensions(width, raw_h).map(|d| d.height)
}

/// Proportional width in pixels for a given pixel `height` on a page `(pt_w, pt_h)`.
pub fn proportional_width(pt_w: f32, pt_h: f32, height: u32) -> Result<u32, ExtractError> {
    if height == 0 || height > MAX_IMAGE_SIDE || !pt_w.is_finite() || !pt_h.is_finite() || pt_w <= 0.0 || pt_h <= 0.0 {
        return Err(ExtractError::InvalidDimensions { width: 0, height });
    }
    let raw_w = (f64::from(height) * f64::from(pt_w) / f64::from(pt_h)).round().clamp(1.0, f64::from(MAX_IMAGE_SIDE)) as u32;
    validate_dimensions(raw_w, height).map(|d| d.width)
}

/// Nearest integer DPI implied by pixel `width` on a reference page `pt_w` points wide.
pub fn implied_dpi(pt_w: f32, width: u32) -> u32 {
    if !pt_w.is_finite() || pt_w <= 0.0 || width == 0 {
        return DEFAULT_DPI;
    }
    let dpi = (f64::from(width) * 72.0 / f64::from(pt_w)).round();
    dpi.clamp(f64::from(MIN_DPI), f64::from(MAX_DPI)) as u32
}

/// Validate options and resolve the render/resize target for `page`.
pub fn plan_page_target(page: usize, sizes: &[(f32, f32)], options: &ImageExtractOptions) -> Result<PageTarget, ExtractError> {
    validate_options(options)?;
    let (pt_w, pt_h) = sizes.get(page).copied().ok_or(ExtractError::InvalidPage(page + 1, sizes.len()))?;
    let safe_w = pt_w.max(1e-3);
    let safe_h = pt_h.max(1e-3);

    if let Some(custom) = options.custom_dimensions {
        if !options.lock_aspect_ratio {
            let req_scale = (f64::from(custom.width) / f64::from(safe_w)).max(f64::from(custom.height) / f64::from(safe_h)) as f32;
            let render_scale = effective_scale(pt_w, pt_h, req_scale);
            let dpi_x = custom.width as f32 * 72.0 / safe_w;
            let dpi_y = custom.height as f32 * 72.0 / safe_h;
            return Ok(PageTarget {
                render_scale,
                output_dimensions: Some((custom.width, custom.height)),
                dpi_metadata: (dpi_x, dpi_y),
                capped_to_limit: render_scale + 1e-4 < req_scale,
                estimated_pixels: u64::from(custom.width) * u64::from(custom.height),
            });
        }

        let ref_idx = options.reference_page.filter(|&p| p < sizes.len()).unwrap_or(page);
        let (ref_w, ref_h) = sizes.get(ref_idx).copied().unwrap_or((pt_w, pt_h));
        let sx = f64::from(custom.width) / f64::from(ref_w.max(1e-3));
        let sy = f64::from(custom.height) / f64::from(ref_h.max(1e-3));
        let req_scale = sx.min(sy) as f32;
        let render_scale = effective_scale(pt_w, pt_h, req_scale);
        let (rw, rh) = (device_pixels(pt_w, render_scale), device_pixels(pt_h, render_scale));
        let capped = render_scale + 1e-4 < req_scale;
        // Snap the reference page by at most 1 px when float rounding leaves width/height 1 px away
        // and neither side changed proportions significantly.
        let snap_ref = !capped
            && page == ref_idx
            && (i64::from(rw) - i64::from(custom.width)).abs() <= 1
            && (i64::from(rh) - i64::from(custom.height)).abs() <= 1;
        let (out_w, out_h, output_dimensions) = if snap_ref && (rw, rh) != (custom.width, custom.height) {
            (custom.width, custom.height, Some((custom.width, custom.height)))
        } else {
            (rw, rh, None)
        };
        let eff_dpi = render_scale * 72.0;
        return Ok(PageTarget {
            render_scale,
            output_dimensions,
            dpi_metadata: (eff_dpi, eff_dpi),
            capped_to_limit: capped,
            estimated_pixels: u64::from(out_w) * u64::from(out_h),
        });
    }

    let req_scale = options.dpi as f32 / 72.0;
    let render_scale = effective_scale(pt_w, pt_h, req_scale);
    let (rw, rh) = (device_pixels(pt_w, render_scale), device_pixels(pt_h, render_scale));
    let eff_dpi = render_scale * 72.0;
    Ok(PageTarget {
        render_scale,
        output_dimensions: None,
        dpi_metadata: (eff_dpi, eff_dpi),
        capped_to_limit: render_scale + 1e-4 < req_scale,
        estimated_pixels: u64::from(rw) * u64::from(rh),
    })
}

/// Validate options before starting a batch.
pub fn validate_options(options: &ImageExtractOptions) -> Result<(), ExtractError> {
    if !(MIN_DPI..=MAX_DPI).contains(&options.dpi) {
        return Err(ExtractError::InvalidDpi(options.dpi));
    }
    if !(1..=100).contains(&options.jpeg_quality) {
        return Err(ExtractError::InvalidQuality(options.jpeg_quality));
    }
    if let Some(dim) = options.custom_dimensions {
        validate_dimensions(dim.width, dim.height)?;
    }
    if let Some(limit) = options.size_limit {
        SizeLimit::new(limit.value, limit.unit)?;
    }
    Ok(())
}

/// Sanitize a document title or filename into a safe cross-platform file/folder stem.
///
/// Preserves Unicode letters, combining marks, and digits; collapses punctuation, whitespace,
/// and separators to a single `_`; strips `.pdf`; and protects Windows reserved device names.
pub fn sanitize_stem(raw: &str, ext: &str) -> String {
    let last_segment = raw.rsplit(['/', '\\']).find(|s| !s.is_empty()).unwrap_or("").trim();
    let without_pdf = strip_pdf_suffix(last_segment);
    let gc = CodePointMapData::<GeneralCategory>::new();

    let mut collapsed = String::with_capacity(without_pdf.len());
    let mut prev_sep = false;
    for ch in without_pdf.chars() {
        let keep = ch.is_alphanumeric() || GeneralCategoryGroup::Mark.contains(gc.get(ch));
        if keep {
            collapsed.push(ch);
            prev_sep = false;
        } else if !collapsed.is_empty() && !prev_sep {
            collapsed.push('_');
            prev_sep = true;
        }
    }
    while collapsed.ends_with('_') {
        collapsed.pop();
    }
    // Trim UTF-8 byte length well under filesystem component limits so `_0001.<ext>` fits too.
    let truncated = truncate_utf8_bytes(&collapsed, 150);
    let safe = safe_file_stem(truncated, ext);
    if safe.is_empty() { "Document".to_string() } else { safe }
}

fn strip_pdf_suffix(name: &str) -> &str {
    if let Some((stem, tail)) = name.rsplit_once('.')
        && tail.eq_ignore_ascii_case("pdf")
    {
        return stem;
    }
    name
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.get(..end).unwrap_or("")
}

/// Minimum zero-padding width for page numbers (`>= 3`, or `digits(page_count)` when larger).
pub fn zero_pad_width(doc_page_count: usize) -> usize {
    let mut count = doc_page_count.max(1);
    let mut digits = 0usize;
    while count > 0 {
        digits += 1;
        count /= 10;
    }
    digits.max(3)
}

/// Plan non-overwriting subfolder and per-page output filenames using caller-provided existence probes.
pub fn plan_output_names<D, F>(
    pages: &[usize],
    doc_page_count: usize,
    options: &ImageExtractOptions,
    mut dir_exists: D,
    mut file_exists: F,
) -> PlannedOutputs
where
    D: FnMut(&str) -> bool,
    F: FnMut(&str) -> bool,
{
    let ext = options.format.extension();
    let doc_stem = sanitize_stem(&options.document_name, ext);
    let prefix = match options.naming {
        NamingMode::DocumentName => doc_stem.clone(),
        NamingMode::PagePrefix => "Page".to_string(),
    };
    let digits = zero_pad_width(doc_page_count);

    if options.create_subfolder {
        let base_folder = if doc_stem.is_empty() { "Pages".to_string() } else { doc_stem };
        let folder = pick_unused_subfolder(&base_folder, &mut dir_exists);
        let file_names = build_page_names(pages, &prefix, "", digits, ext);
        return PlannedOutputs { subfolder: Some(folder), prefix, digits, file_names };
    }

    let mut attempt = 1u32;
    let file_names = loop {
        let suffix = if attempt == 1 { String::new() } else { format!("_{attempt}") };
        let candidate = build_page_names(pages, &prefix, &suffix, digits, ext);
        if !candidate.iter().any(|name| file_exists(name)) || attempt == u32::MAX {
            break candidate;
        }
        attempt = attempt.saturating_add(1);
    };
    PlannedOutputs { subfolder: None, prefix, digits, file_names }
}

fn pick_unused_subfolder<D: FnMut(&str) -> bool>(base: &str, dir_exists: &mut D) -> String {
    if !dir_exists(base) {
        return base.to_string();
    }
    for n in 2..u32::MAX {
        let candidate = format!("{base}_{n}");
        if !dir_exists(&candidate) {
            return candidate;
        }
    }
    format!("{base}_{}", u32::MAX)
}

fn build_page_names(pages: &[usize], prefix: &str, batch_suffix: &str, digits: usize, ext: &str) -> Vec<String> {
    let mut seen = HashSet::with_capacity(pages.len());
    let mut out = Vec::with_capacity(pages.len());
    for &page in pages {
        let num = page.saturating_add(1);
        let mut name = format!("{prefix}{batch_suffix}_{num:0digits$}.{ext}");
        if !seen.insert(name.clone()) {
            for dup in 2..u32::MAX {
                let alt = format!("{prefix}{batch_suffix}_{num:0digits$}_{dup}.{ext}");
                if seen.insert(alt.clone()) {
                    name = alt;
                    break;
                }
            }
        }
        out.push(name);
    }
    out
}

/// Extract a single page through `renderer`, encoding with optional stretch resize and size cap.
pub fn extract_one_page(
    renderer: &mut PageRenderer,
    page: usize,
    file_name: String,
    target: &PageTarget,
    options: &ImageExtractOptions,
    cancel: &AtomicBool,
) -> Result<RenderedPageOutput, ExtractError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(ExtractError::Cancelled);
    }
    let rendered = renderer.render(RenderRequest { page, scale: target.render_scale, ..Default::default() });
    if let Some(err) = rendered.error {
        return Err(ExtractError::Render(page + 1, err));
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(ExtractError::Cancelled);
    }

    let mut rgb = premultiplied_rgba_over_white_rgb(&rendered.rgba);
    let (mut width, mut height) = (rendered.width, rendered.height);
    if let Some((tw, th)) = target.output_dimensions
        && (width, height) != (tw, th)
    {
        rgb = resize_rgb(&rgb, width, height, tw, th).map_err(|e| ExtractError::Encode(page + 1, e))?;
        width = tw;
        height = th;
    }

    let encoded = encode_with_limit(width, height, rgb, target.dpi_metadata, options, cancel).map_err(|e| match e {
        EncodeFail::Cancelled => ExtractError::Cancelled,
        EncodeFail::Msg(msg) => ExtractError::Encode(page + 1, msg),
    })?;

    Ok(RenderedPageOutput {
        page,
        file_name,
        width: encoded.width,
        height: encoded.height,
        bytes: encoded.bytes,
        downscaled: encoded.downscaled,
        over_limit: encoded.over_limit,
        capped_resolution: target.capped_to_limit,
    })
}

/// Extract `pages` from `source` using bounded worker threads on native (sequential on wasm32),
/// streaming finished pages in page order to `on_page`.
pub fn extract_pages<W>(
    source: &ExportSource,
    pages: &[usize],
    planned: &PlannedOutputs,
    options: &ImageExtractOptions,
    cancel: &AtomicBool,
    mut on_page: W,
) -> Result<ExtractReport, ExtractError>
where
    W: FnMut(RenderedPageOutput) -> Result<(), String>,
{
    if pages.is_empty() {
        return Err(ExtractError::NoPages);
    }
    if pages.len() != planned.file_names.len() {
        return Err(ExtractError::Output(1, "planned file count does not match selected pages".into()));
    }

    let targets: Vec<PageTarget> = pages.iter().map(|&p| plan_page_target(p, &source.sizes, options)).collect::<Result<_, _>>()?;

    let mut report = ExtractReport {
        subfolder: planned.subfolder.clone(),
        lossless_size_note: options.size_limit.is_some() && options.format.is_lossless(),
        ..Default::default()
    };

    #[cfg(not(target_arch = "wasm32"))]
    {
        let workers = effective_worker_count(pages.len(), &targets, options.workers);
        if workers > 1 {
            extract_parallel(source, pages, planned, &targets, options, workers, cancel, &mut report, &mut on_page)?;
            return Ok(report);
        }
    }

    extract_sequential(source, pages, planned, &targets, options, cancel, &mut report, &mut on_page)?;
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn extract_sequential<W: FnMut(RenderedPageOutput) -> Result<(), String>>(
    source: &ExportSource,
    pages: &[usize],
    planned: &PlannedOutputs,
    targets: &[PageTarget],
    options: &ImageExtractOptions,
    cancel: &AtomicBool,
    report: &mut ExtractReport,
    on_page: &mut W,
) -> Result<(), ExtractError> {
    let mut renderer = PageRenderer::new(Arc::clone(&source.bytes), source.config.clone());
    for ((&page, file_name), target) in pages.iter().zip(&planned.file_names).zip(targets) {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            return Ok(());
        }
        match extract_one_page(&mut renderer, page, file_name.clone(), target, options, cancel) {
            Ok(out) => record_and_deliver(out, target, report, on_page)?,
            Err(ExtractError::Cancelled) => {
                report.cancelled = true;
                return Ok(());
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
fn extract_parallel<W: FnMut(RenderedPageOutput) -> Result<(), String>>(
    source: &ExportSource,
    pages: &[usize],
    planned: &PlannedOutputs,
    targets: &[PageTarget],
    options: &ImageExtractOptions,
    workers: usize,
    cancel: &AtomicBool,
    report: &mut ExtractReport,
    on_page: &mut W,
) -> Result<(), ExtractError> {
    let next_job = std::sync::atomic::AtomicUsize::new(0);
    let internal_stop = AtomicBool::new(false);
    let reorder: Mutex<BTreeMap<usize, Result<RenderedPageOutput, ExtractError>>> = Mutex::new(BTreeMap::new());
    let ready = Condvar::new();
    let max_ahead = workers * 2;
    let total = pages.len();

    let mut delivery_err: Option<ExtractError> = None;

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                let mut renderer = PageRenderer::new(Arc::clone(&source.bytes), source.config.clone());
                while !cancel.load(Ordering::Relaxed) && !internal_stop.load(Ordering::Relaxed) {
                    let seq = next_job.fetch_add(1, Ordering::Relaxed);
                    if seq >= total {
                        break;
                    }
                    let page = pages[seq];
                    let name = planned.file_names[seq].clone();
                    let target = &targets[seq];

                    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        extract_one_page(&mut renderer, page, name, target, options, cancel)
                    }))
                    .unwrap_or_else(|_| Err(ExtractError::Render(page + 1, "renderer panicked".into())));

                    let Ok(mut guard) = reorder.lock() else {
                        internal_stop.store(true, Ordering::Relaxed);
                        ready.notify_all();
                        return;
                    };
                    while guard.len() >= max_ahead
                        && !guard.contains_key(&seq)
                        && !cancel.load(Ordering::Relaxed)
                        && !internal_stop.load(Ordering::Relaxed)
                    {
                        let Ok(g) = ready.wait(guard) else {
                            internal_stop.store(true, Ordering::Relaxed);
                            ready.notify_all();
                            return;
                        };
                        guard = g;
                    }
                    guard.insert(seq, res);
                    ready.notify_all();
                }
            });
        }

        for seq in 0..total {
            let item = {
                let Ok(mut guard) = reorder.lock() else {
                    internal_stop.store(true, Ordering::Relaxed);
                    delivery_err = Some(ExtractError::Output(pages[seq] + 1, "worker synchronization failed".into()));
                    ready.notify_all();
                    return;
                };
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        report.cancelled = true;
                        ready.notify_all();
                        return;
                    }
                    if let Some(res) = guard.remove(&seq) {
                        ready.notify_all();
                        break res;
                    }
                    match ready.wait(guard) {
                        Ok(next) => guard = next,
                        Err(_) => {
                            internal_stop.store(true, Ordering::Relaxed);
                            delivery_err = Some(ExtractError::Output(pages[seq] + 1, "worker wait failed".into()));
                            ready.notify_all();
                            return;
                        }
                    }
                }
            };

            match item {
                Ok(out) => {
                    if let Err(err) = record_and_deliver(out, &targets[seq], report, on_page) {
                        internal_stop.store(true, Ordering::Relaxed);
                        delivery_err = Some(err);
                        ready.notify_all();
                        break;
                    }
                }
                Err(ExtractError::Cancelled) => {
                    report.cancelled = true;
                    ready.notify_all();
                    break;
                }
                Err(err) => {
                    internal_stop.store(true, Ordering::Relaxed);
                    delivery_err = Some(err);
                    ready.notify_all();
                    break;
                }
            }
        }
    });

    if let Some(err) = delivery_err {
        return Err(err);
    }
    if cancel.load(Ordering::Relaxed) {
        report.cancelled = true;
    }
    Ok(())
}

fn record_and_deliver<W: FnMut(RenderedPageOutput) -> Result<(), String>>(
    out: RenderedPageOutput,
    target: &PageTarget,
    report: &mut ExtractReport,
    on_page: &mut W,
) -> Result<(), ExtractError> {
    let page_num = out.page + 1;
    let file_name = out.file_name.clone();
    let downscaled = out.downscaled;
    let over_limit = out.over_limit;
    let capped = out.capped_resolution;

    on_page(out).map_err(|msg| ExtractError::Output(page_num, msg))?;

    if report.first_file.is_none() {
        report.first_file = Some(file_name.clone());
    }
    report.last_file = Some(file_name);
    report.written_count += 1;
    if downscaled {
        report.downscaled_pages.push(page_num);
    }
    if over_limit {
        report.oversize_pages.push(page_num);
    }
    if capped {
        let dpi = target.dpi_metadata.0.min(target.dpi_metadata.1);
        report.lower_dpi = Some(report.lower_dpi.map_or(dpi, |cur| cur.min(dpi)));
    }
    Ok(())
}

/// Effective worker count capped by requested count, available CPUs, page count, and RAM budget.
#[cfg(not(target_arch = "wasm32"))]
pub fn effective_worker_count(page_count: usize, targets: &[PageTarget], requested: Option<usize>) -> usize {
    let auto_max = std::thread::available_parallelism().map(std::num::NonZeroUsize::get).unwrap_or(4).clamp(1, MAX_WORKERS);
    let desired = requested.map(|n| n.clamp(1, MAX_WORKERS)).unwrap_or(auto_max);
    let max_pixels = targets.iter().map(|t| t.estimated_pixels).max().unwrap_or(1).max(1);
    // ~7 bytes/pixel covers RGBA render buffer + opaque RGB working copy.
    let per_worker_bytes = max_pixels.saturating_mul(7).max(1);
    let memory_cap = (WORKER_MEMORY_BUDGET / per_worker_bytes).max(1) as usize;
    desired.min(memory_cap).min(page_count.max(1)).max(1)
}

fn premultiplied_rgba_over_white_rgb(rgba: &[u8]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((rgba.len() / 4) * 3);
    for px in rgba.as_chunks::<4>().0 {
        let gap = 255_u32.saturating_sub(u32::from(px[3]));
        rgb.push((u32::from(px[0]) + gap).min(255) as u8);
        rgb.push((u32::from(px[1]) + gap).min(255) as u8);
        rgb.push((u32::from(px[2]) + gap).min(255) as u8);
    }
    rgb
}

fn resize_rgb(rgb: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Result<Vec<u8>, String> {
    let src = RgbImage::from_raw(src_w, src_h, rgb.to_vec()).ok_or_else(|| "invalid source RGB buffer size".to_string())?;
    let resized = resize(&src, dst_w, dst_h, FilterType::Lanczos3);
    Ok(resized.into_raw())
}

struct EncodedResult {
    width: u32,
    height: u32,
    bytes: Vec<u8>,
    downscaled: bool,
    over_limit: bool,
}

#[derive(Debug)]
enum EncodeFail {
    Cancelled,
    Msg(String),
}

fn encode_with_limit(
    width: u32,
    height: u32,
    rgb: Vec<u8>,
    dpi_metadata: (f32, f32),
    options: &ImageExtractOptions,
    cancel: &AtomicBool,
) -> Result<EncodedResult, EncodeFail> {
    if cancel.load(Ordering::Relaxed) {
        return Err(EncodeFail::Cancelled);
    }
    let Some(max_bytes) = options.size_limit.and_then(SizeLimit::max_bytes) else {
        let dpi = dpi_for_format(options.format, options.png_embed_dpi, dpi_metadata);
        let bytes = encode_rgb(width, height, &rgb, options.format, options.jpeg_quality, PngCompression::Fast, dpi).map_err(EncodeFail::Msg)?;
        return Ok(EncodedResult { width, height, bytes, downscaled: false, over_limit: false });
    };

    if options.format.is_jpeg() {
        return encode_jpeg_with_limit(width, height, &rgb, dpi_metadata, options, max_bytes, cancel);
    }
    encode_lossless_with_limit(width, height, &rgb, dpi_metadata, options, max_bytes, cancel)
}

fn encode_jpeg_with_limit(
    base_w: u32,
    base_h: u32,
    base_rgb: &[u8],
    base_dpi: (f32, f32),
    options: &ImageExtractOptions,
    max_bytes: u64,
    cancel: &AtomicBool,
) -> Result<EncodedResult, EncodeFail> {
    let initial_q = options.jpeg_quality.min(JPEG_CAPPED_MAX_QUALITY);
    if let Some(bytes) = try_jpeg_quality_search(base_w, base_h, base_rgb, options.format, initial_q, base_dpi, max_bytes, cancel)? {
        return Ok(EncodedResult { width: base_w, height: base_h, bytes, downscaled: false, over_limit: false });
    }

    let mut smallest: Option<(u32, u32, Vec<u8>)> = None;
    for factor in DOWNSCALE_FACTORS {
        if cancel.load(Ordering::Relaxed) {
            return Err(EncodeFail::Cancelled);
        }
        let sw = ((f64::from(base_w) * factor).round() as u32).max(1);
        let sh = ((f64::from(base_h) * factor).round() as u32).max(1);
        let scaled_rgb = resize_rgb(base_rgb, base_w, base_h, sw, sh).map_err(EncodeFail::Msg)?;
        let scaled_dpi = (base_dpi.0 * (sw as f32 / base_w.max(1) as f32), base_dpi.1 * (sh as f32 / base_h.max(1) as f32));

        if let Some(bytes) = try_jpeg_quality_search(sw, sh, &scaled_rgb, options.format, initial_q, scaled_dpi, max_bytes, cancel)? {
            return Ok(EncodedResult { width: sw, height: sh, bytes, downscaled: true, over_limit: false });
        }
        let floor_bytes =
            encode_rgb(sw, sh, &scaled_rgb, options.format, JPEG_MIN_QUALITY, PngCompression::Fast, Some(scaled_dpi)).map_err(EncodeFail::Msg)?;
        update_smallest(&mut smallest, sw, sh, floor_bytes);
    }

    if let Some((w, h, bytes)) = smallest {
        return Ok(EncodedResult { width: w, height: h, bytes, downscaled: true, over_limit: true });
    }
    Err(EncodeFail::Msg("unable to encode JPEG".into()))
}

#[allow(clippy::too_many_arguments)]
fn try_jpeg_quality_search(
    width: u32,
    height: u32,
    rgb: &[u8],
    format: ExtractFormat,
    initial_q: u8,
    dpi: (f32, f32),
    max_bytes: u64,
    cancel: &AtomicBool,
) -> Result<Option<Vec<u8>>, EncodeFail> {
    if cancel.load(Ordering::Relaxed) {
        return Err(EncodeFail::Cancelled);
    }
    let first = encode_rgb(width, height, rgb, format, initial_q, PngCompression::Fast, Some(dpi)).map_err(EncodeFail::Msg)?;
    if first.len() as u64 <= max_bytes {
        return Ok(Some(first));
    }
    if initial_q <= JPEG_MIN_QUALITY {
        return Ok(None);
    }

    if cancel.load(Ordering::Relaxed) {
        return Err(EncodeFail::Cancelled);
    }
    let floor = encode_rgb(width, height, rgb, format, JPEG_MIN_QUALITY, PngCompression::Fast, Some(dpi)).map_err(EncodeFail::Msg)?;
    if floor.len() as u64 > max_bytes {
        return Ok(None);
    }

    let mut best = floor;
    let mut lo = JPEG_MIN_QUALITY;
    let mut hi = initial_q.saturating_sub(1);
    while lo < hi {
        if cancel.load(Ordering::Relaxed) {
            return Err(EncodeFail::Cancelled);
        }
        let mid = lo + (hi - lo).div_ceil(2);
        let candidate = encode_rgb(width, height, rgb, format, mid, PngCompression::Fast, Some(dpi)).map_err(EncodeFail::Msg)?;
        if candidate.len() as u64 <= max_bytes {
            best = candidate;
            lo = mid;
        } else {
            hi = mid.saturating_sub(1);
        }
    }
    Ok(Some(best))
}

fn encode_lossless_with_limit(
    base_w: u32,
    base_h: u32,
    base_rgb: &[u8],
    base_dpi: (f32, f32),
    options: &ImageExtractOptions,
    max_bytes: u64,
    cancel: &AtomicBool,
) -> Result<EncodedResult, EncodeFail> {
    let base_meta_dpi = dpi_for_format(options.format, options.png_embed_dpi, base_dpi);
    let first =
        encode_rgb(base_w, base_h, base_rgb, options.format, options.jpeg_quality, PngCompression::Best, base_meta_dpi).map_err(EncodeFail::Msg)?;
    if first.len() as u64 <= max_bytes {
        return Ok(EncodedResult { width: base_w, height: base_h, bytes: first, downscaled: false, over_limit: false });
    }

    let mut smallest = Some((base_w, base_h, first));
    for factor in DOWNSCALE_FACTORS {
        if cancel.load(Ordering::Relaxed) {
            return Err(EncodeFail::Cancelled);
        }
        let sw = ((f64::from(base_w) * factor).round() as u32).max(1);
        let sh = ((f64::from(base_h) * factor).round() as u32).max(1);
        let scaled_rgb = resize_rgb(base_rgb, base_w, base_h, sw, sh).map_err(EncodeFail::Msg)?;
        let scaled_dpi = (base_dpi.0 * (sw as f32 / base_w.max(1) as f32), base_dpi.1 * (sh as f32 / base_h.max(1) as f32));
        let meta_dpi = dpi_for_format(options.format, options.png_embed_dpi, scaled_dpi);
        let bytes = encode_rgb(sw, sh, &scaled_rgb, options.format, options.jpeg_quality, PngCompression::Best, meta_dpi).map_err(EncodeFail::Msg)?;
        if bytes.len() as u64 <= max_bytes {
            return Ok(EncodedResult { width: sw, height: sh, bytes, downscaled: true, over_limit: false });
        }
        update_smallest(&mut smallest, sw, sh, bytes);
    }

    if let Some((w, h, bytes)) = smallest {
        return Ok(EncodedResult { width: w, height: h, bytes, downscaled: true, over_limit: true });
    }
    Err(EncodeFail::Msg("unable to encode image".into()))
}

fn update_smallest(slot: &mut Option<(u32, u32, Vec<u8>)>, w: u32, h: u32, bytes: Vec<u8>) {
    let replace = match slot {
        None => true,
        Some((_, _, prev)) => bytes.len() < prev.len(),
    };
    if replace {
        *slot = Some((w, h, bytes));
    }
}

const fn dpi_for_format(format: ExtractFormat, png_embed_dpi: bool, dpi: (f32, f32)) -> Option<(f32, f32)> {
    match format {
        ExtractFormat::Png if !png_embed_dpi => None,
        _ => Some(dpi),
    }
}

fn encode_rgb(
    width: u32,
    height: u32,
    rgb: &[u8],
    format: ExtractFormat,
    jpeg_quality: u8,
    png_compression: PngCompression,
    dpi: Option<(f32, f32)>,
) -> Result<Vec<u8>, String> {
    let mut img = Image::from_u8(width, height, ChannelLayout::Rgb, rgb.to_vec()).map_err(|e| e.to_string())?;
    img.meta.dpi = dpi;
    let opts =
        EncodeOptions { jpeg_quality: jpeg_quality.clamp(1, 100), png_compression, tiff_compression: TiffCompression::Lzw, ..Default::default() };
    craft_image_codecs::encode(&img, format.codec_format(), &opts).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_stem_preserves_unicode_and_guards_reserved_names() {
        assert_eq!(sanitize_stem("/tmp/Quarterly Report (2026)!.pdf", "jpg"), "Quarterly_Report_2026");
        assert_eq!(sanitize_stem("مستند عربي جميل.PDF", "png"), "مستند_عربي_جميل");
        assert_eq!(sanitize_stem("CON.pdf", "jpg"), "_CON");
        assert_eq!(sanitize_stem("...", "jpg"), "Document");
    }

    #[test]
    fn zero_padding_grows_above_999_pages() {
        assert_eq!(zero_pad_width(1), 3);
        assert_eq!(zero_pad_width(999), 3);
        assert_eq!(zero_pad_width(1000), 4);
    }

    #[test]
    fn plan_output_names_avoids_overwriting_existing_subfolders_and_flat_files() {
        let mut opts = ImageExtractOptions {
            document_name: "Report.pdf".into(),
            format: ExtractFormat::Jpg,
            naming: NamingMode::DocumentName,
            create_subfolder: true,
            ..Default::default()
        };
        let planned = plan_output_names(&[0, 1], 10, &opts, |d| d == "Report" || d == "Report_2", |_| false);
        assert_eq!(planned.subfolder.as_deref(), Some("Report_3"));
        assert_eq!(planned.file_names, vec!["Report_001.jpg", "Report_002.jpg"]);

        opts.create_subfolder = false;
        let flat = plan_output_names(&[0, 1], 10, &opts, |_| false, |f| f == "Report_002.jpg");
        assert_eq!(flat.subfolder, None);
        assert_eq!(flat.file_names, vec!["Report_2_001.jpg", "Report_2_002.jpg"]);
    }

    #[test]
    fn plan_output_names_page_prefix_and_duplicate_pages() {
        let opts = ImageExtractOptions {
            document_name: "Deck.pdf".into(),
            format: ExtractFormat::Png,
            naming: NamingMode::PagePrefix,
            create_subfolder: true,
            ..Default::default()
        };
        let planned = plan_output_names(&[4, 4], 12, &opts, |_| false, |_| false);
        assert_eq!(planned.subfolder.as_deref(), Some("Deck"));
        assert_eq!(planned.file_names, vec!["Page_005.png", "Page_005_2.png"]);
    }

    #[test]
    fn proportional_and_stretch_targets_enforce_8192_and_64mp_caps() {
        // US Letter at 72 pt/inch: 612 x 792 pt -> at 300 DPI = 2550 x 3300 px
        let dims = dimensions_from_dpi(612.0, 792.0, 300).unwrap();
        assert_eq!(dims, PixelDimensions { width: 2550, height: 3300 });

        assert!(validate_dimensions(8192, 8192).is_err());
        assert!(validate_dimensions(8193, 100).is_err());
        assert!(validate_dimensions(8000, 8000).is_ok());

        // Locked aspect ratio on two pages of different size
        let sizes = vec![(612.0, 792.0), (1224.0, 792.0)];
        let h = proportional_height(612.0, 792.0, 1224).unwrap();
        assert_eq!(h, 1584);
        let opts_locked = ImageExtractOptions {
            custom_dimensions: Some(PixelDimensions { width: 1224, height: h }),
            reference_page: Some(0),
            lock_aspect_ratio: true,
            ..Default::default()
        };
        let t0 = plan_page_target(0, &sizes, &opts_locked).unwrap();
        let t1 = plan_page_target(1, &sizes, &opts_locked).unwrap();
        assert!((t0.render_scale - 2.0).abs() < 1e-3);
        assert!((t1.render_scale - 2.0).abs() < 1e-3);

        // Unlocked stretch forces exact dimensions and per-axis DPI metadata
        let opts_stretch = ImageExtractOptions {
            custom_dimensions: Some(PixelDimensions { width: 1600, height: 900 }),
            lock_aspect_ratio: false,
            ..Default::default()
        };
        let ts = plan_page_target(0, &sizes, &opts_stretch).unwrap();
        assert_eq!(ts.output_dimensions, Some((1600, 900)));
        assert!(ts.dpi_metadata.0 > ts.dpi_metadata.1);
    }

    #[test]
    fn jpeg_size_limit_reduces_quality_and_png_omits_phys_by_default() {
        // Synthetic textured RGB buffer so JPEG varies noticeably with quality.
        let (w, h) = (320, 240);
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                rgb.push(((x * 13 + y * 7) % 256) as u8);
                rgb.push(((x * 3 ^ y * 11) % 256) as u8);
                rgb.push(((x * 5 + y * 19) % 256) as u8);
            }
        }
        let q90 = encode_rgb(w, h, &rgb, ExtractFormat::Jpg, 90, PngCompression::Fast, Some((150.0, 150.0))).unwrap();
        let q30 = encode_rgb(w, h, &rgb, ExtractFormat::Jpg, 30, PngCompression::Fast, Some((150.0, 150.0))).unwrap();
        assert!(q30.len() < q90.len(), "expected lower quality JPEG to be smaller");

        let mid_limit_bytes = ((q30.len() + q90.len()) / 2) as u64;
        let kb = ((mid_limit_bytes / 1024) as u32).max(1);
        let opts = ImageExtractOptions {
            format: ExtractFormat::Jpg,
            jpeg_quality: 90,
            size_limit: Some(SizeLimit::new(kb, SizeUnit::Kb).unwrap()),
            ..Default::default()
        };
        let res = encode_with_limit(w, h, rgb.clone(), (150.0, 150.0), &opts, &AtomicBool::new(false)).unwrap();
        assert!(res.bytes.len() <= kb as usize * 1024);

        // PNG omits pHYs by default (png_embed_dpi: false)
        let png_opts = ImageExtractOptions { format: ExtractFormat::Png, ..Default::default() };
        let png_res = encode_with_limit(w, h, rgb, (300.0, 300.0), &png_opts, &AtomicBool::new(false)).unwrap();
        let decoded = craft_image_codecs::decode(&png_res.bytes).unwrap();
        assert_eq!(decoded.meta.dpi, None);
    }

    #[test]
    fn cancelled_encode_aborts_cleanly() {
        let cancel = AtomicBool::new(true);
        let rgb = vec![128; 16 * 16 * 3];
        let opts = ImageExtractOptions::default();
        assert!(matches!(encode_with_limit(16, 16, rgb, (72.0, 72.0), &opts, &cancel), Err(EncodeFail::Cancelled)));
    }

    #[test]
    fn parse_page_range_supports_ranges_and_labels() {
        let labels = vec!["i".into(), "ii".into(), "1".into()];
        assert_eq!(parse_page_range("i-ii, 3", 3, &labels).unwrap(), vec![0, 1, 2]);
        assert_eq!(parse_page_range("(2)-3", 3, &labels).unwrap(), vec![1, 2]);
        assert!(parse_page_range("", 3, &labels).is_err());
        assert!(parse_page_range("99", 3, &labels).is_err());
    }
}
