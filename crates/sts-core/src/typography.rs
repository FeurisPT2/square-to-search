//! Auto font matching and bimodal fill/stroke separation for Live Translate overlays.

use std::collections::VecDeque;

use crate::backdrop::ExtractedMasks;
use crate::geometry::PhysicalRect;
use crate::types::{CaptureFrame, FontStyleClass};

/// Maximum number of 4-connected erosion passes used to score interior pixel depth (`1..=4`).
const EROSION_PASSES: u8 = 4;

/// Fraction of peak background distance defining primary cluster `cA` (`d >= 0.78 * max_d`).
const PEAK_BG_DISTANCE_RATIO: f32 = 0.78;

/// Fraction of peak background distance used to pick a single dominant anchor pixel for `cA`.
const ANCHOR_BG_DISTANCE_RATIO: f32 = 0.92;

/// Minimum Euclidean RGB distance from `cA` for a pixel to qualify for secondary cluster `cB`.
const SECONDARY_DIST_CA_MIN: f32 = 95.0;

/// Minimum Euclidean RGB distance from `border_bg` for a pixel to qualify for secondary cluster `cB`.
const SECONDARY_DIST_BG_MIN: f32 = 65.0;

/// Minimum perpendicular distance from segment `border_bg -> cA` for off-segment `cB` pixels.
const SECONDARY_PERP_DIST_MIN: f32 = 48.0;

/// Luminance overshoot margin (`[min_lum - 24, max_lum + 24]`) catching collinear fill/outline pairs.
const SECONDARY_LUM_MARGIN: f32 = 24.0;

/// Absolute minimum pixel count for secondary cluster `cB` to avoid anti-aliasing noise triggers.
const SECONDARY_MIN_PIXELS: usize = 45;

/// Minimum fraction of `core_mask` ink pixels required for secondary cluster `cB`.
const SECONDARY_MIN_INK_RATIO: f32 = 0.12;

/// Minimum logical line height (px) classifying outlined lettering as thick SFX.
const THICK_SFX_LINE_HEIGHT_PX: f32 = 62.0;

/// Minimum mean erosion depth of the outline cluster classifying lettering as thick SFX.
const THICK_SFX_MEAN_DEPTH: f32 = 1.65;

/// Minimum WCAG contrast ratio enforced when `!has_stroke`.
const WCAG_MIN_CONTRAST_RATIO: f32 = 3.6;

/// High-contrast dark ink candidate (`#111827`) used by WCAG fallback selection.
const DARK_TEXT_RGBA: [u8; 4] = [17, 24, 39, 255];

/// High-contrast light ink candidate (`#F8FAFC`) used by WCAG fallback selection.
const LIGHT_TEXT_RGBA: [u8; 4] = [248, 250, 252, 255];

/// Minimum forward shear (`-mu_11 / mu_02`) across glyph components to classify text as italic.
const ITALIC_SLANT_MIN: f32 = 0.11;

/// Extracted visual typography and stroke styling inferred from an original comic text block.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TypographyProfile {
    /// Primary foreground fill color in RGBA8.
    pub text_rgba: [u8; 4],
    /// Whether a distinct secondary outline/halo color cluster was detected.
    pub has_stroke: bool,
    /// Outline color in RGBA8 when `has_stroke` is `true` (transparent `[0, 0, 0, 0]` otherwise).
    pub stroke_rgba: [u8; 4],
    /// Estimated logical outline width in pixels (`0.0` when `has_stroke` is `false`).
    pub stroke_width_px: f32,
    /// Estimated CSS/OpenType font weight (`400..=800`).
    pub weight: u16,
    /// Whether glyph vertical moments exhibit forward italic slant.
    pub italic: bool,
    /// Matched visual font style bucket mapped to bundled Vietnamese OFL fonts.
    pub style_class: FontStyleClass,
    /// Estimated initial logical font size in pixels derived from line height.
    pub initial_font_px: f32,
    /// Uppercase preservation hint (populated from block text via [`is_all_caps_text`]).
    pub all_caps_hint: bool,
}

#[derive(Debug, Clone, Copy)]
struct InkSample {
    patch_idx: usize,
    rgb: [u8; 3],
    d_bg: f32,
    depth: u8,
}

#[derive(Debug, Clone, Copy, Default)]
struct ComponentStats {
    italic: bool,
    height_jitter: f32,
}

