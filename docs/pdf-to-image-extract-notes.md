# Custom PDF-to-Image Extraction Module Notes

Feasibility assessment for bringing the PDF-to-image extraction workflow and options from **RaqmiPDF** (`mbdali/RaqmiPDF-src`) into this fork as an isolated custom module in PdfCraft.

## Verdict

**Possible without adding new third-party dependencies.**

Per [AGENTS.md](../AGENTS.md), PdfCraft is Rust-only with `unsafe_code = "forbid"`. RaqmiPDF's `.NET` 11 WPF / `PDFtoImage` (PDFium) / `SkiaSharp` code cannot be dropped in directly; instead, the extraction options, validation, naming, size-limit search, and side-pane UX are re-implemented in Rust using PdfCraft's existing crates (`pdfcraft-render`, `craft-image-codecs`, `image`, `egui` / `craft-ui`).

## What PdfCraft Already Provides

PdfCraft already ships a baseline page-to-image export (`export.image` in the UI, `doc_export_images` in automation) and all low-level primitives the custom module needs:

- **Pure-Rust page rendering:** `pdfcraft_render::PageRenderer` (vendored `hayro` backend, with tile support via `RenderRequest::tile` in `crates/render/src/raster.rs`).
- **In-process multi-threaded rendering:** `Exporter::images_on` in `crates/engine/src/export.rs` already renders and encodes pages concurrently using `std::thread::scope` with memory-bounded worker count calculation (and `1` worker on `wasm32`). PdfCraft does not need RaqmiPDF's separate `PDFtoImage.Parallel` worker processes.
- **Image codecs & resizing:** `craft_image_codecs` (PNG, JPEG with quality `1..=100`, TIFF) and `image::imageops::resize` are already workspace dependencies of `pdfcraft-engine` (`crates/engine/Cargo.toml`, used in `crates/engine/src/signature_scan.rs`).
- **Background jobs & cancellation:** `ExportJobs` (`JobQueue`) and `JobCount` (`crates/ui-egui/src/workflows/job_count.rs`, which already holds a `Cancel` token).

Built-in `export.image` (`crates/ui-egui/src/workflows/export_ui.rs`) and `doc_export_images` (`crates/automation/src/documents.rs`) currently expose only:
- Fixed UI DPI presets (`72`, `96`, `150`, `300`, `600`; automation accepts `18..=1200`),
- Formats `png`, `jpeg` (quality slider `10..=100`), and `tiff`,
- Acrobat-style page range,
- A modal parameter dialog + post-OK folder picker,
- `<stem>_page_<n>.<ext>` output naming, non-cancellable progress notice.

## RaqmiPDF Options to Port into the Custom Module

From RaqmiPDF (`src/RaqmiPDF/`):

1. **Format & extension distinction (`Models/ImageFormat.cs`):**
   - `JPG` (`.jpg`), `JPEG` (`.jpeg`), and `PNG` (`.png`) (optionally keeping `TIFF` if desired).
2. **Resolution & pixel dimension controls (`Services/ResolutionCalculator.cs`, `ViewModels/SettingsViewModel.cs`):**
   - Preset DPI pills (`72`, `150`, `300`, `600`) plus **Custom DPI** (`36..=1200`).
   - Editable pixel **Width × Height** fields driven from the selection's first (reference) page.
   - **Lock aspect ratio** toggle:
     - Locked: derives a uniform pixels-per-point scale factor from the edited side (`width / ref_pt_w` or `height / ref_pt_h`) so pages of different sizes scale proportionally.
     - Unlocked: stretches every selected page to exact `Width × Height` pixels.
   - **Reset to DPI** action once `Width` or `Height` is manually edited.
3. **Target file size limit (`Services/ImageEncoder.cs`):**
   - Optional size cap in `KB` or `MB`.
   - For JPEG: starts at default quality (`92`); if over limit, binary-searches quality in `[30, 91]`; if still over limit at quality `30`, downscales from the original raster in up to `3` rounds (down to `0.5×` per side) and re-searches quality.
   - For PNG: encodes with higher compression level; if still over limit, warns that PNG is lossless.
   - Reports pages that were downscaled or still exceeded the limit.
