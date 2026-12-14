//! End-to-end checks for `doc_export_page_images`: naming & collision avoidance, DPI and stretch
//! pixel dimensions, default omission of PNG `pHYs`, file-size limits, and copying permissions.

use std::path::Path;

use craft_image_codecs::{ChannelLayout, EncodeOptions, Format, Image, decode, encode};
use pdfcraft_automation::{Automation, Content, ToolError};
use pdfcraft_engine::Session;
use serde_json::{Value, json};
use tempfile::tempdir;

fn ok(a: &mut Automation, tool: &str, args: Value) -> Value {
    match a.call(tool, &args) {
        Ok(mut parts) => match parts.remove(0) {
            Content::Json(v) => v,
            other => panic!("{tool}: expected JSON, got {other:?}"),
        },
        Err(e) => panic!("{tool} {args}: {e}"),
    }
}

fn textured_pdf(page_count: usize) -> Vec<u8> {
    let (w, h) = (320_u32, 240_u32);
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        for x in 0..w {
            rgb.push(((x * 13 + y * 7) % 256) as u8);
            rgb.push(((x * 5 ^ y * 11) % 256) as u8);
            rgb.push(((x * 17 + y * 3) % 256) as u8);
        }
    }
    let img = Image::from_u8(w, h, ChannelLayout::Rgb, rgb).unwrap();
    let png = encode(&img, Format::Png, &EncodeOptions::default()).unwrap();
    let inputs: Vec<(String, Vec<u8>)> = (0..page_count).map(|i| (format!("page_{i}.png"), png.clone())).collect();
    Session::new().create_from_images(&inputs).unwrap().to_vec()
}

fn write_and_open(a: &mut Automation, dir: &Path, name: &str, bytes: &[u8]) -> i64 {
    let pdf_path = dir.join(name);
    std::fs::write(&pdf_path, bytes).unwrap();
    let opened = ok(a, "doc_open", json!({ "path": pdf_path.to_string_lossy() }));
    opened["doc"].as_i64().unwrap()
}

#[test]
fn doc_export_page_images_avoids_overwriting_and_respects_format_options() {
    let dir = tempdir().unwrap();
    let pdf_bytes = textured_pdf(2);
    let mut a = Automation::new();
    let doc = write_and_open(&mut a, dir.path(), "Quarterly Report.pdf", &pdf_bytes);

    let out_root = dir.path().join("exports");

    // 1. Subfolder mode creates `Quarterly_Report` first, then `Quarterly_Report_2` on repeat.
    let first = ok(&mut a, "doc_export_page_images", json!({ "doc": doc, "folder": out_root.to_string_lossy(), "dpi": 150, "format": "jpg" }));
    assert_eq!(first["written"], 2);
    assert_eq!(first["subfolder"], "Quarterly_Report");
    assert_eq!(first["files"], json!(["Quarterly_Report_001.jpg", "Quarterly_Report_002.jpg"]));

    let second = ok(&mut a, "doc_export_page_images", json!({ "doc": doc, "folder": out_root.to_string_lossy(), "dpi": 150, "format": "jpg" }));
    assert_eq!(second["subfolder"], "Quarterly_Report_2");
    assert!(out_root.join("Quarterly_Report/Quarterly_Report_001.jpg").exists());
    assert!(out_root.join("Quarterly_Report_2/Quarterly_Report_001.jpg").exists());

    // 2. Flat Page_### PNG keeps pHYs absent by default and avoids overwriting flat collisions.
    let flat1 = ok(
        &mut a,
        "doc_export_page_images",
        json!({ "doc": doc, "folder": out_root.to_string_lossy(), "format": "png", "naming": "page", "subfolder": false }),
    );
    assert_eq!(flat1["subfolder"], Value::Null);
    assert_eq!(flat1["files"], json!(["Page_001.png", "Page_002.png"]));
    let png_bytes = std::fs::read(out_root.join("Page_001.png")).unwrap();
    let decoded_png = decode(&png_bytes).unwrap();
    assert_eq!(decoded_png.meta.dpi, None, "PNG pHYs metadata must stay off by default");

    let flat2 = ok(
        &mut a,
        "doc_export_page_images",
        json!({ "doc": doc, "folder": out_root.to_string_lossy(), "format": "png", "naming": "page", "subfolder": false }),
    );
    assert_eq!(flat2["files"], json!(["Page_2_001.png", "Page_2_002.png"]));

    // 3. Unlocked stretch writes exact target pixel dimensions and per-axis DPI in TIFF.
    let stretch = ok(
        &mut a,
        "doc_export_page_images",
        json!({
            "doc": doc,
            "folder": out_root.to_string_lossy(),
            "pages": [2],
            "format": "tiff",
            "width": 500,
            "height": 200,
            "lock_aspect": false,
            "subfolder": false,
        }),
    );
    assert_eq!(stretch["files"], json!(["Quarterly_Report_002.tif"]));
    let tif_bytes = std::fs::read(out_root.join("Quarterly_Report_002.tif")).unwrap();
    let decoded_tif = decode(&tif_bytes).unwrap();
    assert_eq!((decoded_tif.width(), decoded_tif.height()), (500, 200));
    let (dx, dy) = decoded_tif.meta.dpi.expect("TIFF records stretched per-axis DPI");
    assert!(dx > dy, "horizontal DPI {dx} should exceed vertical DPI {dy} on landscape stretch");
}

#[test]
fn doc_export_page_images_enforces_size_limit_and_copy_permissions() {
    let dir = tempdir().unwrap();
    let pdf_bytes = textured_pdf(1);
    let mut a = Automation::new();
    let doc = write_and_open(&mut a, dir.path(), "HighRes.pdf", &pdf_bytes);

    let full_dir = dir.path().join("uncapped");
    let full = ok(
        &mut a,
        "doc_export_page_images",
        json!({ "doc": doc, "folder": full_dir.to_string_lossy(), "dpi": 300, "quality": 95, "subfolder": false }),
    );
    let full_name = full["files"][0].as_str().unwrap();
    let full_len = std::fs::metadata(full_dir.join(full_name)).unwrap().len();

    let limit_kb = ((full_len / 2) / 1024).max(4) as u64;
    let capped_dir = dir.path().join("capped");
    let capped = ok(
        &mut a,
        "doc_export_page_images",
        json!({
            "doc": doc,
            "folder": capped_dir.to_string_lossy(),
            "dpi": 300,
            "quality": 95,
            "size_limit_kb": limit_kb,
            "subfolder": false
        }),
    );
    let capped_name = capped["files"][0].as_str().unwrap();
    let capped_len = std::fs::metadata(capped_dir.join(capped_name)).unwrap().len();
    assert!(capped_len <= limit_kb * 1024, "expected capped file {capped_len} <= {} bytes", limit_kb * 1024);

    // Protect document against copying, save & reopen cleanly without owner permissions, then refuse export.
    let protected_path = dir.path().join("Protected.pdf");
    ok(&mut a, "doc_protect", json!({ "doc": doc, "permissions_password": "secret", "copy": false }));
    ok(&mut a, "doc_save", json!({ "doc": doc, "path": protected_path.to_string_lossy() }));
    let reopened = ok(&mut a, "doc_open", json!({ "path": protected_path.to_string_lossy() }))["doc"].as_i64().unwrap();
    let err = a.call("doc_export_page_images", &json!({ "doc": reopened, "folder": dir.path().join("denied").to_string_lossy() })).unwrap_err();
    assert!(matches!(err, ToolError::Failed(ref msg) if msg.contains("copying")), "expected copying refusal, got {err}");
}