/// Analyzes pixel colors, 4-pass erosion depths, and glyph slant moments inside `masks.core_mask`
/// to separate fill vs. outline strokes and classify font style.
#[must_use]
pub fn analyze_typography(
    frame: &CaptureFrame,
    lines: &[PhysicalRect],
    masks: &ExtractedMasks,
    border_bg: [u8; 4],
) -> TypographyProfile {
    let scale = sanitize_scale_factor(frame.scale_factor);
    let avg_line_h = compute_avg_line_height(lines, masks.union_box);
    let logical_line_h = avg_line_h / scale;
    let initial_font_px = (logical_line_h * 0.78).clamp(9.0, 96.0);
    let bg_rgb = [border_bg[0], border_bg[1], border_bg[2]];

    let fallback = || TypographyProfile {
        text_rgba: wcag_contrasting_text_color(border_bg),
        has_stroke: false,
        stroke_rgba: [0, 0, 0, 0],
        stroke_width_px: 0.0,
        weight: 600,
        italic: false,
        style_class: FontStyleClass::ComicDialogue,
        initial_font_px,
        all_caps_hint: false,
    };

    if !is_valid_frame_and_masks(frame, masks) {
        return fallback();
    }

    let pw = masks.patch_rect.width as usize;
    let ph = masks.patch_rect.height as usize;
    let depths = compute_erosion_depth(&masks.core_mask, pw, ph);
    let samples = collect_ink_samples(frame, masks, &depths, bg_rgb);
    if samples.is_empty() {
        return fallback();
    }

    let Some((c_a, mean_depth_a)) = extract_primary_cluster(&samples) else {
        return fallback();
    };

    let secondary = extract_secondary_cluster(&samples, bg_rgb, c_a, mean_depth_a, samples.len());
    let (raw_text_rgb, has_stroke, stroke_rgba, stroke_mean_depth) =
        if let Some((c_b, mean_depth_b)) = secondary {
            // Deeper interior cluster is the letter fill; shallower outer rim is the outline.
            if mean_depth_b > mean_depth_a {
                (c_b, true, [c_a[0], c_a[1], c_a[2], 255], mean_depth_a)
            } else {
                (c_a, true, [c_b[0], c_b[1], c_b[2], 255], mean_depth_b)
            }
        } else {
            (c_a, false, [0, 0, 0, 0], 0.0)
        };

    let raw_text_rgba = [raw_text_rgb[0], raw_text_rgb[1], raw_text_rgb[2], 255];
    let text_rgba =
        if !has_stroke && wcag_contrast_ratio(raw_text_rgba, border_bg) < WCAG_MIN_CONTRAST_RATIO {
            wcag_contrasting_text_color(border_bg)
        } else {
            raw_text_rgba
        };

    let thick_sfx = has_stroke
        && (logical_line_h >= THICK_SFX_LINE_HEIGHT_PX
            || stroke_mean_depth >= THICK_SFX_MEAN_DEPTH);
    let stroke_width_px = if has_stroke {
        if thick_sfx {
            (logical_line_h * 0.105).clamp(4.2, 8.0)
        } else {
            (logical_line_h * 0.036).clamp(1.3, 2.2)
        }
    } else {
        0.0
    };

    let stroke_thickness_px =
        estimate_fill_stroke_width_px(&samples, &masks.core_mask, pw, ph, raw_text_rgb);
    let stroke_ratio = stroke_thickness_px / avg_line_h.max(1.0);
    let moments = analyze_component_moments(&masks.core_mask, pw, ph, avg_line_h);

    let (style_class, weight) = classify_font_style(
        has_stroke,
        thick_sfx,
        logical_line_h,
        stroke_ratio,
        moments,
        border_bg,
    );

    TypographyProfile {
        text_rgba,
        has_stroke,
        stroke_rgba,
        stroke_width_px,
        weight,
        italic: moments.italic,
        style_class,
        initial_font_px,
        all_caps_hint: false,
    }
}

/// Returns `true` when `text` contains cased alphabetic characters predominantly in uppercase
/// (such as shouted comic dialogue `"I SUPPOSE THIS."`), while returning `false` for mixed-case
/// strings, single-letter pronouns, digits, or uncased CJK/Hangul scripts.
#[must_use]
pub fn is_all_caps_text(text: &str) -> bool {
    let mut upper_count = 0usize;
    let mut lower_count = 0usize;

    for ch in text.chars() {
        if ch.is_uppercase() {
            upper_count = upper_count.saturating_add(1);
        } else if ch.is_lowercase() {
            lower_count = lower_count.saturating_add(1);
        }
    }

    let cased_count = upper_count.saturating_add(lower_count);
    if upper_count < 2 || cased_count == 0 {
        return false;
    }

    lower_count == 0
        || (cased_count >= 6 && upper_count.saturating_mul(10) >= cased_count.saturating_mul(9))
}

fn sanitize_scale_factor(scale_factor: f32) -> f32 {
    if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    }
}

fn compute_avg_line_height(lines: &[PhysicalRect], union_box: PhysicalRect) -> f32 {
    let mut sum = 0.0_f32;
    let mut count = 0_usize;
    for line in lines {
        if !line.is_empty() {
            sum += line.height as f32;
            count += 1;
        }
    }
    if count > 0 {
        sum / count as f32
    } else if union_box.height > 0 {
        union_box.height as f32
    } else {
        16.0
    }
}

fn is_valid_frame_and_masks(frame: &CaptureFrame, masks: &ExtractedMasks) -> bool {
    if frame.width == 0 || frame.height == 0 || masks.patch_rect.is_empty() {
        return false;
    }
    if frame.rgba.len() != frame.expected_byte_len() {
        return false;
    }
    let pw = masks.patch_rect.width as usize;
    let ph = masks.patch_rect.height as usize;
    let Some(mask_len) = pw.checked_mul(ph) else {
        return false;
    };
    if masks.core_mask.len() != mask_len {
        return false;
    }
    masks.patch_rect.x.saturating_add(masks.patch_rect.width) <= frame.width
        && masks.patch_rect.y.saturating_add(masks.patch_rect.height) <= frame.height
}

fn compute_erosion_depth(core_mask: &[bool], pw: usize, ph: usize) -> Vec<u8> {
    let mut depth: Vec<u8> = core_mask.iter().map(|&on| u8::from(on)).collect();
    if pw < 3 || ph < 3 {
        return depth;
    }

    let mut next = depth.clone();
    for pass in 2..=EROSION_PASSES {
        let prev_min = pass - 1;
        next.copy_from_slice(&depth);
        for y in 1..ph - 1 {
            let row = y * pw;
            for x in 1..pw - 1 {
                let idx = row + x;
                if core_mask[idx]
                    && depth[idx - 1] >= prev_min
                    && depth[idx + 1] >= prev_min
                    && depth[idx - pw] >= prev_min
                    && depth[idx + pw] >= prev_min
                {
                    next[idx] = pass;
                }
            }
        }
        std::mem::swap(&mut depth, &mut next);
    }

    depth
}

