//! Left-panel tool for extracting PDF pages to individual raster images.
//!
//! Renders inside the shared left Tools dock (`LeftPanel::Tool("image_extract")`) and drives
//! [`pdfcraft_engine::image_extract`] asynchronously on desktop worker threads (via
//! [`JobQueue`]) or one page per frame on `wasm32` so progress and mid-run cancellation stay
//! responsive.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use craft::behavior::IconId;
use craft::host::queue::{JobQueue, Priority};
use craft::host::{PickRequest, WriteIntent};
use craft::theme::Variant;
use craft::theme::variant::Tone;
use craft::ui::buttons::{Button, ToggleButton};
use craft::ui::choice::Checkbox;
use craft::ui::choice::Segmented;
use craft::ui::contract::{Bind, Entry, Gap, Props as _, Scroll, Show as _, ShowContainer as _};
use craft::ui::display::{Progress, Shade, Text};
use craft::ui::form::{Field, SliderField};
use craft::ui::layout_components::{Row, Stack};
use craft::ui::notices::Notice;
use craft::ui::pickers::Select;
use craft::ui::style::TypeRole;
use craft::ui::text::{NumberField, TextField};
use egui::Ui;
use pdfcraft_engine::Document;
use pdfcraft_engine::image_extract::{
    DEFAULT_DPI, DEFAULT_JPEG_QUALITY, DPI_PRESETS, ExtractError, ExtractFormat, ExtractReport, ImageExtractOptions, MAX_DPI, MAX_IMAGE_SIDE,
    MIN_DPI, NamingMode, PixelDimensions, PlannedOutputs, SizeLimit, SizeUnit, dimensions_from_dpi, implied_dpi, parse_page_range, plan_output_names,
    proportional_height, proportional_width, validate_dimensions, validate_options,
};
#[cfg(not(target_arch = "wasm32"))]
use pdfcraft_engine::image_extract::{MAX_WORKERS, extract_pages};

use super::job_count::JobCount;
use crate::PdfCraftApp;

/// Background job queue for desktop image extraction runs.
pub(crate) type ImageExtractJobs = JobQueue<(), Result<ExtractReport, ExtractError>>;

/// How pages are chosen in the UI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PageSelectionMode {
    #[default]
    All,
    Current,
    Custom,
}

#[cfg(target_arch = "wasm32")]
pub(crate) struct WasmExtractJob {
    renderer: pdfcraft_render::PageRenderer,
    pages: Vec<usize>,
    planned: PlannedOutputs,
    targets: Vec<pdfcraft_engine::image_extract::PageTarget>,
    options: ImageExtractOptions,
    cursor: usize,
    report: ExtractReport,
}

/// Active background or stepped extraction run.
pub struct ExtractRun {
    pub count: Arc<JobCount>,
    pub cancel: Arc<AtomicBool>,
    pub done: usize,
    pub total: usize,
    #[cfg(target_arch = "wasm32")]
    pub(crate) wasm_job: Option<WasmExtractJob>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PreviewKey {
    folder: String,
    format: ExtractFormat,
    naming: NamingMode,
    create_subfolder: bool,
    doc_name: String,
    doc_pages: usize,
    pages: Vec<usize>,
}

#[derive(Clone, Debug)]
struct CachedPreview {
    key: PreviewKey,
    planned: PlannedOutputs,
}

/// Persistent UI draft and run state for the Pages-to-images panel.
pub struct ImageExtractState {
    pub format: ExtractFormat,
    pub page_mode: PageSelectionMode,
    pub pages_text: String,
    pub dpi: u32,
    pub custom_pixels: bool,
    pub width_px: u32,
    pub height_px: u32,
    pub lock_aspect_ratio: bool,
    pub jpeg_quality: u8,
    pub use_size_limit: bool,
    pub size_limit_value: u32,
    pub size_limit_unit: SizeUnit,
    pub naming: NamingMode,
    pub create_subfolder: bool,
    pub output_folder: String,
    pub workers: Option<usize>,
    last_sync: Option<(u64, usize)>,
    preview_cache: Option<CachedPreview>,
    pub status: Option<ExtractRun>,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) jobs: Option<ImageExtractJobs>,
    pub last_notice: Option<(Tone, String, Vec<String>)>,
}

impl Default for ImageExtractState {
    fn default() -> Self {
        Self {
            format: ExtractFormat::Jpg,
            page_mode: PageSelectionMode::All,
            pages_text: String::new(),
            dpi: DEFAULT_DPI,
            custom_pixels: false,
            width_px: 1275,
            height_px: 1650,
            lock_aspect_ratio: true,
            jpeg_quality: DEFAULT_JPEG_QUALITY,
            use_size_limit: false,
            size_limit_value: 500,
            size_limit_unit: SizeUnit::Kb,
            naming: NamingMode::DocumentName,
            create_subfolder: true,
            output_folder: String::new(),
            workers: None,
            last_sync: None,
            preview_cache: None,
            status: None,
            #[cfg(not(target_arch = "wasm32"))]
            jobs: None,
            last_notice: None,
        }
    }
}

