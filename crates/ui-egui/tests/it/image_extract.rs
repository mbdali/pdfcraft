//! Left-panel Pages-to-images UI workflow tests in the real shell (`egui_kittest`).

use std::sync::Arc;

use crate::support::AppHarness as _;
use craft::host::ManualJobs;
use craft::theme::variant::Tone;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use pdfcraft_engine::Session;
use pdfcraft_engine::image_extract::ExtractFormat;
use pdfcraft_ui_egui::{LeftPanel, PdfCraftApp};
use tempfile::tempdir;

fn sample_pdf() -> Vec<u8> {
    let img = image::RgbImage::from_fn(200, 160, |x, y| image::Rgb([((x * 9 + y * 5) % 256) as u8, ((x * 3 ^ y * 13) % 256) as u8, 220]));
    let mut png = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
    Session::new().create_from_images(&[("a.png".into(), png.clone()), ("b.png".into(), png)]).unwrap().to_vec()
}

fn harness(pdf_name: &'static str, bytes: Vec<u8>) -> (Harness<'static, PdfCraftApp>, Arc<ManualJobs>) {
    let (app, jobs) = crate::control::app_with_manual_jobs();
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |cc| {
        crate::support::install_runtime(&cc.egui_ctx);
        let mut app = app;
        app.set_option(&egui::Context::default(), "language", "en").unwrap();
        app.open_bytes(&egui::Context::default(), pdf_name, None, bytes).unwrap();
        app
    });
    h.run_steps(4);
    (h, jobs)
}

#[test]
fn command_opens_left_panel_and_extracts_images_via_manual_jobs() {
    let dir = tempdir().unwrap();
    let (mut h, jobs) = harness("Sample.pdf", sample_pdf());
    assert!(h.execute("export.image_extract"));
    h.run_steps(2);
    assert_eq!(h.state().left, LeftPanel::Tool("image_extract"));

    // Controls are exposed cleanly in the left panel tree.
    assert!(h.query_by_label("DPI").is_some());
    assert!(h.query_by_label("Width").is_some());
    assert!(h.query_by_label("Height").is_some());
    assert!(h.query_by_label("Output folder").is_some());

    let doc_id = h.state().active_ids().unwrap().1;
    {
        let st = &mut h.state_mut().image_extract;
        st.format = ExtractFormat::Jpg;
        st.dpi = 150;
        st.create_subfolder = true;
        st.output_folder = dir.path().to_string_lossy().into_owned();
    }
    h.run_steps(1);
    h.state_mut().start_image_extract(doc_id, 0);
    h.run_steps(1);
    assert!(h.query_by_label("Cancel").is_some(), "in-pane progress & Cancel show while running");

    jobs.run_all();
    h.run_steps(3);
    assert!(h.state().image_extract.status.is_none());
    assert!(dir.path().join("Sample/Sample_001.jpg").exists());
    assert!(dir.path().join("Sample/Sample_002.jpg").exists());
    assert_eq!(h.state().image_extract.last_notice.as_ref().map(|(t, ..)| *t), Some(Tone::Good));
}

#[test]
fn cancel_aborts_pending_extraction_cleanly() {
    let dir = tempdir().unwrap();
    let (mut h, jobs) = harness("CancelTest.pdf", sample_pdf());
    assert!(h.execute("export.image_extract"));
    h.run_steps(2);

    let doc_id = h.state().active_ids().unwrap().1;
    h.state_mut().image_extract.output_folder = dir.path().to_string_lossy().into_owned();
    h.state_mut().start_image_extract(doc_id, 0);
    h.state_mut().cancel_image_extract();

    jobs.run_all();
    h.run_steps(3);
    assert!(h.state().image_extract.status.is_none());
    assert_eq!(h.state().image_extract.last_notice.as_ref().map(|(t, ..)| *t), Some(Tone::Warn));
    assert!(!dir.path().join("CancelTest/CancelTest_001.jpg").exists());
}