fn collect_ink_samples(
    frame: &CaptureFrame,
    masks: &ExtractedMasks,
    depths: &[u8],
    bg_rgb: [u8; 3],
) -> Vec<InkSample> {
    let pw = masks.patch_rect.width as usize;
    let ph = masks.patch_rect.height as usize;
    let px0 = masks.patch_rect.x as usize;
    let py0 = masks.patch_rect.y as usize;
    let frame_w = frame.width as usize;

    let mut samples = Vec::new();
    for py in 0..ph {
        let fy = py0 + py;
        let frame_row = fy * frame_w;
        let mask_row = py * pw;
        for px in 0..pw {
            let patch_idx = mask_row + px;
            if !masks.core_mask[patch_idx] {
                continue;
            }
            let frame_off = (frame_row + px0 + px) * 4;
            if let Some([r, g, b, _]) = frame.rgba.get(frame_off..frame_off + 4) {
                let rgb = [*r, *g, *b];
                samples.push(InkSample {
                    patch_idx,
                    rgb,
                    d_bg: rgb_distance_u8(rgb, bg_rgb),
                    depth: depths[patch_idx],
                });
            }
        }
    }
    samples
}

struct ClusterStats {
    median_rgb: [u8; 3],
    mean_depth: f32,
    count: usize,
}

fn summarize_cluster(
    samples: &[InkSample],
    predicate: impl Fn(&InkSample) -> bool,
) -> Option<ClusterStats> {
    let mut hist_r = [0_u32; 256];
    let mut hist_g = [0_u32; 256];
    let mut hist_b = [0_u32; 256];
    let mut depth_sum = 0_u64;
    let mut count = 0_usize;

    for sample in samples {
        if predicate(sample) {
            hist_r[usize::from(sample.rgb[0])] =
                hist_r[usize::from(sample.rgb[0])].saturating_add(1);
            hist_g[usize::from(sample.rgb[1])] =
                hist_g[usize::from(sample.rgb[1])].saturating_add(1);
            hist_b[usize::from(sample.rgb[2])] =
                hist_b[usize::from(sample.rgb[2])].saturating_add(1);
            depth_sum += u64::from(sample.depth);
            count += 1;
        }
    }

    if count == 0 {
        return None;
    }

    let total_u32 = count.min(u32::MAX as usize) as u32;
    let median_rgb = [
        histogram_median(&hist_r, total_u32),
        histogram_median(&hist_g, total_u32),
        histogram_median(&hist_b, total_u32),
    ];
    let mean_depth = depth_sum as f32 / count as f32;
    Some(ClusterStats {
        median_rgb,
        mean_depth,
        count,
    })
}

fn extract_primary_cluster(samples: &[InkSample]) -> Option<([u8; 3], f32)> {
    let max_d = samples.iter().map(|s| s.d_bg).fold(0.0_f32, f32::max);
    if max_d <= 0.0 {
        return None;
    }

    let anchor_thresh = ANCHOR_BG_DISTANCE_RATIO * max_d;
    let anchor = samples
        .iter()
        .filter(|s| s.d_bg >= anchor_thresh)
        .max_by(|a, b| {
            a.depth
                .cmp(&b.depth)
                .then_with(|| a.d_bg.total_cmp(&b.d_bg))
        })
        .or_else(|| samples.iter().max_by(|a, b| a.d_bg.total_cmp(&b.d_bg)))?;

    let peak_thresh = PEAK_BG_DISTANCE_RATIO * max_d;
    // Keep only peak pixels belonging to the anchor's mode so opposing dark/light
    // strokes equidistant from a midtone backdrop never average together into gray.
    let stats = summarize_cluster(samples, |sample| {
        sample.d_bg >= peak_thresh
            && rgb_distance_u8(sample.rgb, anchor.rgb) < SECONDARY_DIST_CA_MIN
    })?;
    Some((stats.median_rgb, stats.mean_depth))
}

fn extract_secondary_cluster(
    samples: &[InkSample],
    border_bg: [u8; 3],
    c_a: [u8; 3],
    mean_depth_a: f32,
    ink_count: usize,
) -> Option<([u8; 3], f32)> {
    let bg_lum = relative_luminance_255(border_bg);
    let ca_lum = relative_luminance_255(c_a);
    let min_lum = bg_lum.min(ca_lum) - SECONDARY_LUM_MARGIN;
    let max_lum = bg_lum.max(ca_lum) + SECONDARY_LUM_MARGIN;
    let bg_to_ca = rgb_distance_u8(border_bg, c_a);
    let surface_perp_floor = (bg_to_ca * 0.22).max(SECONDARY_PERP_DIST_MIN);

    let qualifies = |rgb: [u8; 3]| -> bool {
        let d_ca = rgb_distance_u8(rgb, c_a);
        let d_bg = rgb_distance_u8(rgb, border_bg);
        if d_ca < SECONDARY_DIST_CA_MIN || d_bg < SECONDARY_DIST_BG_MIN {
            return false;
        }
        let perp = perp_dist_to_segment(rgb, border_bg, c_a);
        let lum = relative_luminance_255(rgb);
        perp >= SECONDARY_PERP_DIST_MIN || lum < min_lum || lum > max_lum
    };

    let stats = summarize_cluster(samples, |sample| qualifies(sample.rgb))?;
    let min_required =
        SECONDARY_MIN_PIXELS.max(((ink_count as f32) * SECONDARY_MIN_INK_RATIO).ceil() as usize);
    if stats.count < min_required {
        return None;
    }

    // Reject opposing ClearType subpixel fringes whose cluster center collapses back onto bg -> cA.
    if !qualifies(stats.median_rgb) {
        return None;
    }

    let cb_lum = relative_luminance_255(stats.median_rgb);
    let cb_lum_outside = cb_lum < min_lum || cb_lum > max_lum;
    let cb_perp = perp_dist_to_segment(stats.median_rgb, border_bg, c_a);
    // A 1px outer surface fringe with luminance inside bg..cA and small normalized off-segment
    // skew is ClearType/JPEG anti-aliasing around a high-contrast glyph, not a true outline.
    if stats.mean_depth <= 1.25
        && stats.mean_depth <= mean_depth_a
        && !cb_lum_outside
        && cb_perp < surface_perp_floor
    {
        return None;
    }

    Some((stats.median_rgb, stats.mean_depth))
}