impl ImageExtractState {
    /// Construct panel state wired to the host's job queue.
    pub(crate) fn with_queue(jobs: ImageExtractJobs) -> Self {
        #[cfg(target_arch = "wasm32")]
        let _ = jobs;
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            jobs: Some(jobs),
            ..Default::default()
        }
    }

    fn doc_name(doc: &Document) -> &str {
        if doc.name.trim().is_empty() { doc.path.as_deref().unwrap_or("") } else { &doc.name }
    }

    fn reference_page(&self, doc: &Document, current_page: usize, selected: Option<&[usize]>) -> usize {
        let max_idx = doc.info.pages.len().saturating_sub(1);
        selected.and_then(|s| s.first().copied()).unwrap_or(current_page).min(max_idx)
    }

    fn ref_points(doc: &Document, ref_page: usize) -> (f32, f32) {
        doc.info.pages.get(ref_page).map_or((612.0, 792.0), |p| (p.width.max(1.0), p.height.max(1.0)))
    }

    /// Sync computed pixel dimensions and initial output folder when the document or reference page changes.
    pub fn sync_for_document(&mut self, doc: &Document, current_page: usize, browser_saves: bool) {
        let selected = self.selected_pages(doc, current_page).ok();
        let ref_page = self.reference_page(doc, current_page, selected.as_deref());
        let key = (doc.id.0, ref_page);
        if self.last_sync == Some(key) {
            return;
        }
        self.last_sync = Some(key);

        if !self.custom_pixels {
            let (pt_w, pt_h) = Self::ref_points(doc, ref_page);
            if let Ok(dims) = dimensions_from_dpi(pt_w, pt_h, self.dpi) {
                self.width_px = dims.width;
                self.height_px = dims.height;
            }
        }

        #[cfg(not(target_arch = "wasm32"))]
        if self.output_folder.is_empty()
            && !browser_saves
            && let Some(parent) = doc.path.as_deref().and_then(|p| Path::new(p).parent())
            && !parent.as_os_str().is_empty()
            && crate::agent_scope::check(parent, crate::agent_scope::FileUse::Write).is_ok()
        {
            self.output_folder = parent.to_string_lossy().into_owned();
            self.preview_cache = None;
        }
        #[cfg(target_arch = "wasm32")]
        let _ = browser_saves;
    }

    /// Resolve the 0-based page list implied by the current selection mode.
    pub fn selected_pages(&self, doc: &Document, current_page: usize) -> Result<Vec<usize>, String> {
        let count = doc.info.pages.len();
        if count == 0 {
            return Err(tl!("This document has no pages.").to_string());
        }
        match self.page_mode {
            PageSelectionMode::All => Ok((0..count).collect()),
            PageSelectionMode::Current => Ok(vec![current_page.min(count - 1)]),
            PageSelectionMode::Custom => {
                let labels: Vec<String> = doc.info.pages.iter().map(|p| p.label.clone()).collect();
                parse_page_range(&self.pages_text, count, &labels)
            }
        }
    }

    /// Update resolution from DPI and recompute reference pixel dimensions.
    pub fn set_dpi(&mut self, dpi: u32, pt_w: f32, pt_h: f32) {
        self.dpi = dpi.clamp(MIN_DPI, MAX_DPI);
        self.custom_pixels = false;
        if let Ok(dims) = dimensions_from_dpi(pt_w, pt_h, self.dpi) {
            self.width_px = dims.width;
            self.height_px = dims.height;
        }
    }

    /// Apply a new user-entered width, proportionally updating height when locked.
    pub fn set_width_px(&mut self, width: u32, pt_w: f32, pt_h: f32) {
        self.width_px = width.max(1);
        self.custom_pixels = true;
        if self.lock_aspect_ratio {
            if let Ok(h) = proportional_height(pt_w, pt_h, self.width_px) {
                self.height_px = h;
            }
            self.dpi = implied_dpi(pt_w, self.width_px);
        }
    }

    /// Apply a new user-entered height, proportionally updating width when locked.
    pub fn set_height_px(&mut self, height: u32, pt_w: f32, pt_h: f32) {
        self.height_px = height.max(1);
        self.custom_pixels = true;
        if self.lock_aspect_ratio {
            if let Ok(w) = proportional_width(pt_w, pt_h, self.height_px) {
                self.width_px = w;
            }
            self.dpi = implied_dpi(pt_w, self.width_px);
        }
    }

    /// Build validated engine extraction options for `doc` and `ref_page`.
    pub fn build_options(&self, doc: &Document, ref_page: usize) -> Result<ImageExtractOptions, String> {
        let custom_dimensions = if self.custom_pixels {
            validate_dimensions(self.width_px, self.height_px).map_err(|e| e.to_string())?;
            Some(PixelDimensions { width: self.width_px, height: self.height_px })
        } else {
            None
        };
        let size_limit =
            if self.use_size_limit { Some(SizeLimit::new(self.size_limit_value, self.size_limit_unit).map_err(|e| e.to_string())?) } else { None };
        let options = ImageExtractOptions {
            format: self.format,
            dpi: self.dpi,
            jpeg_quality: self.jpeg_quality,
            custom_dimensions,
            reference_page: Some(ref_page),
            lock_aspect_ratio: self.lock_aspect_ratio,
            size_limit,
            naming: self.naming,
            document_name: Self::doc_name(doc).to_string(),
            create_subfolder: self.create_subfolder,
            workers: self.workers,
            png_embed_dpi: false,
        };
        validate_options(&options).map_err(|e| e.to_string())?;
        Ok(options)
    }

    fn invalidate_preview(&mut self) {
        self.preview_cache = None;
    }

    fn preview_plan(&mut self, doc: &Document, pages: &[usize], browser_saves: bool, options: &ImageExtractOptions) -> PlannedOutputs {
        let folder = if browser_saves { String::new() } else { self.output_folder.trim().to_string() };
        let key = PreviewKey {
            folder: folder.clone(),
            format: options.format,
            naming: options.naming,
            create_subfolder: options.create_subfolder && !browser_saves,
            doc_name: options.document_name.clone(),
            doc_pages: doc.info.pages.len(),
            pages: pages.to_vec(),
        };
        if let Some(cached) = &self.preview_cache
            && cached.key == key
        {
            return cached.planned.clone();
        }
        let planned = compute_planned_outputs(pages, doc.info.pages.len(), options, Path::new(&folder), browser_saves);
        self.preview_cache = Some(CachedPreview { key, planned: planned.clone() });
        planned
    }
}

