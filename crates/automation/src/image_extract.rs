use std::sync::atomic::AtomicBool;

use pdfcraft_engine::image_extract::{
    DEFAULT_DPI, DEFAULT_JPEG_QUALITY, ExtractFormat, ImageExtractOptions, MAX_DPI, MAX_IMAGE_SIDE, MAX_WORKERS, MIN_DPI, NamingMode,
    PixelDimensions, SizeLimit, SizeUnit, dimensions_from_dpi, extract_pages, plan_output_names, proportional_height, proportional_width,
    validate_options,
};

use super::error::{Result, ToolError, failed};
use super::json::{Args, one_based};
use super::{Automation, Value, json, paths};

impl Automation {
    /// Export selected PDF pages as raster images (`JPG`, `JPEG`, `PNG`, or `TIFF`) with optional
    /// resolution/pixel sizing, file-size limits, collision-free naming, and subfolder support.
    pub(crate) fn doc_export_page_images(&self, a: &Args) -> Result<Value> {
        let doc = self.doc_to_copy(a)?;
        let folder = self.resolve(a.str("folder")?, true)?;

        let source = doc.export_source();
        let doc_name = if doc.name.trim().is_empty() { doc.path.as_deref().unwrap_or("") } else { &doc.name };
        let (pages, options) = parse_extract_args(a, &source.sizes, doc_name)?;

        std::fs::create_dir_all(&folder).map_err(failed)?;
        let planned = plan_output_names(
            &pages,
            source.sizes.len(),
            &options,
            |dir_name| paths::child(&folder, dir_name).symlink_metadata().is_ok(),
            |file_name| paths::child(&folder, file_name).symlink_metadata().is_ok(),
        );

        let out_dir = match &planned.subfolder {
            Some(sub) => {
                let dir = paths::child(&folder, sub);
                std::fs::create_dir_all(&dir).map_err(failed)?;
                dir
            }
            None => folder.clone(),
        };

        let cancel = AtomicBool::new(false);
        let mut written_files = Vec::with_capacity(pages.len());
        let report = extract_pages(&source, &pages, &planned, &options, &cancel, |out| {
            let dest = paths::child(&out_dir, &out.file_name);
            paths::write_atomic(&dest, &out.bytes).map_err(|e| e.to_string())?;
            written_files.push(out.file_name);
            Ok(())
        })
        .map_err(|e| failed(e.to_string()))?;

        Ok(json!({
            "written": report.written_count,
            "folder": out_dir.display().to_string(),
            "subfolder": report.subfolder,
            "files": written_files,
            "downscaled_pages": report.downscaled_pages,
            "oversize_pages": report.oversize_pages,
            "lossless_size_note": report.lossless_size_note,
            "lower_dpi": report.lower_dpi,
        }))
    }
}