fn estimate_fill_stroke_width_px(
    samples: &[InkSample],
    core_mask: &[bool],
    pw: usize,
    ph: usize,
    fill_rgb: [u8; 3],
) -> f32 {
    if pw == 0 || ph == 0 {
        return 1.0;
    }

    let mut fill_mask = vec![false; pw * ph];
    let mut fill_count = 0usize;
    for sample in samples {
        if rgb_distance_u8(sample.rgb, fill_rgb) < 75.0 {
            fill_mask[sample.patch_idx] = true;
            fill_count += 1;
        }
    }
    let active_mask = if fill_count >= 8 {
        &fill_mask
    } else {
        core_mask
    };

    let mut horiz_run = vec![0_u16; pw * ph];
    for y in 0..ph {
        let row = y * pw;
        let mut x = 0usize;
        while x < pw {
            if !active_mask[row + x] {
                x += 1;
                continue;
            }
            let start = x;
            while x < pw && active_mask[row + x] {
                x += 1;
            }
            let run = (x - start).min(usize::from(u16::MAX)) as u16;
            for slot in &mut horiz_run[row + start..row + x] {
                *slot = run;
            }
        }
    }

    let mut widths: Vec<u16> = Vec::new();
    for x in 0..pw {
        let mut y = 0usize;
        while y < ph {
            if !active_mask[y * pw + x] {
                y += 1;
                continue;
            }
            let start = y;
            while y < ph && active_mask[y * pw + x] {
                y += 1;
            }
            let v_run = (y - start).min(usize::from(u16::MAX)) as u16;
            for ry in start..y {
                let h_run = horiz_run[ry * pw + x];
                widths.push(h_run.min(v_run));
            }
        }
    }

    if widths.is_empty() {
        return 1.0;
    }
    let mid = widths.len() / 2;
    let (_, median, _) = widths.select_nth_unstable(mid);
    f32::from(*median).max(1.0)
}

fn analyze_component_moments(
    core_mask: &[bool],
    pw: usize,
    ph: usize,
    avg_line_h: f32,
) -> ComponentStats {
    let len = pw * ph;
    if len == 0 {
        return ComponentStats::default();
    }

    let min_comp_h = (avg_line_h * 0.25).max(5.0) as usize;
    let mut visited = vec![false; len];
    let mut queue: VecDeque<usize> = VecDeque::new();
    let mut coords: Vec<(f32, f32)> = Vec::new();
    let mut heights: Vec<f32> = Vec::new();

    let mut sum_neg_mu_11 = 0.0_f64;
    let mut sum_mu_02 = 0.0_f64;

    for start in 0..len {
        if !core_mask[start] || visited[start] {
            continue;
        }

        visited[start] = true;
        queue.push_back(start);
        coords.clear();

        let mut min_x = pw;
        let mut max_x = 0usize;
        let mut min_y = ph;
        let mut max_y = 0usize;
        let mut sum_x = 0.0_f64;
        let mut sum_y = 0.0_f64;

        while let Some(idx) = queue.pop_front() {
            let cx = idx % pw;
            let cy = idx / pw;
            min_x = min_x.min(cx);
            max_x = max_x.max(cx);
            min_y = min_y.min(cy);
            max_y = max_y.max(cy);

            let fx = cx as f32;
            let fy = cy as f32;
            coords.push((fx, fy));
            sum_x += f64::from(fx);
            sum_y += f64::from(fy);

            let y_lo = cy.saturating_sub(1);
            let y_hi = (cy + 1).min(ph - 1);
            let x_lo = cx.saturating_sub(1);
            let x_hi = (cx + 1).min(pw - 1);
            for ny in y_lo..=y_hi {
                let row = ny * pw;
                for nx in x_lo..=x_hi {
                    let nidx = row + nx;
                    if core_mask[nidx] && !visited[nidx] {
                        visited[nidx] = true;
                        queue.push_back(nidx);
                    }
                }
            }
        }

        let comp_w = max_x.saturating_sub(min_x) + 1;
        let comp_h = max_y.saturating_sub(min_y) + 1;
        if comp_h < min_comp_h || comp_w > comp_h.saturating_mul(3) || coords.len() < 10 {
            continue;
        }

        heights.push(comp_h as f32);
        let n = coords.len() as f64;
        let mean_x = sum_x / n;
        let mean_y = sum_y / n;

        let mut mu_11 = 0.0_f64;
        let mut mu_02 = 0.0_f64;
        for &(x, y) in &coords {
            let dx = f64::from(x) - mean_x;
            let dy = f64::from(y) - mean_y;
            mu_11 += dx * dy;
            mu_02 += dy * dy;
        }
        if mu_02 >= 1.0 {
            sum_neg_mu_11 += -mu_11;
            sum_mu_02 += mu_02;
        }
    }

    let italic = sum_mu_02 > 0.0 && (sum_neg_mu_11 / sum_mu_02) >= f64::from(ITALIC_SLANT_MIN);
    let height_jitter = if heights.len() >= 3 {
        let mean = heights.iter().sum::<f32>() / heights.len() as f32;
        if mean > 0.0 {
            let var = heights
                .iter()
                .map(|&h| {
                    let d = h - mean;
                    d * d
                })
                .sum::<f32>()
                / heights.len() as f32;
            var.sqrt() / mean
        } else {
            0.0
        }
    } else {
        0.0
    };

    ComponentStats {
        italic,
        height_jitter,
    }
}