fn compute_planned_outputs(
    pages: &[usize],
    doc_page_count: usize,
    options: &ImageExtractOptions,
    folder: &Path,
    browser_saves: bool,
) -> PlannedOutputs {
    if browser_saves {
        let mut browser_opts = options.clone();
        browser_opts.create_subfolder = false;
        return plan_output_names(pages, doc_page_count, &browser_opts, |_| false, |_| false);
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let can_probe =
            !folder.as_os_str().is_empty() && folder.is_absolute() && crate::agent_scope::check(folder, crate::agent_scope::FileUse::Write).is_ok();
        plan_output_names(
            pages,
            doc_page_count,
            options,
            |d| can_probe && folder.join(d).symlink_metadata().is_ok(),
            |f| can_probe && folder.join(f).symlink_metadata().is_ok(),
        )
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = folder;
        plan_output_names(pages, doc_page_count, options, |_| false, |_| false)
    }
}

fn validate_folder_path(raw: &str, browser_saves: bool) -> Option<(Tone, String)> {
    if browser_saves {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some((Tone::Warn, tl!("Choose an output folder.").to_string()));
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let p = Path::new(trimmed);
        if !p.is_absolute() {
            return Some((Tone::Bad, tl!("Output folder must be an absolute path.").to_string()));
        }
        if let Err(err) = crate::agent_scope::check(p, crate::agent_scope::FileUse::Write) {
            return Some((Tone::Bad, err));
        }
        if let Ok(meta) = p.symlink_metadata()
            && !meta.is_dir()
        {
            return Some((Tone::Bad, tl!("Output path must be a folder, not a file.").to_string()));
        }
    }
    None
}

#[derive(Default)]
struct PanelActions {
    pick_folder: bool,
    reset_dpi: bool,
    start: bool,
    cancel: bool,
    dismiss_notice: bool,
}

/// Draw the Pages-to-images UI inside the shared left tool panel.
pub(crate) fn panel(app: &mut PdfCraftApp, ui: &mut Ui) {
    let Some((doc_index, doc_id)) = app.active_ids() else {
        Notice::new(Tone::Info, tl!("Open a PDF to extract its pages as images.")).show(ui);
        return;
    };
    let current_page = app.views.get(doc_index).map_or(0, |v| v.current());
    let browser_saves = app.host.files().browser_saves();
    let mut actions = PanelActions::default();

    let (ref_pts, doc_parent) = {
        let Some(doc) = app.session.get(doc_id) else {
            return;
        };
        app.image_extract.sync_for_document(doc, current_page, browser_saves);
        let copy_allowed = doc.allows_copying();

        Stack::new().fill().show(ui, |ui, _| {
            Stack::new().fill().scroll(Scroll::vertical()).gap(Gap::Row).show(ui, |ui, _| {
                if !copy_allowed {
                    Notice::new(Tone::Warn, tl!("Copy protection on this document stops image extraction.")).show(ui);
                }
                show_format_and_pages(&mut app.image_extract, doc, current_page, ui);
                show_sizing_controls(&mut app.image_extract, doc, current_page, ui, &mut actions);
                show_quality_and_limit(&mut app.image_extract, ui);
                show_output_controls(&mut app.image_extract, doc, current_page, browser_saves, ui, &mut actions);
            });

            Stack::new().fill_width().gap(Gap::Tight).show(ui, |ui, _| {
                show_footer(&mut app.image_extract, doc, current_page, browser_saves, copy_allowed, ui, &mut actions);
            });
        });

        let selected = app.image_extract.selected_pages(doc, current_page).ok();
        let ref_page = app.image_extract.reference_page(doc, current_page, selected.as_deref());
        let pts = ImageExtractState::ref_points(doc, ref_page);
        let parent = doc.path.as_deref().and_then(|p| Path::new(p).parent()).map(Path::to_path_buf);
        (pts, parent)
    };

    handle_actions(app, doc_id, current_page, ref_pts, doc_parent, actions);
}

