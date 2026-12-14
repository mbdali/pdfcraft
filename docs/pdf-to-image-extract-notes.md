# Custom PDF-to-Image Extraction Module Notes

Feasibility assessment for bringing the PDF-to-image extraction workflow and options from **RaqmiPDF** (`mbdali/RaqmiPDF-src`) into this fork as an isolated custom module in PdfCraft.

## Verdict

**Possible without adding new third-party dependencies.**

Per [AGENTS.md](../AGENTS.md), PdfCraft is Rust-only with `unsafe_code = "forbid"`. RaqmiPDF's `.NET` 11 WPF / `PDFtoImage` (PDFium) / `SkiaSharp` code cannot be dropped in directly; instead, the extraction options, validation, naming, size-limit search, and side-pane UX are re-implemented in Rust using PdfCraft's existing crates (`pdfcraft-render`, `craft-image-codecs`, `image`, `egui` / `craft-ui`).

## What PdfCraft Already Provides

PdfCraft already ships a baseline page-to-image export (`export.image` in the UI, `doc_export_images` in automation) and the low-level primitives the custom module needs:

- **Pure-Rust page rendering:** `pdfcraft_render::PageRenderer` (vendored `hayro` backend, with tile support via `RenderRequest::tile` in `crates/render/src/raster.rs`), reading from `Document::export_source()` (`doc.display` and `doc.config` without `system_fonts`, so unsaved edits are included and installed CJK system fonts never enter exports).
- **In-process multi-threaded rendering:** `Exporter::images_on` in `crates/engine/src/export.rs` already renders and encodes pages concurrently using `std::thread::scope` with memory-bounded worker count calculation (and `1` worker on `wasm32`). PdfCraft does not need RaqmiPDF's separate `PDFtoImage.Parallel` worker processes.
- **Image codecs, resizing, page ranges & filename helpers:** `craft_image_codecs` (PNG, JPEG with quality `1..=100`, TIFF), `image::imageops::resize`, `pdfcraft_print::select_pages`, and `craft_docpath::names::safe_file_stem` are already dependencies of `pdfcraft-engine` (`crates/engine/Cargo.toml`, used in `crates/engine/src/signature_scan.rs` and `crates/engine/src/session/files.rs`).
- **Background jobs & cancellation:** `ExportJobs` (`JobQueue`) and `JobCount` (`crates/ui-egui/src/workflows/job_count.rs`, which already holds a `Cancel` token).

Built-in `export.image` (`crates/ui-egui/src/workflows/export_ui.rs`) and `doc_export_images` (`crates/automation/src/documents.rs`) currently expose only:
- Fixed UI DPI presets (`72`, `96`, `150`, `300`, `600`; automation accepts `18..=1200`),
- Formats `png`, `jpeg` (quality slider `10..=100`), and `tiff`,
- Acrobat-style page range,
- A modal parameter dialog + post-OK folder picker,
- `<stem>_page_<n>.<ext>` output naming, non-cancellable progress notice (`Exporter::images_on` owns a private `AtomicBool` and `ProgressKey::Export` in `crates/ui-egui/src/notices.rs` ignores Cancel).

## RaqmiPDF Options to Port into the Custom Module

From RaqmiPDF (`src/RaqmiPDF/`):

1. **Format & extension distinction (`Models/ImageFormat.cs`):**
   - `JPG` (`.jpg`), `JPEG` (`.jpeg`), and `PNG` (`.png`) (optionally keeping `TIFF` if desired), separating encoder choice from output extension.
2. **Resolution & pixel dimension controls (`Services/ResolutionCalculator.cs`, `ViewModels/SettingsViewModel.cs`):**
   - Preset DPI pills (`72`, `150`, `300`, `600`) plus **Custom DPI** (`36..=1200`).
   - Editable pixel **Width × Height** fields driven from the selection's first (reference) page (recomputing or keeping proportions cleanly when page selection changes, and noting `device_pixels` rounding + renderer limit clamping).
   - **Lock aspect ratio** toggle:
     - Locked: derives a uniform pixels-per-point scale factor from the edited side (`width / ref_pt_w` or `height / ref_pt_h`) so pages of different sizes scale proportionally.
     - Unlocked: stretches every selected page to exact `Width × Height` pixels; decide whether X/Y DPI metadata records `(dx, dy)` per page or falls back to the reference DPI.
   - **Reset to DPI** action once `Width` or `Height` is manually edited.