fn classify_font_style(
    has_stroke: bool,
    thick_sfx: bool,
    logical_line_h: f32,
    stroke_ratio: f32,
    moments: ComponentStats,
    border_bg: [u8; 4],
) -> (FontStyleClass, u16) {
    let bg_lum = relative_luminance_255([border_bg[0], border_bg[1], border_bg[2]]);
    let is_dark_bg = bg_lum < 85.0;
    let is_warm_cream = border_bg[0] >= 220
        && border_bg[1] >= 210
        && border_bg[2] <= 235
        && i16::from(border_bg[0]) - i16::from(border_bg[2]) >= 18;

    if thick_sfx
        || logical_line_h >= 44.0
        || (!moments.italic && (stroke_ratio >= 0.135 || (has_stroke && stroke_ratio >= 0.10)))
    {
        let weight = if thick_sfx { 800 } else { 700 };
        (FontStyleClass::BoldDisplay, weight)
    } else if moments.italic || (is_warm_cream && !has_stroke && stroke_ratio < 0.135) {
        let weight = if stroke_ratio >= 0.10 { 600 } else { 400 };
        (FontStyleClass::SerifNarration, weight)
    } else if !has_stroke
        && !is_dark_bg
        && (stroke_ratio < 0.068 || (stroke_ratio < 0.095 && moments.height_jitter > 0.22))
    {
        (FontStyleClass::Handwritten, 400)
    } else {
        let weight = if has_stroke || stroke_ratio >= 0.105 {
            700
        } else {
            600
        };
        (FontStyleClass::ComicDialogue, weight)
    }
}

fn histogram_median(hist: &[u32; 256], total: u32) -> u8 {
    let target_lo = total.saturating_sub(1) / 2;
    let target_hi = total / 2;
    let mut cumulative = 0_u32;
    let mut val_lo = None;

    for (value, &freq) in hist.iter().enumerate() {
        cumulative = cumulative.saturating_add(freq);
        if val_lo.is_none() && cumulative > target_lo {
            val_lo = Some(value as u32);
        }
        if cumulative > target_hi {
            let lo = val_lo.unwrap_or(value as u32);
            return ((lo + value as u32) / 2) as u8;
        }
    }

    255
}

fn rgb_distance_u8(a: [u8; 3], b: [u8; 3]) -> f32 {
    let dr = f32::from(a[0]) - f32::from(b[0]);
    let dg = f32::from(a[1]) - f32::from(b[1]);
    let db = f32::from(a[2]) - f32::from(b[2]);
    (dr * dr + dg * dg + db * db).sqrt()
}