fn show_format_and_pages(state: &mut ImageExtractState, doc: &Document, current_page: usize, ui: &mut Ui) {
    let busy = state.status.is_some();
    let format_entries: Vec<Entry<ExtractFormat>> = ExtractFormat::ALL.iter().map(|&f| Entry::new(f, f.label())).collect();
    if let Some(next) = Segmented::new(tl!("Format"), Bind::given(state.format), &format_entries).enabled(!busy).show(ui).value().copied() {
        state.format = next;
        state.invalidate_preview();
    }

    let page_modes = [
        Entry::new(PageSelectionMode::All, tl!("All").to_owned()),
        Entry::new(PageSelectionMode::Current, tl!("Current").to_owned()),
        Entry::new(PageSelectionMode::Custom, tl!("Range").to_owned()),
    ];
    if let Some(mode) = Segmented::new(tl!("Pages"), Bind::given(state.page_mode), &page_modes).enabled(!busy).show(ui).value().copied() {
        state.page_mode = mode;
        state.invalidate_preview();
    }

    if state.page_mode == PageSelectionMode::Custom {
        let mut range = state.pages_text.clone();
        Field::new(tl!("Page range")).id_salt("img-extract-range").show(ui, |ui, _| {
            TextField::new(tl!("Page range"), Bind::bound(&mut range)).placeholder("1-3, 5").enabled(!busy).show(ui);
        });
        if range != state.pages_text {
            state.pages_text = range;
            state.invalidate_preview();
        }
    }

    match state.selected_pages(doc, current_page) {
        Ok(pages) => {
            let msg = if pages.len() == 1 {
                crate::i18n::fmt(tl!("1 page selected (page {p})"), &[("p", &(pages[0] + 1).to_string())])
            } else {
                crate::i18n::fmt(tl!("{n} pages selected"), &[("n", &pages.len().to_string())])
            };
            Text::new(msg).role(TypeRole::Caption).shade(Shade::Muted).show(ui);
        }
        Err(err) => {
            Notice::new(Tone::Bad, err).show(ui);
        }
    }
}

fn show_sizing_controls(state: &mut ImageExtractState, doc: &Document, current_page: usize, ui: &mut Ui, actions: &mut PanelActions) {
    let busy = state.status.is_some();
    let selected = state.selected_pages(doc, current_page).ok();
    let ref_page = state.reference_page(doc, current_page, selected.as_deref());
    let (pt_w, pt_h) = ImageExtractState::ref_points(doc, ref_page);

    Field::new(tl!("Resolution")).id_salt("img-extract-dpi-presets").show(ui, |ui, _| {
        Row::new().gap(Gap::Tight).show(ui, |ui, _| {
            for &preset in &DPI_PRESETS {
                let mut active = !state.custom_pixels && state.dpi == preset;
                if ToggleButton::new(preset.to_string(), Bind::bound(&mut active)).enabled(!busy).show(ui).value().is_some() {
                    state.set_dpi(preset, pt_w, pt_h);
                }
            }
        });
    });

    let mut dpi_val = Some(f64::from(state.dpi));
    Field::new(tl!("DPI")).id_salt("img-extract-dpi").show(ui, |ui, _| {
        NumberField::new(tl!("DPI"), Bind::bound(&mut dpi_val)).range(f64::from(MIN_DPI)..=f64::from(MAX_DPI)).step(1.0).enabled(!busy).show(ui);
    });
    if let Some(v) = dpi_val {
        let rounded = v.round().clamp(f64::from(MIN_DPI), f64::from(MAX_DPI)) as u32;
        if rounded != state.dpi {
            state.set_dpi(rounded, pt_w, pt_h);
        }
    }

    let ref_caption = crate::i18n::fmt(
        tl!("Page {p} size ({w} × {h} pt)"),
        &[("p", &(ref_page + 1).to_string()), ("w", &pt_w.round().to_string()), ("h", &pt_h.round().to_string())],
    );
    Text::new(ref_caption).role(TypeRole::Caption).shade(Shade::Muted).show(ui);

    let mut w_opt = Some(f64::from(state.width_px));
    let mut h_opt = Some(f64::from(state.height_px));
    Field::new(tl!("Width")).id_salt("img-extract-width").show(ui, |ui, _| {
        NumberField::new(tl!("Width"), Bind::bound(&mut w_opt)).range(1.0..=f64::from(MAX_IMAGE_SIDE)).step(1.0).unit("px").enabled(!busy).show(ui);
    });
    Field::new(tl!("Height")).id_salt("img-extract-height").show(ui, |ui, _| {
        NumberField::new(tl!("Height"), Bind::bound(&mut h_opt)).range(1.0..=f64::from(MAX_IMAGE_SIDE)).step(1.0).unit("px").enabled(!busy).show(ui);
    });

    if let Some(w) = w_opt {
        let next_w = w.round().clamp(1.0, f64::from(MAX_IMAGE_SIDE)) as u32;
        if next_w != state.width_px {
            state.set_width_px(next_w, pt_w, pt_h);
        }
    }
    if let Some(h) = h_opt {
        let next_h = h.round().clamp(1.0, f64::from(MAX_IMAGE_SIDE)) as u32;
        if next_h != state.height_px {
            state.set_height_px(next_h, pt_w, pt_h);
        }
    }

    let mut lock = state.lock_aspect_ratio;
    Checkbox::new(Bind::bound(&mut lock)).label(tl!("Lock aspect ratio")).enabled(!busy).show(ui);
    if lock != state.lock_aspect_ratio {
        state.lock_aspect_ratio = lock;
        if lock && state.custom_pixels {
            state.set_width_px(state.width_px, pt_w, pt_h);
        }
    }

    if state.custom_pixels {
        Row::new().gap(Gap::Tight).show(ui, |ui, _| {
            let note = if state.lock_aspect_ratio {
                crate::i18n::fmt(tl!("Custom pixel size (~{dpi} DPI)"), &[("dpi", &state.dpi.to_string())])
            } else {
                tl!("Stretches each page to exact pixel dimensions").to_string()
            };
            Text::new(note).role(TypeRole::Caption).shade(Shade::Muted).show(ui);
            if Button::new(tl!("Reset to DPI")).enabled(!busy).show(ui).clicked() {
                actions.reset_dpi = true;
            }
        });
    }

    if state.custom_pixels
        && let Err(err) = validate_dimensions(state.width_px, state.height_px)
    {
        Notice::new(Tone::Bad, err.to_string()).show(ui);
    }
}

