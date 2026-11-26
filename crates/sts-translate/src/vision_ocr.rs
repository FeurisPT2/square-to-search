//! Multimodal Vision AI OCR + translation prompt builder and structured JSON response parser.

use serde::{Deserialize, Serialize};
use sts_core::geometry::PhysicalRect;
use sts_core::types::{ReadingDirection, TextBlock};

use crate::{TranslateError, summarize_body};

/// Normalized text block + translation pair returned by a Vision AI OCR pass.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VisionOcrBlock {
    /// Normalized `[x, y, width, height]` coordinates in `0.0..=1.0`.
    pub bbox_norm: [f32; 4],
    /// Source text transcribed from the image region.
    #[serde(default)]
    pub original_text: String,
    /// Translated text in the target language.
    pub translated_text: String,
    /// Whether the source text is laid out vertically (e.g., manga columns).
    #[serde(default)]
    pub is_vertical: bool,
}

#[derive(Debug, Deserialize)]
struct RawVisionOcrBlock {
    #[serde(default, alias = "bbox")]
    bbox_norm: Option<[f32; 4]>,
    x: Option<f32>,
    y: Option<f32>,
    #[serde(default, alias = "width")]
    w: Option<f32>,
    #[serde(default, alias = "height")]
    h: Option<f32>,
    #[serde(default, alias = "original", alias = "text", alias = "source_text")]
    original_text: String,
    #[serde(default, alias = "translation", alias = "target_text")]
    translated_text: String,
    #[serde(default)]
    is_vertical: bool,
}

impl RawVisionOcrBlock {
    fn bbox_norm(&self) -> Option<[f32; 4]> {
        if let Some(bbox) = self.bbox_norm {
            Some(bbox)
        } else if let (Some(x), Some(y), Some(w), Some(h)) = (self.x, self.y, self.w, self.h) {
            Some([x, y, w, h])
        } else {
            None
        }
    }
}

/// Builds the structured multimodal prompt instructing a Vision AI model to detect, transcribe,
/// and translate comic text blocks in a single pass.
#[must_use]
pub fn build_vision_ocr_prompt(
    source_lang: &str,
    target_lang: &str,
    direction: ReadingDirection,
) -> String {
    let trimmed_source = source_lang.trim();
    let source_desc = if trimmed_source.is_empty() || trimmed_source.eq_ignore_ascii_case("auto") {
        "the detected source language".to_owned()
    } else {
        format!("`{trimmed_source}`")
    };

    let trimmed_target = target_lang.trim();
    let target = if trimmed_target.is_empty() {
        "en"
    } else {
        trimmed_target
    };

    let order_desc = match direction {
        ReadingDirection::RightToLeft => "right-to-left (manga reading order)",
        ReadingDirection::LeftToRight => "left-to-right (manhwa / western comic reading order)",
        ReadingDirection::Auto => "natural comic reading order inferred from the layout",
    };

    format!(
        "Detect all visible comic speech bubbles, narration boxes, captions, and sound effects \
         in this image. Transcribe the text from {source_desc} and translate each block into \
         `{target}`, sorted in {order_desc}.\n\
         Return ONLY a valid JSON array (no commentary) where each object contains:\n\
         - \"bbox_norm\": [x, y, width, height] as normalized floats in [0.0, 1.0] relative to image size\n\
         - \"original_text\": exact source text\n\
         - \"translated_text\": natural translation in `{target}`\n\
         - \"is_vertical\": boolean (true for vertical text columns, false otherwise)\n\
         If no text is visible, return []."
    )
}

/// Parses a Vision AI OCR response (including optional markdown ```` ```json ```` fences or
/// surrounding prose) into `(TextBlock, translated_text)` pairs scaled to `frame_w x frame_h`.
///
/// Out-of-bounds normalized coordinates are clamped to `[0.0, 1.0]`, and blocks with empty
/// translations or zero-area bounding boxes are skipped.
pub fn parse_vision_ocr_response(
    raw: &str,
    frame_w: u32,
    frame_h: u32,
) -> Result<Vec<(TextBlock, String)>, TranslateError> {
    let blocks = extract_and_parse_blocks(raw)?;
    let fw = f64::from(frame_w);
    let fh = f64::from(frame_h);

    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        let translated = block.translated_text.trim();
        if translated.is_empty() {
            continue;
        }
        let Some([x, y, w, h]) = block.bbox_norm() else {
            continue;
        };
        if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() {
            continue;
        }
        if w <= 0.0 || h <= 0.0 {
            continue;
        }

        let x0_norm = f64::from(x).clamp(0.0, 1.0);
        let y0_norm = f64::from(y).clamp(0.0, 1.0);
        let x1_norm = (f64::from(x) + f64::from(w)).clamp(0.0, 1.0);
        let y1_norm = (f64::from(y) + f64::from(h)).clamp(0.0, 1.0);

        let px0 = (x0_norm * fw).round().clamp(0.0, fw) as u32;
        let py0 = (y0_norm * fh).round().clamp(0.0, fh) as u32;
        let px1 = (x1_norm * fw).round().clamp(0.0, fw) as u32;
        let py1 = (y1_norm * fh).round().clamp(0.0, fh) as u32;

        let bbox = PhysicalRect {
            x: px0,
            y: py0,
            width: px1.saturating_sub(px0),
            height: py1.saturating_sub(py0),
        };
        if bbox.is_empty() {
            continue;
        }

        let text_block = TextBlock {
            bbox,
            lines: vec![bbox],
            text: block.original_text.trim().to_owned(),
            is_vertical: block.is_vertical,
        };
        out.push((text_block, translated.to_owned()));
    }

    Ok(out)
}

