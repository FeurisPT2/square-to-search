//! Diagnostic `#[ignore]` integration test exercising real local PP-OCRv5 inference
//! against installed user models (`Auto`/DirectML vs `Cpu`).

use std::path::PathBuf;
use std::time::Instant;

use sts_core::types::{CaptureFrame, ExecutionDevice, OcrLanguagePack, OcrModelTier};
use sts_ocr::engine::{OarOcrEngine, OcrEngine};
use sts_ocr::manifest::ModelStore;

#[tokio::test]
#[ignore = "requires locally installed PP-OCRv5 models and STS_SMOKE_IMAGE screenshot path"]
async fn live_pp_ocrv5_directml_and_cpu_diagnostic() -> Result<(), Box<dyn std::error::Error>> {
    let models_dir = ModelStore::default_os_dir()?;
    let store = ModelStore::new(models_dir.clone());
    if !store.is_installed(OcrLanguagePack::CjkEn, OcrModelTier::Mobile) {
        println!(
            "skipping live OCR diagnostic: CjkEn Mobile pack not installed in {}",
            models_dir.display()
        );
        return Ok(());
    }

    let Ok(raw_path) = std::env::var("STS_SMOKE_IMAGE") else {
        println!("skipping live OCR diagnostic: STS_SMOKE_IMAGE is not set");
        return Ok(());
    };
    let screenshot_path = PathBuf::from(raw_path);
    if !screenshot_path.exists() {
        println!(
            "skipping live OCR diagnostic: screenshot not found at {}",
            screenshot_path.display()
        );
        return Ok(());
    }

    let img = image::open(screenshot_path)?.to_rgba8();
    let img_w = img.width();
    let img_h = img.height();
    let crop_x = 900.min(img_w.saturating_sub(1));
    let crop_y = 300.min(img_h.saturating_sub(1));
    let crop_w = 1000.min(img_w.saturating_sub(crop_x)).max(1);
    let crop_h = 800.min(img_h.saturating_sub(crop_y)).max(1);
    let cropped = image::imageops::crop_imm(&img, crop_x, crop_y, crop_w, crop_h).to_image();

    let frame = CaptureFrame {
        width: cropped.width(),
        height: cropped.height(),
        scale_factor: 1.5,
        rgba: cropped.into_raw(),
    };

    for device in [ExecutionDevice::Auto, ExecutionDevice::Cpu] {
        let engine = OarOcrEngine::new(store.clone(), device);
        let t0 = Instant::now();
        let lines = engine
            .recognize(&frame, OcrLanguagePack::CjkEn, OcrModelTier::Mobile)
            .await?;
        let elapsed_ms = t0.elapsed().as_millis();
        println!("[{device:?}] elapsed={elapsed_ms}ms, lines={}", lines.len());
        for (idx, line) in lines.iter().enumerate() {
            println!(
                "  #{idx}: bbox=({}, {}, {}x{}) conf={:.3} vert={} text={:?}",
                line.bbox.x,
                line.bbox.y,
                line.bbox.width,
                line.bbox.height,
                line.confidence,
                line.is_vertical,
                line.text
            );
        }
    }

    Ok(())
}