fn show_quality_and_limit(state: &mut ImageExtractState, ui: &mut Ui) {
    let busy = state.status.is_some();
    let mut use_limit = state.use_size_limit;
    Checkbox::new(Bind::bound(&mut use_limit)).label(tl!("Limit size per file")).enabled(!busy).show(ui);
    state.use_size_limit = use_limit;

    if state.use_size_limit {
        let mut limit_val = Some(f64::from(state.size_limit_value));
        Field::new(tl!("Max size")).id_salt("img-extract-limit").show(ui, |ui, _| {
            NumberField::new(tl!("Max size"), Bind::bound(&mut limit_val)).range(1.0..=1_000_000.0).step(1.0).enabled(!busy).show(ui);
        });
        if let Some(v) = limit_val {
            state.size_limit_value = v.round().clamp(1.0, 1_000_000.0) as u32;
        }
        let unit_entries = [Entry::new(SizeUnit::Kb, SizeUnit::Kb.label()), Entry::new(SizeUnit::Mb, SizeUnit::Mb.label())];
        if let Some(u) = Segmented::new(tl!("Unit"), Bind::given(state.size_limit_unit), &unit_entries).enabled(!busy).show(ui).value().copied() {
            state.size_limit_unit = u;
        }
        if state.format.is_lossless() {
            Notice::new(Tone::Info, tl!("PNG and TIFF are lossless; tight size limits may downscale pages.")).show(ui);
        }
    } else if state.format.is_jpeg() {
        let mut q = f64::from(state.jpeg_quality);
        SliderField::new(tl!("JPEG quality"), Bind::bound(&mut q), 1.0..=100.0).step(1.0).typed_decimals(0).enabled(!busy).show(ui);
        state.jpeg_quality = q.round().clamp(1.0, 100.0) as u8;
    }
}

fn show_output_controls(
    state: &mut ImageExtractState,
    doc: &Document,
    current_page: usize,
    browser_saves: bool,
    ui: &mut Ui,
    actions: &mut PanelActions,
) {
    let busy = state.status.is_some();
    let naming_entries =
        [Entry::new(NamingMode::DocumentName, tl!("Doc_001").to_owned()), Entry::new(NamingMode::PagePrefix, tl!("Page_001").to_owned())];
    if let Some(n) = Segmented::new(tl!("File naming"), Bind::given(state.naming), &naming_entries).enabled(!busy).show(ui).value().copied() {
        state.naming = n;
        state.invalidate_preview();
    }

    if !browser_saves {
        let mut sub = state.create_subfolder;
        Checkbox::new(Bind::bound(&mut sub)).label(tl!("Create subfolder")).enabled(!busy).show(ui);
        if sub != state.create_subfolder {
            state.create_subfolder = sub;
            state.invalidate_preview();
        }

        let mut folder = state.output_folder.clone();
        Field::new(tl!("Output folder")).id_salt("img-extract-folder").show(ui, |ui, _| {
            TextField::new(tl!("Output folder"), Bind::bound(&mut folder)).placeholder(tl!("Choose a folder…")).enabled(!busy).show(ui);
        });
        if folder != state.output_folder {
            state.output_folder = folder;
            state.invalidate_preview();
        }
        if Button::new(tl!("Choose folder…")).enabled(!busy).show(ui).clicked() {
            actions.pick_folder = true;
        }
        if let Some((tone, msg)) = validate_folder_path(&state.output_folder, browser_saves) {
            Notice::new(tone, msg).show(ui);
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut entries = Vec::with_capacity(MAX_WORKERS + 1);
            entries.push(Entry::new(0_usize, tl!("Automatic").to_owned()));
            for w in 1..=MAX_WORKERS {
                entries.push(Entry::new(w, w.to_string()));
            }
            let current = state.workers.unwrap_or(0);
            Field::new(tl!("Workers")).id_salt("img-extract-workers").show(ui, |ui, _| {
                if let Some(picked) = Select::new(tl!("Workers"), Bind::given(current), &entries)
                    .id_salt("img-extract-workers-select")
                    .enabled(!busy)
                    .show(ui)
                    .events
                    .landed()
                    .copied()
                {
                    state.workers = (picked > 0).then_some(picked);
                }
            });
        }
    }

    if let Ok(pages) = state.selected_pages(doc, current_page) {
        let ref_page = state.reference_page(doc, current_page, Some(&pages));
        if let Ok(opts) = state.build_options(doc, ref_page) {
            let planned = state.preview_plan(doc, &pages, browser_saves, &opts);
            let sample = match (planned.file_names.first(), planned.file_names.last()) {
                (Some(first), Some(last)) if first != last => format!("{first} … {last}"),
                (Some(first), _) => first.clone(),
                _ => String::new(),
            };
            let target_line = match &planned.subfolder {
                Some(sub) => format!("{sub}/{sample}"),
                None => sample,
            };
            Text::new(crate::i18n::fmt(tl!("Preview: {path}"), &[("path", &target_line)])).role(TypeRole::Caption).shade(Shade::Muted).show(ui);
        }
    }
}