3. **Target file size limit (`Services/ImageEncoder.cs`):**
   - Optional size cap in `KB` or `MB` (and decide whether manual JPEG quality is editable alongside `92` default vs PdfCraft's `85`).
   - For JPEG: composite premultiplied RGBA `over_white` once per resolution, start at default quality (`92`); if over limit, probe quality `30` first—if `30` still exceeds the limit, downscale from the original raster in up to `3` rounds (down to `0.5×` per side) and re-check, otherwise binary-search quality in `[30, 91]`.
   - For PNG: encode with higher compression if `craft_image_codecs::PngCompression` supports it (built-in `export.rs` uses `PngCompression::Fast`); if still over limit, warn that PNG is lossless (keep lossless PNG un-downscaled unless configured otherwise).
   - Report structured lists for pages that were downscaled, hit renderer DPI caps, or still exceeded the size limit (`downscaled_pages`, `oversize_pages`, `lower_dpi`) in both UI notices and automation JSON.
4. **File naming & non-overwriting output (`Services/FileNameGenerator.cs`):**
   - **Naming mode:** sanitized `<PdfName>_001.jpg` vs `Page_001.jpg`, zero-padded to `max(3, digits(page_count))` (reusing/wrapping `craft_docpath::names::safe_file_stem` for Windows reserved names, preserving Unicode letters/combining marks, collapsing punctuation/spaces to `_`).
   - **Create subfolder** toggle (`<out>/<Base>/`, advancing to `<Base>_2/`, `<Base>_3/`, … if non-empty; or `<Base>_2_001…` in flat mode so a run never overwrites existing files). Check collisions with `symlink_metadata` (like `crates/automation/src/paths.rs::unused`) so dangling symlinks count as occupied, and pre-allocate names upfront before worker threads write.
   - Remembered output folder with accessible inline text+icon validation (never color-only) and live folder + filename previews on desktop.
   - **WASM behavior (`browser_saves()`):** hide/disable native folder picker, subfolder creation, and on-disk collision checks on `wasm32`, writing flat downloads through `Host::files()`.
5. **Left Tools Panel (`PanelId::Tools`), progress & cancellation (`Views/ExtractPane.xaml`, `Views/SettingsPanel.xaml`, `Services/PdfExtractorService.cs`):**
   - Hosts inside the shared left Tools dock (`PanelId::Tools`, `TOOLS_WIDTH = 272.0` pt default) rather than a `RightPanel` rail tab—either as a dedicated `LeftPanel` sub-panel variant (like `LeftPanel::CalculationOrder`, opened from **Export a PDF** / **File ▸ Export** with a Back arrow in `panels/side_panels.rs` returning to `LeftPanel::Tool("export")` in Convert mode or `LeftPanel::AllTools`), or as a `LeftPanel::Tool("<id>")` group in `catalog::TOOL_GROUPS`.
   - Design for the narrow `272` pt width (stack Width × Height controls cleanly, keep a scrollable body, and use `tools::has_footer` / `tools::footer` if pinning the primary Extract / Cancel / progress controls), handle no-document state (`app.active_ids() == None`) with a muted prompt, and note `PanelId::Tools` hides automatically in `Mode::Read` and expanded All tools (`all_tools_full`).
   - Live settings validation, worker count selector (`Automatic` or `1..=N`, forced to `1` / hidden on `wasm32`), in-pane progress bar, and mid-run **Cancel** using a dedicated queue/token checked between pages, tiles, and quality-search steps (keep state separate from `app.export_status` and non-cancellable `ProgressKey::Export`).
   - On `wasm32`, avoid running the whole multi-page export inside a single `JobQueue::run_inline(1)` step (which blocks the UI thread until all pages finish); instead advance one page per pass with `ctx.request_repaint()` so progress and Cancel stay responsive.

## Technical Gaps & Design Decisions

- **Permissions & display source (`Needs::Copying`, `export_source()`):**
  - Gate extraction identically to `export.image` / `doc_export_images`: `Needs::Copying` in `crates/engine/src/commands.rs`, `self.may_copy(id)` in UI, and `self.doc_to_copy(a)?` in automation. Always render from `Document::export_source()` (never raw `doc.bytes` and never `RenderConfig::on_screen()` / `system_fonts: true`).
- **Renderer size limits (`MAX_SIDE` / `MAX_PIXELS`) & memory budget:**
  - `crates/render/src/raster.rs` currently caps whole-page renders at `MAX_SIDE = 8192.0` px and `MAX_PIXELS = 64.0e6` (~64 MP), whereas RaqmiPDF supports up to `20_000` px per side (with confirmation above `100 MP` and refusal above `180 MP`).
  - `RenderRequest::tile` clamps tiles to `1..=4096` px and `scale` to `0.01..=400.0`, and re-interprets the page per tile; meanwhile a 180 MP RGBA raster takes ~720 MB before RGB copy, `resize`, and `BTreeMap` reorder buffers. Recommend capping at `8192 px / 64 MP` initially, or forcing `workers = 1` and a memory budget when tiling above `64 MP` (and enforcing `64 MP` max on `wasm32`).
- **Non-uniform stretch (`Lock aspect ratio` off):**
  - `RenderRequest` in `crates/render/src/raster.rs` takes a single uniform `scale: f32` (even though `shared_raster::RasterOptions` accepts `[scale_x, scale_y]` and `size`).
  - To keep `crates/render` untouched, compute `scale = (target_w as f32 / page_pt_w).max(target_h as f32 / page_pt_h)` (clamped by `effective_scale` when single-pass) so neither axis upscales before resizing; composite `over_white` to RGB when opaque, then resize to `(target_w, target_h)` using `image::imageops::resize`.
- **PNG `pHYs` DPI metadata:**
  - `crates/engine/src/export.rs` and `crates/engine/src/tests.rs` deliberately omit `pHYs` from `encode_png` because integer pixels-per-metre rounding reads `72 dpi` back as `72.009`, shrinking pages re-created from PNGs (`doc_create from images`) by ~0.01%.
  - Keep `pHYs` omitted by default (or make it opt-in); if reusable PNG metadata or compression options are added, check `AGENTS.md` Rule 9 on extending `craft-image-codecs` vs keeping an isolated helper.
- **Confinement, `Host::files()`, WASM & lint compliance (`AGENTS.md`, `xtask`):**
  - `craft::host::Files` (`ConfinedFiles` in `crates/ui-egui/src/confined_files.rs`) only exposes `pick`, `read`, `write`, `exists`, `last_folder`, `save`, `can_pick`, and `browser_saves`—no directory listing or emptiness checks. Keep disk probing out of `crates/engine` core encoding/planning, check native UI folder probes against `agent_scope` (or extend `Files`), and gate native directory/thread code behind `#[cfg(not(target_arch = "wasm32"))]`.
  - In automation: name the directory parameter `"folder"` (or `"out_dir"`) so `crates/automation/tests/it/hostile_args.rs::no_tool_escapes_the_root` tests it; call `self.resolve(..., true)` before any `std::fs` touch (`crates/automation/src/file_access.rs::tools_do_not_touch_the_file_system_without_resolving_the_path`), sanitize child folder/file names via `child`, and use `write_atomic`; set `read_only = false` and omit from `idempotentHint` in `crates/automation/src/mcp.rs` since non-overwriting collision suffixes change output paths on repeat calls.
  - Meet workspace invariants: `unsafe_code = "forbid"`, deny `unwrap`/`expect`/`panic!` in engine/automation, pass parameters in typed option structs (`clippy::too_many_arguments` and `cognitive_complexity` are denied), use theme tokens + `tl!` strings + accessible focus/labels (`standards/accessibility.md`), and keep a clean-room behavior spec without importing external wording/assets (`AGENTS.md` Rule 23).

## Proposed Isolated Module Layout

Keep PdfCraft's built-in `export.image` dialog and `doc_export_images` untouched so upstream syncs stay clean, and isolate the custom tool behind dedicated files with minimal registration hooks:

- `crates/engine/src/<module>.rs` — options, page-range (`select_pages`) and resolution math, size-limit encoder, pure filename/collision planner, cancellable runner over `ExportSource`, re-exported in `crates/engine/src/lib.rs` with `Needs::Copying` command registration in `crates/engine/src/commands.rs` (and entry in `crates/engine/src/catalog.rs`).
- `crates/automation/src/<module>.rs` — headless JSON-schema tool (`folder` arg, `doc_to_copy`, `self.resolve` + `write_atomic`), wired into `crates/automation/src/tools.rs`, `crates/automation/src/dispatch.rs`, `crates/automation/tests/it/automation_roots.rs`, and `crates/automation/tests/it/hostile_args.rs` checks.
- `crates/ui-egui/src/workflows/<module>_ui.rs` — Left-panel workflow UI (`LeftPanel` state in `crates/ui-egui/src/state.rs`; `PdfCraftApp` draft/queue/job status fields in `crates/ui-egui/src/lib.rs`; init + `poll_*` in `crates/ui-egui/src/app.rs`; command routing in `crates/ui-egui/src/commands.rs`, `crates/ui-egui/src/commands/catalog.rs`, and `crates/ui-egui/src/menus.rs`; header/back arrow & body/footer hooks in `crates/ui-egui/src/panels/side_panels.rs` and `crates/ui-egui/src/panels/tools.rs`).