fn perp_dist_to_segment(p: [u8; 3], seg_a: [u8; 3], seg_b: [u8; 3]) -> f32 {
    let ab = [
        f32::from(seg_b[0]) - f32::from(seg_a[0]),
        f32::from(seg_b[1]) - f32::from(seg_a[1]),
        f32::from(seg_b[2]) - f32::from(seg_a[2]),
    ];
    let ap = [
        f32::from(p[0]) - f32::from(seg_a[0]),
        f32::from(p[1]) - f32::from(seg_a[1]),
        f32::from(p[2]) - f32::from(seg_a[2]),
    ];
    let ab_sq = ab[0] * ab[0] + ab[1] * ab[1] + ab[2] * ab[2];
    if ab_sq <= 1e-6 {
        return (ap[0] * ap[0] + ap[1] * ap[1] + ap[2] * ap[2]).sqrt();
    }
    let t = ((ap[0] * ab[0] + ap[1] * ab[1] + ap[2] * ab[2]) / ab_sq).clamp(0.0, 1.0);
    let dx = ap[0] - t * ab[0];
    let dy = ap[1] - t * ab[1];
    let dz = ap[2] - t * ab[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

fn relative_luminance_255(rgb: [u8; 3]) -> f32 {
    0.2126 * f32::from(rgb[0]) + 0.7152 * f32::from(rgb[1]) + 0.0722 * f32::from(rgb[2])
}

fn wcag_relative_luminance(rgba: [u8; 4]) -> f32 {
    let to_linear = |channel: u8| -> f32 {
        let s = f32::from(channel) / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * to_linear(rgba[0]) + 0.7152 * to_linear(rgba[1]) + 0.0722 * to_linear(rgba[2])
}

fn wcag_contrast_ratio(a: [u8; 4], b: [u8; 4]) -> f32 {
    let la = wcag_relative_luminance(a);
    let lb = wcag_relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

pub(crate) fn wcag_contrasting_text_color(bg_rgba: [u8; 4]) -> [u8; 4] {
    let dark_contrast = wcag_contrast_ratio(DARK_TEXT_RGBA, bg_rgba);
    let light_contrast = wcag_contrast_ratio(LIGHT_TEXT_RGBA, bg_rgba);
    if dark_contrast >= light_contrast {
        DARK_TEXT_RGBA
    } else {
        LIGHT_TEXT_RGBA
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backdrop::extract_text_masks;
    use crate::bubbles::sample_bubble_background;

    fn solid_frame(width: u32, height: u32, rgba: [u8; 4]) -> CaptureFrame {
        let mut buf = Vec::with_capacity((width as usize) * (height as usize) * 4);
        for _ in 0..(width as usize) * (height as usize) {
            buf.extend_from_slice(&rgba);
        }
        CaptureFrame {
            width,
            height,
            scale_factor: 1.0,
            rgba: buf,
        }
    }

    fn set_px(frame: &mut CaptureFrame, x: u32, y: u32, rgba: [u8; 4]) {
        if x >= frame.width || y >= frame.height {
            return;
        }
        let idx = ((y as usize) * (frame.width as usize) + (x as usize)) * 4;
        if let Some(dst) = frame.rgba.get_mut(idx..idx + 4) {
            dst.copy_from_slice(&rgba);
        }
    }

    fn fill_rect(frame: &mut CaptureFrame, rect: PhysicalRect, rgba: [u8; 4]) {
        let x1 = rect.x.saturating_add(rect.width).min(frame.width);
        let y1 = rect.y.saturating_add(rect.height).min(frame.height);
        for y in rect.y..y1 {
            for x in rect.x..x1 {
                set_px(frame, x, y, rgba);
            }
        }
    }

    fn relative_luminance(rgba: [u8; 4]) -> f32 {
        0.2126 * f32::from(rgba[0]) + 0.7152 * f32::from(rgba[1]) + 0.0722 * f32::from(rgba[2])
    }

    #[test]
    fn separates_thick_red_sfx_fill_and_white_outline_without_false_positive_on_thin_text()
    -> Result<(), String> {
        // Case A: 88px line height, thick 5px white halo + 8px red inner stem on sunset [155, 85, 115].
        let mut sfx_frame = solid_frame(280, 136, [155, 85, 115, 255]);
        let sfx_line = PhysicalRect {
            x: 24,
            y: 24,
            width: 232,
            height: 88,
        };
        for stem_x in [38_u32, 90, 142, 194] {
            fill_rect(
                &mut sfx_frame,
                PhysicalRect {
                    x: stem_x,
                    y: 30,
                    width: 18,
                    height: 76,
                },
                [255, 255, 255, 255],
            );
            fill_rect(
                &mut sfx_frame,
                PhysicalRect {
                    x: stem_x + 5,
                    y: 35,
                    width: 8,
                    height: 66,
                },
                [220, 38, 38, 255],
            );
        }
        let sfx_masks = extract_text_masks(&sfx_frame, &[sfx_line])
            .ok_or_else(|| "Case A extract_text_masks returned None".to_owned())?;
        let sfx_bg = sample_bubble_background(&sfx_frame, sfx_masks.union_box);
        let sfx_profile = analyze_typography(&sfx_frame, &[sfx_line], &sfx_masks, sfx_bg);
        assert!(sfx_profile.has_stroke, "expected thick SFX stroke");
        assert!(
            sfx_profile.text_rgba[0] > 180 && sfx_profile.text_rgba[1] < 90,
            "expected red-dominant fill, got {:?}",
            sfx_profile.text_rgba
        );
        assert!(
            sfx_profile.stroke_rgba[0] > 220
                && sfx_profile.stroke_rgba[1] > 220
                && sfx_profile.stroke_rgba[2] > 220,
            "expected bright white stroke, got {:?}",
            sfx_profile.stroke_rgba
        );
        assert!(
            sfx_profile.stroke_width_px >= 4.0,
            "expected stroke_width_px >= 4.0, got {}",
            sfx_profile.stroke_width_px
        );
        assert_eq!(sfx_profile.style_class, FontStyleClass::BoldDisplay);

        // Case B: 32px line height, 2px white glyphs [250, 250, 252] with 1px ClearType fringe on dark navy [23, 31, 44].
        let mut thin_frame = solid_frame(240, 80, [23, 31, 44, 255]);
        let thin_line = PhysicalRect {
            x: 16,
            y: 24,
            width: 208,
            height: 32,
        };
        for gx in [28_u32, 50, 72, 94, 116, 138, 160, 182] {
            fill_rect(
                &mut thin_frame,
                PhysicalRect {
                    x: gx - 1,
                    y: 28,
                    width: 1,
                    height: 24,
                },
                [110, 138, 170, 255],
            );
            fill_rect(
                &mut thin_frame,
                PhysicalRect {
                    x: gx,
                    y: 28,
                    width: 2,
                    height: 24,
                },
                [250, 250, 252, 255],
            );
            fill_rect(
                &mut thin_frame,
                PhysicalRect {
                    x: gx + 2,
                    y: 28,
                    width: 1,
                    height: 24,
                },
                [170, 138, 110, 255],
            );
        }
        let thin_masks = extract_text_masks(&thin_frame, &[thin_line])
            .ok_or_else(|| "Case B extract_text_masks returned None".to_owned())?;
        let thin_bg = sample_bubble_background(&thin_frame, thin_masks.union_box);
        let thin_profile = analyze_typography(&thin_frame, &[thin_line], &thin_masks, thin_bg);
        assert!(
            !thin_profile.has_stroke,
            "thin ClearType text must not trigger false stroke: {thin_profile:?}"
        );
        assert!(
            relative_luminance(thin_profile.text_rgba) > 220.0,
            "expected white text luminance > 220, got {:?}",
            thin_profile.text_rgba
        );

        // Case C: slanted vertical-moment glyphs on warm cream [252, 245, 220].
        let mut serif_frame = solid_frame(240, 84, [252, 245, 220, 255]);
        let serif_line = PhysicalRect {
            x: 20,
            y: 24,
            width: 200,
            height: 36,
        };
        for base_x in [32_u32, 58, 84, 110, 136, 162] {
            for dy in 0_u32..24 {
                let slant_x = ((23 - dy) as f32 * 0.25).round() as u32;
                fill_rect(
                    &mut serif_frame,
                    PhysicalRect {
                        x: base_x + slant_x,
                        y: 30 + dy,
                        width: 3,
                        height: 1,
                    },
                    [36, 32, 28, 255],
                );
            }
        }
        let serif_masks = extract_text_masks(&serif_frame, &[serif_line])
            .ok_or_else(|| "Case C extract_text_masks returned None".to_owned())?;
        let serif_bg = sample_bubble_background(&serif_frame, serif_masks.union_box);
        let serif_profile = analyze_typography(&serif_frame, &[serif_line], &serif_masks, serif_bg);
        assert!(
            serif_profile.italic,
            "expected italic == true for slanted glyphs"
        );
        assert_eq!(serif_profile.style_class, FontStyleClass::SerifNarration);

        Ok(())
    }

    #[test]
    fn detects_all_caps_latin_hint() {
        assert!(is_all_caps_text("I SUPPOSE THIS."));
        assert!(is_all_caps_text("ĐỪNG LẠI GẦN!"));
        assert!(!is_all_caps_text("Wait a second"));
        assert!(!is_all_caps_text("I"));
        assert!(!is_all_caps_text("危ない逃げろ！"));
        assert!(!is_all_caps_text("123...!?"));
    }

    #[test]
    fn distinguishes_thin_outlined_dialogue_handwritten_comic_and_wcag_fallback()
    -> Result<(), String> {
        // Thin real dialogue contour: white fill [250, 250, 250] + 1px dark rim [15, 15, 15] on mid-gray [140, 140, 140].
        let mut thin_contour_frame = solid_frame(240, 80, [140, 140, 140, 255]);
        let thin_contour_line = PhysicalRect {
            x: 16,
            y: 22,
            width: 208,
            height: 32,
        };
        for gx in [28_u32, 48, 68, 88, 108, 128, 148, 168] {
            fill_rect(
                &mut thin_contour_frame,
                PhysicalRect {
                    x: gx,
                    y: 26,
                    width: 6,
                    height: 24,
                },
                [15, 15, 15, 255],
            );
            fill_rect(
                &mut thin_contour_frame,
                PhysicalRect {
                    x: gx + 1,
                    y: 27,
                    width: 4,
                    height: 22,
                },
                [250, 250, 250, 255],
            );
        }
        let masks = extract_text_masks(&thin_contour_frame, &[thin_contour_line])
            .ok_or_else(|| "thin contour extract_text_masks returned None".to_owned())?;
        let profile = analyze_typography(
            &thin_contour_frame,
            &[thin_contour_line],
            &masks,
            [140, 140, 140, 255],
        );
        assert!(
            profile.has_stroke,
            "real thin 1px outline must set has_stroke=true"
        );
        assert!(
            profile.stroke_width_px >= 1.3 && profile.stroke_width_px <= 2.2,
            "expected thin contour stroke width in 1.3..=2.2, got {}",
            profile.stroke_width_px
        );
        assert!(
            profile.text_rgba[0] > 220,
            "expected deep white fill, got {:?}",
            profile.text_rgba
        );
        assert!(
            profile.stroke_rgba[0] < 40,
            "expected shallow dark rim, got {:?}",
            profile.stroke_rgba
        );

        // Standard ComicDialogue on bright white bubble (3px stem / 28px line height -> 0.107).
        let mut comic_frame = solid_frame(220, 76, [255, 255, 255, 255]);
        let comic_line = PhysicalRect {
            x: 16,
            y: 24,
            width: 188,
            height: 28,
        };
        for gx in [26_u32, 46, 66, 86, 106, 126] {
            fill_rect(
                &mut comic_frame,
                PhysicalRect {
                    x: gx,
                    y: 27,
                    width: 3,
                    height: 22,
                },
                [25, 25, 30, 255],
            );
        }
        let comic_masks = extract_text_masks(&comic_frame, &[comic_line])
            .ok_or_else(|| "comic extract_text_masks returned None".to_owned())?;
        let comic_profile = analyze_typography(
            &comic_frame,
            &[comic_line],
            &comic_masks,
            [255, 255, 255, 255],
        );
        assert!(!comic_profile.has_stroke);
        assert_eq!(comic_profile.style_class, FontStyleClass::ComicDialogue);

        // Thin irregular Handwritten note on light paper (1px stems with varied heights).
        let mut hand_frame = solid_frame(220, 76, [248, 248, 250, 255]);
        let hand_line = PhysicalRect {
            x: 16,
            y: 24,
            width: 188,
            height: 28,
        };
        for (gx, h) in [(28_u32, 14_u32), (46, 22), (64, 15), (82, 24), (100, 13)] {
            fill_rect(
                &mut hand_frame,
                PhysicalRect {
                    x: gx,
                    y: 26,
                    width: 1,
                    height: h,
                },
                [45, 50, 58, 255],
            );
        }
        let hand_masks = extract_text_masks(&hand_frame, &[hand_line])
            .ok_or_else(|| "handwritten extract_text_masks returned None".to_owned())?;
        let hand_profile =
            analyze_typography(&hand_frame, &[hand_line], &hand_masks, [248, 248, 250, 255]);
        assert_eq!(hand_profile.style_class, FontStyleClass::Handwritten);

        // Low-contrast unstroked ink triggers WCAG >= 3.6 fallback.
        let mut low_contrast_frame = solid_frame(160, 64, [200, 200, 200, 255]);
        let low_line = PhysicalRect {
            x: 16,
            y: 16,
            width: 128,
            height: 30,
        };
        for gx in [28_u32, 48, 68, 88] {
            fill_rect(
                &mut low_contrast_frame,
                PhysicalRect {
                    x: gx,
                    y: 20,
                    width: 3,
                    height: 22,
                },
                [150, 150, 150, 255],
            );
        }
        let low_masks = extract_text_masks(&low_contrast_frame, &[low_line])
            .ok_or_else(|| "low contrast extract_text_masks returned None".to_owned())?;
        let low_profile = analyze_typography(
            &low_contrast_frame,
            &[low_line],
            &low_masks,
            [200, 200, 200, 255],
        );
        assert!(!low_profile.has_stroke);
        assert!(
            wcag_contrast_ratio(low_profile.text_rgba, [200, 200, 200, 255]) >= 3.6,
            "expected WCAG contrast >= 3.6 fallback, got {:?}",
            low_profile.text_rgba
        );

        // Saturated 1px red outline on dark navy must still be preserved as a thin contour.
        let mut red_rim_frame = solid_frame(240, 80, [23, 31, 44, 255]);
        let red_rim_line = PhysicalRect {
            x: 16,
            y: 22,
            width: 208,
            height: 32,
        };
        for gx in [28_u32, 48, 68, 88, 108, 128, 148, 168] {
            fill_rect(
                &mut red_rim_frame,
                PhysicalRect {
                    x: gx,
                    y: 26,
                    width: 6,
                    height: 24,
                },
                [220, 38, 38, 255],
            );
            fill_rect(
                &mut red_rim_frame,
                PhysicalRect {
                    x: gx + 1,
                    y: 27,
                    width: 4,
                    height: 22,
                },
                [255, 255, 255, 255],
            );
        }
        let red_rim_masks = extract_text_masks(&red_rim_frame, &[red_rim_line])
            .ok_or_else(|| "red rim extract_text_masks returned None".to_owned())?;
        let red_rim_profile = analyze_typography(
            &red_rim_frame,
            &[red_rim_line],
            &red_rim_masks,
            [23, 31, 44, 255],
        );
        assert!(red_rim_profile.has_stroke);
        assert!(red_rim_profile.stroke_rgba[0] > 180 && red_rim_profile.stroke_rgba[1] < 90);
        assert!(red_rim_profile.stroke_width_px >= 1.3 && red_rim_profile.stroke_width_px <= 2.2);

        Ok(())
    }

    #[test]
    fn handles_empty_and_malformed_inputs_gracefully() {
        let empty_frame = CaptureFrame {
            width: 0,
            height: 0,
            scale_factor: f32::NAN,
            rgba: Vec::new(),
        };
        let empty_masks = ExtractedMasks {
            patch_rect: PhysicalRect::default(),
            union_box: PhysicalRect::default(),
            core_mask: Vec::new(),
            erase_mask: Vec::new(),
            erase_band_mask: Vec::new(),
        };
        let profile = analyze_typography(&empty_frame, &[], &empty_masks, [20, 20, 20, 255]);
        assert!(!profile.has_stroke);
        assert_eq!(profile.stroke_width_px, 0.0);
        assert!(profile.initial_font_px.is_finite() && profile.initial_font_px >= 9.0);
        assert!(wcag_contrast_ratio(profile.text_rgba, [20, 20, 20, 255]) >= 3.6);
    }

    #[test]
    fn wcag_fallback_selects_higher_contrast_candidate_on_mid_gray_and_saturated_green()
    -> Result<(), String> {
        let empty_frame = CaptureFrame {
            width: 0,
            height: 0,
            scale_factor: 1.0,
            rgba: Vec::new(),
        };
        let empty_masks = ExtractedMasks {
            patch_rect: PhysicalRect::default(),
            union_box: PhysicalRect::default(),
            core_mask: Vec::new(),
            erase_mask: Vec::new(),
            erase_band_mask: Vec::new(),
        };

        for (bg, low_ink) in [
            ([135, 135, 135, 255], [170, 170, 170, 255]),
            ([0, 195, 0, 255], [0, 155, 0, 255]),
        ] {
            // Malformed/empty fallback path must still guarantee WCAG >= 3.6.
            let empty_profile = analyze_typography(&empty_frame, &[], &empty_masks, bg);
            let empty_contrast = wcag_contrast_ratio(empty_profile.text_rgba, bg);
            assert!(
                empty_contrast >= 3.6,
                "expected empty fallback contrast >= 3.6 on {bg:?}, got {empty_contrast} ({:?})",
                empty_profile.text_rgba
            );
            assert_eq!(empty_profile.text_rgba, [17, 24, 39, 255]);

            // Low-contrast unstroked ink path must also trigger WCAG >= 3.6 fallback.
            let mut frame = solid_frame(160, 64, bg);
            let line = PhysicalRect {
                x: 16,
                y: 16,
                width: 128,
                height: 30,
            };
            for gx in [28_u32, 48, 68, 88] {
                fill_rect(
                    &mut frame,
                    PhysicalRect {
                        x: gx,
                        y: 20,
                        width: 3,
                        height: 22,
                    },
                    low_ink,
                );
            }
            let masks = extract_text_masks(&frame, &[line])
                .ok_or_else(|| format!("extract_text_masks returned None for {bg:?}"))?;
            let profile = analyze_typography(&frame, &[line], &masks, bg);
            assert!(!profile.has_stroke);
            let contrast = wcag_contrast_ratio(profile.text_rgba, bg);
            assert!(
                contrast >= 3.6,
                "expected low-contrast fallback >= 3.6 on {bg:?}, got {contrast} ({:?})",
                profile.text_rgba
            );
            assert_eq!(profile.text_rgba, [17, 24, 39, 255]);
        }

        Ok(())
    }
}