fn show_footer(
    state: &mut ImageExtractState,
    doc: &Document,
    current_page: usize,
    browser_saves: bool,
    copy_allowed: bool,
    ui: &mut Ui,
    actions: &mut PanelActions,
) {
    if let Some(run) = &mut state.status {
        if let Some((done, total)) = run.count.take_change() {
            run.done = done;
            run.total = total;
        }
        let total = run.total.max(1);
        let fraction = run.done as f32 / total as f32;
        let cancelling = run.cancel.load(Ordering::Relaxed);
        let status_label = if cancelling {
            tl!("Cancelling…").to_string()
        } else {
            crate::i18n::fmt(tl!("Extracting page {d} of {t}"), &[("d", &(run.done + 1).min(total).to_string()), ("t", &total.to_string())])
        };
        Progress::new(fraction).label(status_label.clone()).show(ui);
        Text::new(status_label).role(TypeRole::Caption).shade(Shade::Muted).show(ui);
        if Button::new(tl!("Cancel")).enabled(!cancelling).show(ui).clicked() {
            actions.cancel = true;
        }
        return;
    }

    if let Some((tone, msg, lines)) = &state.last_notice {
        let out = Notice::new(*tone, msg.clone()).lines(lines.clone()).dismiss().show(ui);
        if out.dismissed {
            actions.dismiss_notice = true;
        }
    }

    let pages_res = state.selected_pages(doc, current_page);
    let ref_page = state.reference_page(doc, current_page, pages_res.as_deref().ok());
    let opts_res = state.build_options(doc, ref_page);
    let folder_err = validate_folder_path(&state.output_folder, browser_saves);
    let ready = copy_allowed && pages_res.is_ok() && opts_res.is_ok() && folder_err.is_none();

    let mut btn = Button::new(tl!("Extract")).variant(Variant::PRIMARY).icon(IconId::new("image-plus")).enabled(ready);
    if !ready && !copy_allowed {
        btn = btn.tooltip(tl!("Document permissions disallow copying content."));
    }
    if btn.show(ui).clicked() {
        actions.start = true;
    }
}

fn handle_actions(
    app: &mut PdfCraftApp,
    doc_id: pdfcraft_engine::DocId,
    current_page: usize,
    (pt_w, pt_h): (f32, f32),
    doc_parent: Option<PathBuf>,
    actions: PanelActions,
) {
    if actions.dismiss_notice {
        app.image_extract.last_notice = None;
    }
    if actions.reset_dpi {
        app.image_extract.set_dpi(app.image_extract.dpi, pt_w, pt_h);
    }
    if actions.pick_folder {
        let mut req = PickRequest::folder("image_extract").title(tl!("Choose an output folder").to_string());
        let cur = PathBuf::from(app.image_extract.output_folder.trim());
        if cur.is_dir() {
            req = req.directory(cur);
        } else if let Some(parent) = doc_parent {
            req = req.default_directory(parent);
        }
        app.pick_first(req, None, |app, _, picked_dir| {
            app.image_extract.output_folder = picked_dir.to_string_lossy().into_owned();
            app.image_extract.invalidate_preview();
        });
    }
    if actions.cancel {
        app.cancel_image_extract();
    }
    if actions.start {
        app.start_image_extract(doc_id, current_page);
    }
}