fn parse_extract_args(a: &Args, sizes: &[(f32, f32)], doc_name: &str) -> Result<(Vec<usize>, ImageExtractOptions)> {
    let page_count = sizes.len();
    let pages = match a.opt_ints("pages")? {
        Some(raw) => {
            let list = one_based(&raw)?;
            if list.is_empty() {
                return Err(ToolError::InvalidArgs("pages must list at least one page".into()));
            }
            if let Some(&bad) = list.iter().find(|&&p| p >= page_count) {
                return Err(ToolError::InvalidArgs(format!("page {} is out of range (the document has {page_count} pages)", bad + 1)));
            }
            list
        }
        None => {
            if page_count == 0 {
                return Err(ToolError::InvalidArgs("document has no pages".into()));
            }
            (0..page_count).collect()
        }
    };

    let format = match a.opt_str("format")? {
        Some(raw) => ExtractFormat::from_name(raw).ok_or_else(|| Args::wrong("format", "jpg, jpeg, png, or tiff"))?,
        None => ExtractFormat::Jpg,
    };

    let dpi = match a.opt_int("dpi")? {
        Some(v) => u32::try_from(v)
            .ok()
            .filter(|&d| (MIN_DPI..=MAX_DPI).contains(&d))
            .ok_or_else(|| ToolError::InvalidArgs(format!("dpi must be an integer between {MIN_DPI} and {MAX_DPI}")))?,
        None => DEFAULT_DPI,
    };

    let jpeg_quality = match a.opt_int("quality")? {
        Some(v) => u8::try_from(v)
            .ok()
            .filter(|&q| (1..=100).contains(&q))
            .ok_or_else(|| ToolError::InvalidArgs("quality must be an integer between 1 and 100".into()))?,
        None => DEFAULT_JPEG_QUALITY,
    };

    let lock_aspect_ratio = a.opt_bool("lock_aspect")?.unwrap_or(true);
    let req_w = parse_opt_dim(a, "width")?;
    let req_h = parse_opt_dim(a, "height")?;
    let ref_page = pages.first().copied().unwrap_or(0);
    let (ref_w, ref_h) = sizes.get(ref_page).copied().unwrap_or((612.0, 792.0));
    let custom_dimensions = match (req_w, req_h) {
        (None, None) => None,
        (Some(width), Some(height)) => Some(PixelDimensions { width, height }),
        (Some(width), None) => {
            let height = if lock_aspect_ratio {
                proportional_height(ref_w, ref_h, width).map_err(|e| ToolError::InvalidArgs(e.to_string()))?
            } else {
                dimensions_from_dpi(ref_w, ref_h, dpi).map_err(|e| ToolError::InvalidArgs(e.to_string()))?.height
            };
            Some(PixelDimensions { width, height })
        }
        (None, Some(height)) => {
            let width = if lock_aspect_ratio {
                proportional_width(ref_w, ref_h, height).map_err(|e| ToolError::InvalidArgs(e.to_string()))?
            } else {
                dimensions_from_dpi(ref_w, ref_h, dpi).map_err(|e| ToolError::InvalidArgs(e.to_string()))?.width
            };
            Some(PixelDimensions { width, height })
        }
    };

    let size_limit = match a.opt_int("size_limit_kb")? {
        Some(v) => {
            let kb =
                u32::try_from(v).ok().filter(|&k| k >= 1).ok_or_else(|| ToolError::InvalidArgs("size_limit_kb must be an integer >= 1".into()))?;
            Some(SizeLimit::new(kb, SizeUnit::Kb).map_err(|e| ToolError::InvalidArgs(e.to_string()))?)
        }
        None => None,
    };

    let naming = match a.opt_str("naming")? {
        Some("document") | None => NamingMode::DocumentName,
        Some("page") => NamingMode::PagePrefix,
        Some(_) => return Err(Args::wrong("naming", "document or page")),
    };

    let create_subfolder = a.opt_bool("subfolder")?.unwrap_or(true);
    let workers = match a.opt_int("workers")? {
        Some(v) => Some(
            usize::try_from(v)
                .ok()
                .filter(|&n| (1..=MAX_WORKERS).contains(&n))
                .ok_or_else(|| ToolError::InvalidArgs(format!("workers must be an integer between 1 and {MAX_WORKERS}")))?,
        ),
        None => None,
    };

    let options = ImageExtractOptions {
        format,
        dpi,
        jpeg_quality,
        custom_dimensions,
        reference_page: Some(ref_page),
        lock_aspect_ratio,
        size_limit,
        naming,
        document_name: doc_name.to_string(),
        create_subfolder,
        workers,
        png_embed_dpi: false,
    };
    validate_options(&options).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
    Ok((pages, options))
}

fn parse_opt_dim(a: &Args, key: &str) -> Result<Option<u32>> {
    match a.opt_int(key)? {
        Some(v) => {
            let px = u32::try_from(v)
                .ok()
                .filter(|&d| (1..=MAX_IMAGE_SIDE).contains(&d))
                .ok_or_else(|| ToolError::InvalidArgs(format!("{key} must be an integer between 1 and {MAX_IMAGE_SIDE}")))?;
            Ok(Some(px))
        }
        None => Ok(None),
    }
}