fn extract_and_parse_blocks(raw: &str) -> Result<Vec<RawVisionOcrBlock>, TranslateError> {
    if raw.trim().is_empty() {
        return Err(TranslateError::InvalidResponse(
            "Vision AI OCR response was empty".to_owned(),
        ));
    }

    for fenced in iter_fenced_blocks(raw) {
        if let Some(blocks) = try_parse_json_array(fenced) {
            return Ok(blocks);
        }
    }

    if let Some(blocks) = try_parse_json_array(raw) {
        return Ok(blocks);
    }

    Err(TranslateError::InvalidResponse(format!(
        "Vision AI OCR response did not contain a valid JSON block array: {}",
        summarize_body(raw)
    )))
}

fn iter_fenced_blocks(raw: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut search_from = 0;

    while let Some(rel_open) = raw[search_from..].find("```") {
        let open_idx = search_from + rel_open + 3;
        let after_lang = match raw[open_idx..].find('\n') {
            Some(nl) => open_idx + nl + 1,
            None => break,
        };
        let Some(rel_close) = raw[after_lang..].find("```") else {
            break;
        };
        let close_idx = after_lang + rel_close;
        blocks.push(&raw[after_lang..close_idx]);
        search_from = close_idx + 3;
    }

    blocks
}

fn try_parse_json_array(candidate: &str) -> Option<Vec<RawVisionOcrBlock>> {
    let trimmed = candidate.trim();
    if trimmed.starts_with('[')
        && let Ok(blocks) = serde_json::from_str::<Vec<RawVisionOcrBlock>>(trimmed)
    {
        return Some(blocks);
    }

    for (start, _) in candidate.match_indices('[') {
        if let Some(end) = find_balanced_json_array_end(&candidate[start..]) {
            let slice = &candidate[start..start + end];
            if let Ok(blocks) = serde_json::from_str::<Vec<RawVisionOcrBlock>>(slice) {
                return Some(blocks);
            }
        }
    }

    None
}

fn find_balanced_json_array_end(slice: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, ch) in slice.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }

        match ch {
            '"' => in_string = true,
            '[' => depth += 1,
            ']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(idx + ch.len_utf8());
                }
            }
            _ => {}
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use sts_core::geometry::PhysicalRect;
    use sts_core::types::{ReadingDirection, TextBlock};

    use super::*;

    #[test]
    fn parses_clean_and_markdown_fenced_json_and_clamps_oob_boxes() {
        let prompt = build_vision_ocr_prompt("ja", "vi", ReadingDirection::RightToLeft);
        assert!(prompt.contains("vi"));
        assert!(prompt.contains("right-to-left"));

        // 1) Clean JSON array using canonical VisionOcrBlock fields.
        let clean = r#"[
            {
                "bbox_norm": [0.1, 0.2, 0.3, 0.4],
                "original_text": "こんにちは",
                "translated_text": "Xin chào",
                "is_vertical": true
            }
        ]"#;
        let parsed_clean = match parse_vision_ocr_response(clean, 1000, 500) {
            Ok(v) => v,
            Err(err) => panic!("clean JSON should parse: {err}"),
        };
        assert_eq!(parsed_clean.len(), 1);
        assert_eq!(
            parsed_clean[0],
            (
                TextBlock {
                    bbox: PhysicalRect {
                        x: 100,
                        y: 100,
                        width: 300,
                        height: 200,
                    },
                    lines: vec![PhysicalRect {
                        x: 100,
                        y: 100,
                        width: 300,
                        height: 200,
                    }],
                    text: "こんにちは".to_owned(),
                    is_vertical: true,
                },
                "Xin chào".to_owned(),
            )
        );

        // 2) Markdown ```json fenced payload with preamble chatter, OOB coords, empty translation, and zero-area box.
        let fenced = concat!(
            "Sure! Here are the detected blocks [note: 3 entries]:\n",
            "```json\n",
            "[\n",
            "  {\"x\": -0.05, \"y\": 0.10, \"w\": 1.2, \"h\": 0.25, \"original_text\": \"見つけた\", \"translated_text\": \"Tìm thấy [rồi]!\", \"is_vertical\": false},\n",
            "  {\"bbox_norm\": [0.2, 0.2, 0.0, 0.1], \"original_text\": \"empty\", \"translated_text\": \"không diện tích\"},\n",
            "  {\"bbox_norm\": [0.2, 0.2, 0.3, 0.1], \"original_text\": \"blank\", \"translated_text\": \"   \"}\n",
            "]\n",
            "```\n",
            "Done [1].\n"
        );
        let parsed_fenced = match parse_vision_ocr_response(fenced, 1000, 1000) {
            Ok(v) => v,
            Err(err) => panic!("fenced JSON with OOB boxes should parse: {err}"),
        };
        assert_eq!(parsed_fenced.len(), 1);
        assert_eq!(
            parsed_fenced[0].0.bbox,
            PhysicalRect {
                x: 0,
                y: 100,
                width: 1000,
                height: 250,
            }
        );
        assert_eq!(parsed_fenced[0].1, "Tìm thấy [rồi]!");

        // 3) Empty JSON array means no text detected -> Ok(vec![]).
        let empty = match parse_vision_ocr_response("```json\n[]\n```", 1000, 1000) {
            Ok(v) => v,
            Err(err) => panic!("empty array should succeed: {err}"),
        };
        assert!(empty.is_empty());
    }

    #[test]
    fn rejects_unparseable_payload_without_panic() {
        for bad in [
            "",
            "I could not read the image.",
            "```json\n{not_an_array: true}\n```",
            "[{\"bbox_norm\": [0.1, 0.2",
        ] {
            let res = parse_vision_ocr_response(bad, 1280, 720);
            assert!(
                matches!(res, Err(TranslateError::InvalidResponse(_))),
                "expected InvalidResponse for `{bad}`, got {res:?}"
            );
        }
    }
}