4. **File naming & non-overwriting output (`Services/FileNameGenerator.cs`):**
   - **Naming mode:** sanitized `<PdfName>_001.jpg` vs `Page_001.jpg`, zero-padded to `max(3, digits(page_count))` (preserving Unicode letters/combining marks, collapsing punctuation/spaces to `_`, guarding Windows reserved names).
   - **Create subfolder** toggle (`<out>/<Base>/`, advancing to `<Base>_2/`, `<Base>_3/`, … if non-empty; or `<Base>_2_001…` in flat mode so a run never overwrites existing files).
   - Remembered output folder with inline validation and live folder + filename previews.
5. **Pinnable side pane, progress & cancellation (`Views/ExtractPane.xaml`, `Views/SettingsPanel.xaml`, `Services/PdfExtractorService.cs`):**
   - Live settings validation, worker count selector (`Automatic` or `1..=N`), in-pane progress bar, and mid-run **Cancel** (checking a cancel flag between pages/workers).

## Technical Gaps & Design Decisions

- **Renderer size limits (`MAX_SIDE` / `MAX_PIXELS`):**
  - `crates/render/src/raster.rs` currently caps single-page renders at `MAX_SIDE = 8192.0` px and `MAX_PIXELS = 64.0e6` (~64 MP), whereas RaqmiPDF supports up to `20_000` px per side (with confirmation above `100 MP` and refusal above `180 MP`).
  - Choice: either mirror PdfCraft's `8192 px / 64 MP` cap in the custom module's validation, or render larger targets by assembling tiles via `RenderRequest::tile`.
- **Non-uniform stretch (`Lock aspect ratio` off):**
  - `RenderRequest` in `crates/render/src/raster.rs` takes a single uniform `scale: f32` (even though `shared_raster::RasterOptions` accepts `[scale_x, scale_y]` and `size`).
  - To keep `crates/render` untouched and keep changes isolated to the custom module, render at uniform scale covering `max(W, H)` and resize to `(W, H)` using `image::imageops::resize`.
- **PNG `pHYs` DPI metadata:**
  - `crates/engine/src/export.rs` intentionally omits `pHYs` from `encode_png` (only JPEG and TIFF write DPI metadata).
  - If RaqmiPDF's `DpiMetadataWriter` behavior is desired for PNG, the custom module can insert/update the `pHYs` chunk on the encoded PNG buffer without changing PdfCraft's `encode_png`.
- **Layering, automation & WASM compliance (`xtask/src/layers.rs`, `AGENTS.md`):**
  - Every UI feature should act through registered commands (`crates/engine/src/commands.rs`), use theme tokens and `tl!` English strings, and expose a matching headless tool in `crates/automation` (respecting `--automation-read-root` / `--automation-write-root`).
  - Native filesystem paths and `std::thread` pools must be `#[cfg(not(target_arch = "wasm32"))]`-gated (or routed through `Host::files()` in UI) so `cargo xtask wasm` continues to pass.

## Proposed Isolated Module Layout

Keep PdfCraft's built-in `export.image` dialog and `doc_export_images` untouched so upstream syncs stay clean, and isolate the custom tool behind dedicated files with minimal registration hooks:

- `crates/engine/src/<module>.rs` — options, page-range/resolution math, size-limit encoder, naming/collision planner, cancellable runner, plus command registration in `crates/engine/src/commands.rs`.
- `crates/automation/src/<module>.rs` — headless JSON-schema tool wired into `crates/automation/src/tools.rs` and `crates/automation/src/dispatch.rs`.
- `crates/ui-egui/src/tools/<module>_ui.rs` — custom dock/tool panel wired into `crates/ui-egui/src/state.rs`, `crates/ui-egui/src/panels/side_panels.rs`, and `crates/ui-egui/src/panels/tools.rs`.