impl PdfCraftApp {
    /// Cancel an active image extraction run if one is in progress.
    pub fn cancel_image_extract(&mut self) {
        if let Some(run) = &self.image_extract.status {
            run.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Start extracting selected pages using the current panel settings.
    pub fn start_image_extract(&mut self, doc_id: pdfcraft_engine::DocId, current_page: usize) {
        if self.image_extract.status.is_some() {
            return;
        }
        let Some(doc) = self.session.get(doc_id) else { return };
        if !doc.allows_copying() {
            self.image_extract.last_notice =
                Some((Tone::Warn, tl!("Copy protection on this document stops image extraction.").to_string(), Vec::new()));
            return;
        }
        let pages = match self.image_extract.selected_pages(doc, current_page) {
            Ok(p) => p,
            Err(e) => {
                self.image_extract.last_notice = Some((Tone::Bad, e, Vec::new()));
                return;
            }
        };
        let ref_page = self.image_extract.reference_page(doc, current_page, Some(&pages));
        let options = match self.image_extract.build_options(doc, ref_page) {
            Ok(o) => o,
            Err(e) => {
                self.image_extract.last_notice = Some((Tone::Bad, e, Vec::new()));
                return;
            }
        };

        let browser_saves = self.host.files().browser_saves();
        if let Some((tone, msg)) = validate_folder_path(&self.image_extract.output_folder, browser_saves) {
            self.image_extract.last_notice = Some((tone, msg, Vec::new()));
            return;
        }

        let source = doc.export_source();
        let doc_pages = source.sizes.len();
        let folder = PathBuf::from(self.image_extract.output_folder.trim());
        let planned = compute_planned_outputs(&pages, doc_pages, &options, &folder, browser_saves);

        let count = Arc::new(JobCount::default());
        count.set(0, pages.len());
        let cancel = Arc::new(AtomicBool::new(false));
        self.image_extract.last_notice = None;
        self.image_extract.invalidate_preview();

        #[cfg(target_arch = "wasm32")]
        {
            let _ = browser_saves;
            let targets = match pages.iter().map(|&p| pdfcraft_engine::image_extract::plan_page_target(p, &source.sizes, &options)).collect() {
                Ok(t) => t,
                Err(e) => {
                    self.image_extract.last_notice = Some((Tone::Bad, e.to_string(), Vec::new()));
                    return;
                }
            };
            let renderer = pdfcraft_render::PageRenderer::new(Arc::clone(&source.bytes), source.config.clone());
            let wasm_job = WasmExtractJob {
                renderer,
                pages: pages.clone(),
                planned: planned.clone(),
                targets,
                options,
                cursor: 0,
                report: ExtractReport { subfolder: planned.subfolder, lossless_size_note: false, ..Default::default() },
            };
            self.image_extract.status = Some(ExtractRun { count, cancel, done: 0, total: pages.len(), wasm_job: Some(wasm_job) });
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(jobs) = &self.image_extract.jobs else { return };
            let job_count = Arc::clone(&count);
            let job_cancel = Arc::clone(&cancel);
            let wake = self.wake.clone();
            let host = self.host.clone();
            let agent_guard = self.agent_guard.clone();
            let total = pages.len();

            let job_pages = pages.clone();
            let job_total = pages.len();
            jobs.submit((), Priority::VISIBLE, move |_| {
                let out_dir = match &planned.subfolder {
                    Some(sub) => folder.join(sub),
                    None => folder.clone(),
                };
                if !browser_saves {
                    if let Some(ref guard) = agent_guard
                        && let Err(e) = guard(&out_dir, crate::agent_scope::FileUse::Write)
                    {
                        return Err(ExtractError::Output(1, e));
                    }
                    std::fs::create_dir_all(&out_dir).map_err(|e| ExtractError::Output(1, e.to_string()))?;
                }

                let mut done = 0_usize;
                extract_pages(&source, &job_pages, &planned, &options, &job_cancel, |out| {
                    if browser_saves {
                        let _ = host.files().save(PickRequest::save("image_extract").file_name(&out.file_name), out.bytes);
                    } else {
                        host.files().write(&out_dir.join(&out.file_name), &out.bytes, WriteIntent::SaveAs).map_err(|e| e.to_string())?;
                    }
                    done += 1;
                    job_count.set(done, total);
                    wake.wake();
                    Ok(())
                })
            });

            self.image_extract.status = Some(ExtractRun { count, cancel, done: 0, total: job_total });
        }
    }

    /// Poll active image extraction jobs and deliver finished notices.
    pub(crate) fn poll_image_extract(&mut self, ctx: &egui::Context) {
        #[cfg(target_arch = "wasm32")]
        {
            if let Some(run) = &mut self.image_extract.status
                && let Some(job) = &mut run.wasm_job
            {
                if run.cancel.load(Ordering::Relaxed) {
                    job.report.cancelled = true;
                    let report = std::mem::take(&mut job.report);
                    self.image_extract.status = None;
                    self.finish_image_extract(Ok(report));
                    return;
                }
                if job.cursor < job.pages.len() {
                    let i = job.cursor;
                    let res = pdfcraft_engine::image_extract::extract_one_page(
                        &mut job.renderer,
                        job.pages[i],
                        job.planned.file_names[i].clone(),
                        &job.targets[i],
                        &job.options,
                        &run.cancel,
                    );
                    match res {
                        Ok(out) => {
                            let _ = self.host.files().save(PickRequest::save("image_extract").file_name(&out.file_name), out.bytes);
                            let page_num = out.page + 1;
                            if job.report.first_file.is_none() {
                                job.report.first_file = Some(out.file_name.clone());
                            }
                            job.report.last_file = Some(out.file_name);
                            job.report.written_count += 1;
                            if out.downscaled {
                                job.report.downscaled_pages.push(page_num);
                            }
                            if out.over_limit {
                                job.report.oversize_pages.push(page_num);
                            }
                            if job.targets[i].capped_to_limit {
                                let dpi = job.targets[i].dpi_metadata.0.min(job.targets[i].dpi_metadata.1);
                                job.report.lower_dpi = Some(job.report.lower_dpi.map_or(dpi, |cur| cur.min(dpi)));
                            }
                            job.cursor += 1;
                            run.done = job.cursor;
                            run.count.set(job.cursor, job.pages.len());
                            ctx.request_repaint();
                        }
                        Err(ExtractError::Cancelled) => {
                            job.report.cancelled = true;
                            let report = std::mem::take(&mut job.report);
                            self.image_extract.status = None;
                            self.finish_image_extract(Ok(report));
                        }
                        Err(err) => {
                            self.image_extract.status = None;
                            self.finish_image_extract(Err(err));
                        }
                    }
                    return;
                }
                job.report.lossless_size_note = job.options.size_limit.is_some() && job.options.format.is_lossless();
                let report = std::mem::take(&mut job.report);
                self.image_extract.status = None;
                self.finish_image_extract(Ok(report));
            }
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = ctx;
            let finished = self.image_extract.jobs.as_ref().and_then(JobQueue::try_recv);
            if let Some(finished) = finished {
                self.image_extract.status = None;
                self.finish_image_extract(finished.result);
            }
        }
    }

    fn finish_image_extract(&mut self, result: Result<ExtractReport, ExtractError>) {
        self.image_extract.invalidate_preview();
        match result {
            Ok(report) => {
                let mut lines = Vec::new();
                if let Some(sub) = &report.subfolder {
                    lines.push(crate::i18n::fmt(tl!("Saved in subfolder: {name}"), &[("name", sub)]));
                }
                if !report.downscaled_pages.is_empty() {
                    lines.push(crate::i18n::fmt(
                        tl!("Downscaled to fit size limit on pages: {pages}"),
                        &[("pages", &join_pages(&report.downscaled_pages))],
                    ));
                }
                if !report.oversize_pages.is_empty() {
                    lines.push(crate::i18n::fmt(tl!("Still over size limit on pages: {pages}"), &[("pages", &join_pages(&report.oversize_pages))]));
                }
                if report.lossless_size_note {
                    lines.push(tl!("Lossless format (PNG/TIFF): maximum compression used before downscaling.").to_string());
                }
                if let Some(dpi) = report.lower_dpi {
                    lines.push(crate::i18n::fmt(
                        tl!("Capped at 8192 px / 64 MP (~{dpi} DPI minimum)."),
                        &[("dpi", &(dpi.round() as u32).to_string())],
                    ));
                }
                let tone =
                    if report.cancelled || !report.oversize_pages.is_empty() || !report.downscaled_pages.is_empty() || report.lower_dpi.is_some() {
                        Tone::Warn
                    } else {
                        Tone::Good
                    };
                let summary = if report.cancelled {
                    crate::i18n::fmt(tl!("Extraction cancelled after {n} image(s)."), &[("n", &report.written_count.to_string())])
                } else if report.written_count == 1 {
                    tl!("Extracted 1 page image.").to_string()
                } else {
                    crate::i18n::fmt(tl!("Extracted {n} page images."), &[("n", &report.written_count.to_string())])
                };
                self.image_extract.last_notice = Some((tone, summary.clone(), lines));
                self.notify(summary);
            }
            Err(err) => {
                let msg = err.to_string();
                self.image_extract.last_notice = Some((Tone::Bad, msg.clone(), Vec::new()));
                self.notify(msg);
            }
        }
    }
}

fn join_pages(pages: &[usize]) -> String {
    pages.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixel_size_tracks_dpi_lock_and_reset() {
        let mut s = ImageExtractState::default();
        // US Letter: 612 x 792 pt
        s.set_dpi(300, 612.0, 792.0);
        assert_eq!((s.width_px, s.height_px, s.custom_pixels), (2550, 3300, false));

        s.set_width_px(1275, 612.0, 792.0);
        assert_eq!((s.width_px, s.height_px, s.custom_pixels, s.dpi), (1275, 1650, true, 150));

        // Unlocked keeps width independent of height.
        s.lock_aspect_ratio = false;
        s.set_height_px(900, 612.0, 792.0);
        assert_eq!((s.width_px, s.height_px, s.custom_pixels), (1275, 900, true));

        // Reset restores DPI-derived pixel dimensions.
        s.set_dpi(150, 612.0, 792.0);
        assert_eq!((s.width_px, s.height_px, s.custom_pixels), (1275, 1650, false));
    }

    #[test]
    fn folder_validation_rejects_empty_and_relative_paths() {
        assert_eq!(validate_folder_path("", false).map(|(t, _)| t), Some(Tone::Warn));
        assert_eq!(validate_folder_path("relative/folder", false).map(|(t, _)| t), Some(Tone::Bad));
        assert!(validate_folder_path("", true).is_none());
    }
}
