//! Pure-Rust CPU backdrop engine for Live Translate: adaptive line-band text mask extraction,
//! hollow-frame BFS filtering, directional nearest-clean SOR harmonic inpainting (`Erase`), and
//! `union_box`-confined 3-pass separable frosted blur (`Blur`).

use std::collections::VecDeque;

use crate::geometry::PhysicalRect;
use crate::types::CaptureFrame;

/// Padding added around `union_box` (clamped to frame bounds) to form `patch_rect`.
const PATCH_PAD_PX: u32 = 14;

/// Thickness of the top/bottom/left/right border strips sampled around each OCR line rect.
const STRIP_THICKNESS_PX: u32 = 5;

/// Margin around each OCR line rect scanned for foreground text pixels.
const SCAN_PAD_PX: u32 = 2;

/// Margin around each OCR line rect defining `erase_band_mask`.
const BAND_PAD_PX: u32 = 4;

/// Squared Euclidean dilation radius (~2.45px) for expanding `core_mask` into `erase_mask`.
const DILATE_RADIUS: isize = 2;
const DILATE_RADIUS_SQ: isize = 6;

/// Connected components touching edges with `fill_density < 0.24` are dropped as hollow frames.
const HOLLOW_FRAME_MAX_FILL_DENSITY: f32 = 0.24;

/// Number of Gauss-Seidel SOR iterations for harmonic inpainting.
const SOR_ITERATIONS: usize = 60;

/// Over-relaxation factor for 2D Laplace SOR inpainting.
const SOR_OMEGA: f32 = 1.65;

/// Number of separable box blur passes approximating Gaussian blur in `render_blur_patch`.
const BLUR_PASSES: usize = 3;

/// Blend weight toward perimeter `border_bg` for frosted blur stabilization.
const BLUR_BORDER_BLEND: f32 = 0.28;

/// Number of 5x5 box-blur passes used to feather masks during patch compositing.
const FEATHER_PASSES: usize = 2;

/// Radius (`2` -> `5x5` window) used for mask alpha feathering.
const FEATHER_RADIUS: usize = 2;

/// Extracted foreground text and dilation masks inside a padded work patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedMasks {
    /// Work patch rectangle (`union_box` padded by 14px, clamped to frame bounds).
    pub patch_rect: PhysicalRect,
    /// Tight bounding rectangle enclosing all valid input line rectangles.
    pub union_box: PhysicalRect,
    /// Filtered text ink mask within `patch_rect` (`patch_rect.width * patch_rect.height`).
    pub core_mask: Vec<bool>,
    /// Dilated mask within `patch_rect` clamped to `erase_band_mask`.
    pub erase_mask: Vec<bool>,
    /// Padded line-band mask within `patch_rect`.
    pub erase_band_mask: Vec<bool>,
}

/// Rendered RGBA8 backdrop patch ready for overlay compositing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackdropPatch {
    /// Frame-space physical rectangle covered by `rgba`.
    pub rect: PhysicalRect,
    /// Width of `rgba` in pixels (`rect.width`).
    pub width: u32,
    /// Height of `rgba` in pixels (`rect.height`).
    pub height: u32,
    /// Row-major RGBA8 pixel buffer (`width * height * 4`).
    pub rgba: Vec<u8>,
}

/// Extracts foreground ink masks, hollow-frame-filtered core mask, and dilated erase masks
/// around `lines` within `frame`.
#[must_use]
pub fn extract_text_masks(frame: &CaptureFrame, lines: &[PhysicalRect]) -> Option<ExtractedMasks> {
    let (clamped_lines, union_box, patch_rect) = prepare_geometry(frame, lines)?;
    extract_text_masks_with_geometry(frame, &clamped_lines, union_box, patch_rect)
}

fn extract_text_masks_with_geometry(
    frame: &CaptureFrame,
    clamped_lines: &[PhysicalRect],
    union_box: PhysicalRect,
    patch_rect: PhysicalRect,
) -> Option<ExtractedMasks> {
    let pw = patch_rect.width as usize;
    let ph = patch_rect.height as usize;
    let mask_len = pw.checked_mul(ph)?;

    let mut raw_core = vec![false; mask_len];
    let mut erase_band_mask = vec![false; mask_len];
    let mut edge_seed_mask = vec![false; mask_len];

    mark_patch_perimeter(&mut edge_seed_mask, pw, ph);

    let px0 = patch_rect.x;
    let py0 = patch_rect.y;
    let px1 = patch_rect.x.saturating_add(patch_rect.width);
    let py1 = patch_rect.y.saturating_add(patch_rect.height);

    for &line in clamped_lines {
        let (top_bg, bottom_bg, left_bg, right_bg) =
            sample_line_border_strips(frame, line, patch_rect);

        let edge_diff = rgb_distance(top_bg, bottom_bg).max(rgb_distance(left_bg, right_bg));
        let threshold = (22.0_f32 + edge_diff * 0.14).clamp(22.0, 42.0);
        let threshold_sq = threshold * threshold;

        let band_rect = pad_rect_clamped(line, BAND_PAD_PX, patch_rect);
        fill_rect_mask(&mut erase_band_mask, band_rect, patch_rect);

        let scan_rect = pad_rect_clamped(line, SCAN_PAD_PX, patch_rect);
        mark_rect_perimeter(&mut edge_seed_mask, line, patch_rect);
        mark_rect_perimeter(&mut edge_seed_mask, scan_rect, patch_rect);

        let lx0_f = line.x as f32;
        let ly0_f = line.y as f32;
        let lw_f = line.width as f32;
        let lh_f = line.height as f32;

        let sx1 = scan_rect.x.saturating_add(scan_rect.width).min(px1);
        let sy1 = scan_rect.y.saturating_add(scan_rect.height).min(py1);
        let frame_w = frame.width as usize;

        for fy in scan_rect.y..sy1 {
            let ty = ((fy as f32 + 0.5 - ly0_f) / lh_f).clamp(0.0, 1.0);
            let v_r = top_bg[0] * (1.0 - ty) + bottom_bg[0] * ty;
            let v_g = top_bg[1] * (1.0 - ty) + bottom_bg[1] * ty;
            let v_b = top_bg[2] * (1.0 - ty) + bottom_bg[2] * ty;

            let ly = (fy - py0) as usize;
            let row_frame_off = (fy as usize) * frame_w;
            let row_mask_off = ly * pw;

            for fx in scan_rect.x..sx1 {
                let tx = ((fx as f32 + 0.5 - lx0_f) / lw_f).clamp(0.0, 1.0);
                let h_r = left_bg[0] * (1.0 - tx) + right_bg[0] * tx;
                let h_g = left_bg[1] * (1.0 - tx) + right_bg[1] * tx;
                let h_b = left_bg[2] * (1.0 - tx) + right_bg[2] * tx;

                let bg_r = 0.55 * v_r + 0.45 * h_r;
                let bg_g = 0.55 * v_g + 0.45 * h_g;
                let bg_b = 0.55 * v_b + 0.45 * h_b;

                let idx = (row_frame_off + fx as usize) * 4;
                if let Some([r, g, b, _]) = frame.rgba.get(idx..idx + 4) {
                    let dr = f32::from(*r) - bg_r;
                    let dg = f32::from(*g) - bg_g;
                    let db = f32::from(*b) - bg_b;
                    if dr * dr + dg * dg + db * db > threshold_sq {
                        let lx = (fx - px0) as usize;
                        raw_core[row_mask_off + lx] = true;
                    }
                }
            }
        }
    }

    let core_mask = filter_hollow_border_components(&raw_core, &edge_seed_mask, pw, ph);
    let erase_mask = dilate_mask_clamped(&core_mask, &erase_band_mask, pw, ph);

    Some(ExtractedMasks {
        patch_rect,
        union_box,
        core_mask,
        erase_mask,
        erase_band_mask,
    })
}

/// Renders an inpainted backdrop patch using directional nearest-clean seeding and 60-iteration
/// SOR harmonic relaxation (`omega = 1.65`) inside `erase_mask`.
#[must_use]
pub fn render_erase_patch(
    frame: &CaptureFrame,
    lines: &[PhysicalRect],
) -> Option<(BackdropPatch, ExtractedMasks)> {
    let masks = extract_text_masks(frame, lines)?;
    let pw = masks.patch_rect.width as usize;
    let ph = masks.patch_rect.height as usize;
    let mut patch_rgba = crop_patch_rgba(frame, masks.patch_rect)?;
    let pixel_count = pw * ph;

    let mut work_r = vec![0.0_f32; pixel_count];
    let mut work_g = vec![0.0_f32; pixel_count];
    let mut work_b = vec![0.0_f32; pixel_count];
    for i in 0..pixel_count {
        let off = i * 4;
        work_r[i] = f32::from(patch_rgba[off]);
        work_g[i] = f32::from(patch_rgba[off + 1]);
        work_b[i] = f32::from(patch_rgba[off + 2]);
    }

    seed_directional_nearest_clean(
        &masks.erase_mask,
        pw,
        ph,
        &mut work_r,
        &mut work_g,
        &mut work_b,
    );
    sor_harmonic_inpaint(
        &masks.erase_mask,
        pw,
        ph,
        &mut work_r,
        &mut work_g,
        &mut work_b,
    );

    let mut feathered = feather_mask_two_pass(&masks.erase_mask, pw, ph);
    for (alpha, &is_core) in feathered.iter_mut().zip(masks.core_mask.iter()) {
        if is_core {
            *alpha = 1.0;
        }
    }

    for i in 0..pixel_count {
        let alpha = feathered[i];
        if alpha <= 0.0 {
            continue;
        }
        let off = i * 4;
        let inv = 1.0 - alpha;
        patch_rgba[off] = (f32::from(patch_rgba[off]) * inv + work_r[i] * alpha)
            .round()
            .clamp(0.0, 255.0) as u8;
        patch_rgba[off + 1] = (f32::from(patch_rgba[off + 1]) * inv + work_g[i] * alpha)
            .round()
            .clamp(0.0, 255.0) as u8;
        patch_rgba[off + 2] = (f32::from(patch_rgba[off + 2]) * inv + work_b[i] * alpha)
            .round()
            .clamp(0.0, 255.0) as u8;
    }

    let patch = BackdropPatch {
        rect: masks.patch_rect,
        width: masks.patch_rect.width,
        height: masks.patch_rect.height,
        rgba: patch_rgba,
    };
    Some((patch, masks))
}

/// Renders a frosted blur backdrop patch strictly confined inside `union_box` using a 3-pass
/// sliding-window separable box blur, 28% `border_bg` stabilization, and feathered compositing.
#[must_use]
pub fn render_blur_patch(
    frame: &CaptureFrame,
    lines: &[PhysicalRect],
    border_bg: [u8; 4],
) -> Option<(BackdropPatch, ExtractedMasks)> {
    let (clamped_lines, union_box, patch_rect) = prepare_geometry(frame, lines)?;
    let masks = extract_text_masks_with_geometry(frame, &clamped_lines, union_box, patch_rect)?;

    let avg_h =
        clamped_lines.iter().map(|l| l.height as f32).sum::<f32>() / clamped_lines.len() as f32;
    let radius = (avg_h * 0.30).round().clamp(8.0, 18.0) as usize;

    let uw = masks.union_box.width as usize;
    let uh = masks.union_box.height as usize;
    let u_len = uw.checked_mul(uh)?;

    let mut blur_rgb = vec![[0.0_f32; 3]; u_len];
    let frame_w = frame.width as usize;
    for uy in 0..uh {
        let fy = masks.union_box.y as usize + uy;
        let row_src = (fy * frame_w + masks.union_box.x as usize) * 4;
        let row_dst = uy * uw;
        for ux in 0..uw {
            let idx = row_src + ux * 4;
            if let Some([r, g, b, _]) = frame.rgba.get(idx..idx + 4) {
                blur_rgb[row_dst + ux] = [f32::from(*r), f32::from(*g), f32::from(*b)];
            }
        }
    }

    let mut temp_rgb = vec![[0.0_f32; 3]; u_len];
    let mut col_sums = vec![[0.0_f32; 3]; uw];
    for _ in 0..BLUR_PASSES {
        box_blur_horizontal(&blur_rgb, &mut temp_rgb, uw, uh, radius);
        box_blur_vertical(&temp_rgb, &mut blur_rgb, &mut col_sums, uw, uh, radius);
    }

    let keep_blur = 1.0 - BLUR_BORDER_BLEND;
    let bg_r = f32::from(border_bg[0]) * BLUR_BORDER_BLEND;
    let bg_g = f32::from(border_bg[1]) * BLUR_BORDER_BLEND;
    let bg_b = f32::from(border_bg[2]) * BLUR_BORDER_BLEND;
    for px in &mut blur_rgb {
        px[0] = (px[0] * keep_blur + bg_r).clamp(0.0, 255.0);
        px[1] = (px[1] * keep_blur + bg_g).clamp(0.0, 255.0);
        px[2] = (px[2] * keep_blur + bg_b).clamp(0.0, 255.0);
    }

    let pw = masks.patch_rect.width as usize;
    let ph = masks.patch_rect.height as usize;
    let feathered = feather_mask_two_pass(&masks.erase_band_mask, pw, ph);
    let mut patch_rgba = crop_patch_rgba(frame, masks.patch_rect)?;

    let offset_x = (masks.union_box.x - masks.patch_rect.x) as usize;
    let offset_y = (masks.union_box.y - masks.patch_rect.y) as usize;

    for uy in 0..uh {
        let py = offset_y + uy;
        for ux in 0..uw {
            let px = offset_x + ux;
            let alpha = feathered[py * pw + px];
            if alpha <= 0.0 {
                continue;
            }
            let inv = 1.0 - alpha;
            let dst = (py * pw + px) * 4;
            let blurred = blur_rgb[uy * uw + ux];
            patch_rgba[dst] = (f32::from(patch_rgba[dst]) * inv + blurred[0] * alpha)
                .round()
                .clamp(0.0, 255.0) as u8;
            patch_rgba[dst + 1] = (f32::from(patch_rgba[dst + 1]) * inv + blurred[1] * alpha)
                .round()
                .clamp(0.0, 255.0) as u8;
            patch_rgba[dst + 2] = (f32::from(patch_rgba[dst + 2]) * inv + blurred[2] * alpha)
                .round()
                .clamp(0.0, 255.0) as u8;
        }
    }

    let patch = BackdropPatch {
        rect: masks.patch_rect,
        width: masks.patch_rect.width,
        height: masks.patch_rect.height,
        rgba: patch_rgba,
    };
    Some((patch, masks))
}

fn prepare_geometry(
    frame: &CaptureFrame,
    lines: &[PhysicalRect],
) -> Option<(Vec<PhysicalRect>, PhysicalRect, PhysicalRect)> {
    if frame.width == 0 || frame.height == 0 {
        return None;
    }
    let expected = (frame.width as usize)
        .checked_mul(frame.height as usize)?
        .checked_mul(4)?;
    if frame.rgba.len() != expected {
        return None;
    }

    let clamped_lines: Vec<PhysicalRect> = lines
        .iter()
        .filter_map(|&line| clamp_rect(line, frame.width, frame.height))
        .collect();
    if clamped_lines.is_empty() {
        return None;
    }

    let mut ux0 = clamped_lines[0].x;
    let mut uy0 = clamped_lines[0].y;
    let mut ux1 = clamped_lines[0].x.saturating_add(clamped_lines[0].width);
    let mut uy1 = clamped_lines[0].y.saturating_add(clamped_lines[0].height);
    for line in &clamped_lines[1..] {
        ux0 = ux0.min(line.x);
        uy0 = uy0.min(line.y);
        ux1 = ux1.max(line.x.saturating_add(line.width));
        uy1 = uy1.max(line.y.saturating_add(line.height));
    }

    let union_box = PhysicalRect {
        x: ux0,
        y: uy0,
        width: ux1.saturating_sub(ux0),
        height: uy1.saturating_sub(uy0),
    };

    let px0 = ux0.saturating_sub(PATCH_PAD_PX);
    let py0 = uy0.saturating_sub(PATCH_PAD_PX);
    let px1 = ux1.saturating_add(PATCH_PAD_PX).min(frame.width);
    let py1 = uy1.saturating_add(PATCH_PAD_PX).min(frame.height);

    let patch_rect = PhysicalRect {
        x: px0,
        y: py0,
        width: px1.saturating_sub(px0),
        height: py1.saturating_sub(py0),
    };
    if union_box.is_empty() || patch_rect.is_empty() {
        return None;
    }

    Some((clamped_lines, union_box, patch_rect))
}

fn clamp_rect(rect: PhysicalRect, max_w: u32, max_h: u32) -> Option<PhysicalRect> {
    if rect.is_empty() || rect.x >= max_w || rect.y >= max_h {
        return None;
    }
    let x1 = rect.x.saturating_add(rect.width).min(max_w);
    let y1 = rect.y.saturating_add(rect.height).min(max_h);
    let width = x1.saturating_sub(rect.x);
    let height = y1.saturating_sub(rect.y);
    if width == 0 || height == 0 {
        None
    } else {
        Some(PhysicalRect {
            x: rect.x,
            y: rect.y,
            width,
            height,
        })
    }
}

fn pad_rect_clamped(rect: PhysicalRect, pad: u32, bounds: PhysicalRect) -> PhysicalRect {
    let bx1 = bounds.x.saturating_add(bounds.width);
    let by1 = bounds.y.saturating_add(bounds.height);
    let x0 = rect.x.saturating_sub(pad).max(bounds.x);
    let y0 = rect.y.saturating_sub(pad).max(bounds.y);
    let x1 = rect
        .x
        .saturating_add(rect.width)
        .saturating_add(pad)
        .min(bx1);
    let y1 = rect
        .y
        .saturating_add(rect.height)
        .saturating_add(pad)
        .min(by1);
    PhysicalRect {
        x: x0,
        y: y0,
        width: x1.saturating_sub(x0),
        height: y1.saturating_sub(y0),
    }
}

fn sample_line_border_strips(
    frame: &CaptureFrame,
    line: PhysicalRect,
    patch_rect: PhysicalRect,
) -> ([f32; 3], [f32; 3], [f32; 3], [f32; 3]) {
    let px0 = patch_rect.x;
    let py0 = patch_rect.y;
    let px1 = patch_rect.x.saturating_add(patch_rect.width);
    let py1 = patch_rect.y.saturating_add(patch_rect.height);

    let lx0 = line.x;
    let ly0 = line.y;
    let lx1 = line.x.saturating_add(line.width);
    let ly1 = line.y.saturating_add(line.height);

    let top = median_strip_rgb(
        frame,
        lx0,
        lx1,
        ly0.saturating_sub(STRIP_THICKNESS_PX).max(py0),
        ly0,
    );
    let bottom = median_strip_rgb(
        frame,
        lx0,
        lx1,
        ly1,
        ly1.saturating_add(STRIP_THICKNESS_PX).min(py1),
    );
    let left = median_strip_rgb(
        frame,
        lx0.saturating_sub(STRIP_THICKNESS_PX).max(px0),
        lx0,
        ly0,
        ly1,
    );
    let right = median_strip_rgb(
        frame,
        lx1,
        lx1.saturating_add(STRIP_THICKNESS_PX).min(px1),
        ly0,
        ly1,
    );

    let fallback = average_available_strips(&[top, bottom, left, right])
        .or_else(|| median_strip_rgb(frame, lx0, lx1, ly0, ly1))
        .unwrap_or([255.0, 255.0, 255.0]);

    (
        top.or(bottom).unwrap_or(fallback),
        bottom.or(top).unwrap_or(fallback),
        left.or(right).unwrap_or(fallback),
        right.or(left).unwrap_or(fallback),
    )
}

fn median_strip_rgb(frame: &CaptureFrame, x0: u32, x1: u32, y0: u32, y1: u32) -> Option<[f32; 3]> {
    if x0 >= x1 || y0 >= y1 {
        return None;
    }

    let mut hist_r = [0u32; 256];
    let mut hist_g = [0u32; 256];
    let mut hist_b = [0u32; 256];
    let mut count = 0u32;
    let frame_w = frame.width as usize;

    for y in y0..y1 {
        let row_off = (y as usize) * frame_w;
        for x in x0..x1 {
            let idx = (row_off + x as usize) * 4;
            if let Some([r, g, b, _]) = frame.rgba.get(idx..idx + 4) {
                hist_r[usize::from(*r)] = hist_r[usize::from(*r)].saturating_add(1);
                hist_g[usize::from(*g)] = hist_g[usize::from(*g)].saturating_add(1);
                hist_b[usize::from(*b)] = hist_b[usize::from(*b)].saturating_add(1);
                count = count.saturating_add(1);
            }
        }
    }

    if count == 0 {
        return None;
    }

    Some([
        f32::from(histogram_median(&hist_r, count)),
        f32::from(histogram_median(&hist_g, count)),
        f32::from(histogram_median(&hist_b, count)),
    ])
}

fn histogram_median(hist: &[u32; 256], total: u32) -> u8 {
    let target_lo = total.saturating_sub(1) / 2;
    let target_hi = total / 2;
    let mut cumulative = 0u32;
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

fn average_available_strips(strips: &[Option<[f32; 3]>]) -> Option<[f32; 3]> {
    let mut sum = [0.0_f32; 3];
    let mut n = 0_u32;
    for &s in strips {
        if let Some(rgb) = s {
            sum[0] += rgb[0];
            sum[1] += rgb[1];
            sum[2] += rgb[2];
            n += 1;
        }
    }
    if n == 0 {
        None
    } else {
        let inv = 1.0 / n as f32;
        Some([sum[0] * inv, sum[1] * inv, sum[2] * inv])
    }
}

fn rgb_distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dr = a[0] - b[0];
    let dg = a[1] - b[1];
    let db = a[2] - b[2];
    (dr * dr + dg * dg + db * db).sqrt()
}

fn fill_rect_mask(mask: &mut [bool], rect: PhysicalRect, patch_rect: PhysicalRect) {
    if rect.is_empty() {
        return;
    }
    let pw = patch_rect.width as usize;
    let x0 = rect.x.saturating_sub(patch_rect.x) as usize;
    let y0 = rect.y.saturating_sub(patch_rect.y) as usize;
    let x1 = rect
        .x
        .saturating_add(rect.width)
        .saturating_sub(patch_rect.x)
        .min(patch_rect.width) as usize;
    let y1 = rect
        .y
        .saturating_add(rect.height)
        .saturating_sub(patch_rect.y)
        .min(patch_rect.height) as usize;

    for y in y0..y1 {
        let row = y * pw;
        for x in x0..x1 {
            mask[row + x] = true;
        }
    }
}

fn mark_patch_perimeter(edge_mask: &mut [bool], pw: usize, ph: usize) {
    if pw == 0 || ph == 0 {
        return;
    }
    for x in 0..pw {
        edge_mask[x] = true;
        edge_mask[(ph - 1) * pw + x] = true;
    }
    for y in 0..ph {
        edge_mask[y * pw] = true;
        edge_mask[y * pw + (pw - 1)] = true;
    }
}

fn mark_rect_perimeter(edge_mask: &mut [bool], rect: PhysicalRect, patch_rect: PhysicalRect) {
    if rect.is_empty() {
        return;
    }
    let pw = patch_rect.width as usize;
    let x0 = rect.x.saturating_sub(patch_rect.x) as usize;
    let y0 = rect.y.saturating_sub(patch_rect.y) as usize;
    let x1 = rect
        .x
        .saturating_add(rect.width)
        .saturating_sub(patch_rect.x)
        .min(patch_rect.width) as usize;
    let y1 = rect
        .y
        .saturating_add(rect.height)
        .saturating_sub(patch_rect.y)
        .min(patch_rect.height) as usize;
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    for x in x0..x1 {
        edge_mask[y0 * pw + x] = true;
        edge_mask[(y1 - 1) * pw + x] = true;
    }
    for y in y0..y1 {
        edge_mask[y * pw + x0] = true;
        edge_mask[y * pw + (x1 - 1)] = true;
    }
}

fn filter_hollow_border_components(
    raw_core: &[bool],
    edge_seed_mask: &[bool],
    pw: usize,
    ph: usize,
) -> Vec<bool> {
    let mut filtered = raw_core.to_vec();
    let len = pw * ph;
    let mut visited = vec![false; len];
    let mut queue: VecDeque<usize> = VecDeque::new();
    let mut component: Vec<usize> = Vec::new();

    for start_idx in 0..len {
        if !raw_core[start_idx] || !edge_seed_mask[start_idx] || visited[start_idx] {
            continue;
        }

        visited[start_idx] = true;
        queue.push_back(start_idx);
        component.clear();

        let mut min_x = pw;
        let mut min_y = ph;
        let mut max_x = 0usize;
        let mut max_y = 0usize;

        while let Some(idx) = queue.pop_front() {
            component.push(idx);
            let cx = idx % pw;
            let cy = idx / pw;
            min_x = min_x.min(cx);
            max_x = max_x.max(cx);
            min_y = min_y.min(cy);
            max_y = max_y.max(cy);

            let y_lo = cy.saturating_sub(1);
            let y_hi = (cy + 1).min(ph - 1);
            let x_lo = cx.saturating_sub(1);
            let x_hi = (cx + 1).min(pw - 1);

            for ny in y_lo..=y_hi {
                let row = ny * pw;
                for nx in x_lo..=x_hi {
                    let nidx = row + nx;
                    if raw_core[nidx] && !visited[nidx] {
                        visited[nidx] = true;
                        queue.push_back(nidx);
                    }
                }
            }
        }

        let bbox_w = max_x.saturating_sub(min_x) + 1;
        let bbox_h = max_y.saturating_sub(min_y) + 1;
        let bbox_area = (bbox_w * bbox_h).max(1);
        let fill_density = component.len() as f32 / bbox_area as f32;

        if fill_density < HOLLOW_FRAME_MAX_FILL_DENSITY {
            for &idx in &component {
                filtered[idx] = false;
            }
        }
    }

    filtered
}

fn dilate_mask_clamped(
    core_mask: &[bool],
    erase_band_mask: &[bool],
    pw: usize,
    ph: usize,
) -> Vec<bool> {
    let mut dilated = vec![false; pw * ph];
    for y in 0..ph {
        let row = y * pw;
        for x in 0..pw {
            if !core_mask[row + x] {
                continue;
            }
            let y_lo = y.saturating_sub(DILATE_RADIUS as usize);
            let y_hi = (y + DILATE_RADIUS as usize).min(ph - 1);
            let x_lo = x.saturating_sub(DILATE_RADIUS as usize);
            let x_hi = (x + DILATE_RADIUS as usize).min(pw - 1);

            for ny in y_lo..=y_hi {
                let dy = ny as isize - y as isize;
                let n_row = ny * pw;
                for nx in x_lo..=x_hi {
                    let dx = nx as isize - x as isize;
                    if dx * dx + dy * dy <= DILATE_RADIUS_SQ {
                        let nidx = n_row + nx;
                        if erase_band_mask[nidx] {
                            dilated[nidx] = true;
                        }
                    }
                }
            }
        }
    }
    dilated
}

fn crop_patch_rgba(frame: &CaptureFrame, patch_rect: PhysicalRect) -> Option<Vec<u8>> {
    let pw = patch_rect.width as usize;
    let ph = patch_rect.height as usize;
    let byte_len = pw.checked_mul(ph)?.checked_mul(4)?;
    let mut out = Vec::with_capacity(byte_len);
    let frame_w = frame.width as usize;

    for py in 0..ph {
        let fy = patch_rect.y as usize + py;
        let start = (fy * frame_w + patch_rect.x as usize) * 4;
        let end = start + pw * 4;
        let row = frame.rgba.get(start..end)?;
        out.extend_from_slice(row);
    }

    Some(out)
}

fn seed_directional_nearest_clean(
    erase_mask: &[bool],
    pw: usize,
    ph: usize,
    work_r: &mut [f32],
    work_g: &mut [f32],
    work_b: &mut [f32],
) {
    let len = pw * ph;
    let mut accum_r = vec![0.0_f32; len];
    let mut accum_g = vec![0.0_f32; len];
    let mut accum_b = vec![0.0_f32; len];
    let mut accum_w = vec![0.0_f32; len];

    // Left -> Right pass
    for y in 0..ph {
        let row = y * pw;
        let mut last_clean: Option<(usize, [f32; 3])> = None;
        for x in 0..pw {
            let idx = row + x;
            if !erase_mask[idx] {
                last_clean = Some((x, [work_r[idx], work_g[idx], work_b[idx]]));
            } else if let Some((cx, rgb)) = last_clean {
                let w = 1.0 / (x - cx) as f32;
                accum_r[idx] += rgb[0] * w;
                accum_g[idx] += rgb[1] * w;
                accum_b[idx] += rgb[2] * w;
                accum_w[idx] += w;
            }
        }

        // Right -> Left pass
        last_clean = None;
        for x in (0..pw).rev() {
            let idx = row + x;
            if !erase_mask[idx] {
                last_clean = Some((x, [work_r[idx], work_g[idx], work_b[idx]]));
            } else if let Some((cx, rgb)) = last_clean {
                let w = 1.0 / (cx - x) as f32;
                accum_r[idx] += rgb[0] * w;
                accum_g[idx] += rgb[1] * w;
                accum_b[idx] += rgb[2] * w;
                accum_w[idx] += w;
            }
        }
    }

    // Top -> Bottom & Bottom -> Top passes
    for x in 0..pw {
        let mut last_clean: Option<(usize, [f32; 3])> = None;
        for y in 0..ph {
            let idx = y * pw + x;
            if !erase_mask[idx] {
                last_clean = Some((y, [work_r[idx], work_g[idx], work_b[idx]]));
            } else if let Some((cy, rgb)) = last_clean {
                let w = 1.0 / (y - cy) as f32;
                accum_r[idx] += rgb[0] * w;
                accum_g[idx] += rgb[1] * w;
                accum_b[idx] += rgb[2] * w;
                accum_w[idx] += w;
            }
        }

        last_clean = None;
        for y in (0..ph).rev() {
            let idx = y * pw + x;
            if !erase_mask[idx] {
                last_clean = Some((y, [work_r[idx], work_g[idx], work_b[idx]]));
            } else if let Some((cy, rgb)) = last_clean {
                let w = 1.0 / (cy - y) as f32;
                accum_r[idx] += rgb[0] * w;
                accum_g[idx] += rgb[1] * w;
                accum_b[idx] += rgb[2] * w;
                accum_w[idx] += w;
            }
        }
    }

    for i in 0..len {
        if erase_mask[i] && accum_w[i] > 0.0 {
            let inv = 1.0 / accum_w[i];
            work_r[i] = accum_r[i] * inv;
            work_g[i] = accum_g[i] * inv;
            work_b[i] = accum_b[i] * inv;
        }
    }
}

fn sor_harmonic_inpaint(
    erase_mask: &[bool],
    pw: usize,
    ph: usize,
    work_r: &mut [f32],
    work_g: &mut [f32],
    work_b: &mut [f32],
) {
    if pw == 0 || ph == 0 {
        return;
    }

    for _ in 0..SOR_ITERATIONS {
        for y in 0..ph {
            let row = y * pw;
            let has_up = y > 0;
            let has_down = y + 1 < ph;

            for x in 0..pw {
                let idx = row + x;
                if !erase_mask[idx] {
                    continue;
                }

                let mut sum_r = 0.0_f32;
                let mut sum_g = 0.0_f32;
                let mut sum_b = 0.0_f32;
                let mut count = 0_u32;

                if x > 0 {
                    let n = idx - 1;
                    sum_r += work_r[n];
                    sum_g += work_g[n];
                    sum_b += work_b[n];
                    count += 1;
                }
                if x + 1 < pw {
                    let n = idx + 1;
                    sum_r += work_r[n];
                    sum_g += work_g[n];
                    sum_b += work_b[n];
                    count += 1;
                }
                if has_up {
                    let n = idx - pw;
                    sum_r += work_r[n];
                    sum_g += work_g[n];
                    sum_b += work_b[n];
                    count += 1;
                }
                if has_down {
                    let n = idx + pw;
                    sum_r += work_r[n];
                    sum_g += work_g[n];
                    sum_b += work_b[n];
                    count += 1;
                }

                if count > 0 {
                    let inv = 1.0 / count as f32;
                    let avg_r = sum_r * inv;
                    let avg_g = sum_g * inv;
                    let avg_b = sum_b * inv;
                    work_r[idx] =
                        (work_r[idx] + SOR_OMEGA * (avg_r - work_r[idx])).clamp(0.0, 255.0);
                    work_g[idx] =
                        (work_g[idx] + SOR_OMEGA * (avg_g - work_g[idx])).clamp(0.0, 255.0);
                    work_b[idx] =
                        (work_b[idx] + SOR_OMEGA * (avg_b - work_b[idx])).clamp(0.0, 255.0);
                }
            }
        }
    }
}

trait BlurAccum: Copy {
    const ZERO: Self;
    fn add_assign(&mut self, rhs: Self);
    fn sub_assign(&mut self, rhs: Self);
    fn scaled(self, factor: f32) -> Self;
}

impl BlurAccum for f32 {
    const ZERO: Self = 0.0;

    fn add_assign(&mut self, rhs: Self) {
        *self += rhs;
    }

    fn sub_assign(&mut self, rhs: Self) {
        *self -= rhs;
    }

    fn scaled(self, factor: f32) -> Self {
        self * factor
    }
}

impl BlurAccum for [f32; 3] {
    const ZERO: Self = [0.0; 3];

    fn add_assign(&mut self, rhs: Self) {
        self[0] += rhs[0];
        self[1] += rhs[1];
        self[2] += rhs[2];
    }

    fn sub_assign(&mut self, rhs: Self) {
        self[0] -= rhs[0];
        self[1] -= rhs[1];
        self[2] -= rhs[2];
    }

    fn scaled(self, factor: f32) -> Self {
        [self[0] * factor, self[1] * factor, self[2] * factor]
    }
}

fn box_blur_horizontal<T: BlurAccum>(
    src: &[T],
    dst: &mut [T],
    width: usize,
    height: usize,
    radius: usize,
) {
    if width == 0 || height == 0 {
        return;
    }
    let hi0 = radius.min(width - 1);

    for y in 0..height {
        let row = y * width;
        let mut sum = T::ZERO;
        for k in 0..=hi0 {
            sum.add_assign(src[row + k]);
        }

        for x in 0..width {
            let lo = x.saturating_sub(radius);
            let hi = (x + radius).min(width - 1);
            dst[row + x] = sum.scaled(1.0 / (hi - lo + 1) as f32);

            if x + 1 < width {
                if x >= radius {
                    sum.sub_assign(src[row + x - radius]);
                }
                if x + 1 + radius < width {
                    sum.add_assign(src[row + x + 1 + radius]);
                }
            }
        }
    }
}

fn box_blur_vertical<T: BlurAccum>(
    src: &[T],
    dst: &mut [T],
    col_sums: &mut [T],
    width: usize,
    height: usize,
    radius: usize,
) {
    if width == 0 || height == 0 {
        return;
    }
    col_sums.fill(T::ZERO);
    let hi0 = radius.min(height - 1);

    for y in 0..=hi0 {
        let row = &src[y * width..(y + 1) * width];
        for (sum, &val) in col_sums.iter_mut().zip(row.iter()) {
            sum.add_assign(val);
        }
    }

    for y in 0..height {
        let lo = y.saturating_sub(radius);
        let hi = (y + radius).min(height - 1);
        let inv = 1.0 / (hi - lo + 1) as f32;
        let dst_row = &mut dst[y * width..(y + 1) * width];
        for (d, &sum) in dst_row.iter_mut().zip(col_sums.iter()) {
            *d = sum.scaled(inv);
        }

        if y + 1 < height {
            if y >= radius {
                let old_row = &src[(y - radius) * width..(y - radius + 1) * width];
                for (sum, &old) in col_sums.iter_mut().zip(old_row.iter()) {
                    sum.sub_assign(old);
                }
            }
            if y + 1 + radius < height {
                let add_row = &src[(y + 1 + radius) * width..(y + 2 + radius) * width];
                for (sum, &add) in col_sums.iter_mut().zip(add_row.iter()) {
                    sum.add_assign(add);
                }
            }
        }
    }
}

fn feather_mask_two_pass(mask: &[bool], width: usize, height: usize) -> Vec<f32> {
    let len = width * height;
    if len == 0 {
        return Vec::new();
    }

    let mut cur: Vec<f32> = mask.iter().map(|&b| if b { 1.0 } else { 0.0 }).collect();
    let mut temp = vec![0.0_f32; len];
    let mut col_sums = vec![0.0_f32; width];

    for _ in 0..FEATHER_PASSES {
        box_blur_horizontal(&cur, &mut temp, width, height, FEATHER_RADIUS);
        box_blur_vertical(
            &temp,
            &mut cur,
            &mut col_sums,
            width,
            height,
            FEATHER_RADIUS,
        );
    }

    cur
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bubbles::sample_bubble_background;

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

    fn sky_color_at(y: u32, height: u32) -> [u8; 4] {
        let t = y as f32 / height.saturating_sub(1).max(1) as f32;
        let r = (70.0 + 115.0 * t).round() as u8;
        let g = (125.0 + 85.0 * t).round() as u8;
        let b = (210.0 + 30.0 * t).round() as u8;
        [r, g, b, 255]
    }

    fn rgb_dist(a: [u8; 4], b: [u8; 4]) -> f32 {
        let dr = f32::from(a[0]) - f32::from(b[0]);
        let dg = f32::from(a[1]) - f32::from(b[1]);
        let db = f32::from(a[2]) - f32::from(b[2]);
        (dr * dr + dg * dg + db * db).sqrt()
    }

    fn relative_luminance(rgba: [u8; 4]) -> f32 {
        0.2126 * f32::from(rgba[0]) + 0.7152 * f32::from(rgba[1]) + 0.0722 * f32::from(rgba[2])
    }

    fn patch_px(patch: &BackdropPatch, fx: u32, fy: u32) -> Option<[u8; 4]> {
        if fx < patch.rect.x
            || fy < patch.rect.y
            || fx >= patch.rect.x + patch.width
            || fy >= patch.rect.y + patch.height
        {
            return None;
        }
        let lx = (fx - patch.rect.x) as usize;
        let ly = (fy - patch.rect.y) as usize;
        let idx = (ly * patch.width as usize + lx) * 4;
        let slice = patch.rgba.get(idx..idx + 4)?;
        Some([slice[0], slice[1], slice[2], slice[3]])
    }

    #[test]
    fn erase_patch_removes_dark_text_on_gradient_and_preserves_tall_sfx() -> Result<(), String> {
        let width = 260_u32;
        let height = 132_u32;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            let sky = sky_color_at(y, height);
            for _ in 0..width {
                rgba.extend_from_slice(&sky);
            }
        }
        let mut frame = CaptureFrame {
            width,
            height,
            scale_factor: 1.0,
            rgba,
        };

        let line = PhysicalRect {
            x: 32,
            y: 28,
            width: 196,
            height: 64,
        };

        // Draw tall bold SFX glyphs ("BOOOOM!!") touching both line top (y=28) and bottom (y=91),
        // with white outer rim and red inner core.
        let glyph_boxes = [
            PhysicalRect {
                x: 36,
                y: 28,
                width: 24,
                height: 64,
            }, // B
            PhysicalRect {
                x: 68,
                y: 28,
                width: 26,
                height: 64,
            }, // O
            PhysicalRect {
                x: 102,
                y: 28,
                width: 26,
                height: 64,
            }, // O
            PhysicalRect {
                x: 136,
                y: 28,
                width: 28,
                height: 64,
            }, // M
            PhysicalRect {
                x: 174,
                y: 28,
                width: 12,
                height: 64,
            }, // !
            PhysicalRect {
                x: 194,
                y: 28,
                width: 12,
                height: 64,
            }, // !
        ];

        let mut ink_pixels = Vec::new();
        for g in glyph_boxes {
            fill_rect(&mut frame, g, [255, 255, 255, 255]);
            let inner = PhysicalRect {
                x: g.x + 3,
                y: g.y + 3,
                width: g.width.saturating_sub(6),
                height: g.height.saturating_sub(6),
            };
            fill_rect(&mut frame, inner, [220, 38, 38, 255]);
            // Carve sky counter-hole in wide 'O' glyphs (still thick solid stroke, fill_density > 0.6)
            if g.width >= 26 && (g.x == 68 || g.x == 102) {
                let hole = PhysicalRect {
                    x: g.x + 9,
                    y: g.y + 12,
                    width: g.width - 18,
                    height: g.height - 24,
                };
                for hy in hole.y..hole.y + hole.height {
                    let sky = sky_color_at(hy, height);
                    for hx in hole.x..hole.x + hole.width {
                        set_px(&mut frame, hx, hy, sky);
                    }
                }
            }
            for y in g.y..g.y + g.height {
                for x in g.x..g.x + g.width {
                    if !(g.width >= 26
                        && (g.x == 68 || g.x == 102)
                        && x >= g.x + 9
                        && x < g.x + g.width - 9
                        && y >= g.y + 12
                        && y < g.y + g.height - 12)
                    {
                        ink_pixels.push((x, y));
                    }
                }
            }
        }

        // Also include dark regular text in a second line to verify dark ink removal on gradient.
        let dark_line = PhysicalRect {
            x: 40,
            y: 98,
            width: 120,
            height: 16,
        };
        for bar_x in [46_u32, 66, 86, 106, 126] {
            let bar = PhysicalRect {
                x: bar_x,
                y: 100,
                width: 6,
                height: 12,
            };
            fill_rect(&mut frame, bar, [20, 22, 28, 255]);
            for y in bar.y..bar.y + bar.height {
                for x in bar.x..bar.x + bar.width {
                    ink_pixels.push((x, y));
                }
            }
        }

        let (patch, masks) = render_erase_patch(&frame, &[line, dark_line])
            .ok_or_else(|| "render_erase_patch returned None".to_owned())?;

        // Tall SFX + dark ink must be preserved in core_mask (not dropped by BFS).
        let mut core_hits = 0usize;
        for &(x, y) in &ink_pixels {
            let lx = (x - masks.patch_rect.x) as usize;
            let ly = (y - masks.patch_rect.y) as usize;
            if masks.core_mask[ly * masks.patch_rect.width as usize + lx] {
                core_hits += 1;
            }
        }
        assert!(
            core_hits * 100 >= ink_pixels.len() * 90,
            "expected >=90% of SFX/ink pixels preserved in core_mask, got {core_hits}/{}",
            ink_pixels.len()
        );

        // Ink residual after harmonic SOR inpainting should closely match neighboring gradient sky.
        let mut total_residual = 0.0_f32;
        for &(x, y) in &ink_pixels {
            let out_px = patch_px(&patch, x, y)
                .ok_or_else(|| format!("missing output pixel at ({x}, {y})"))?;
            let expected_sky = sky_color_at(y, height);
            total_residual += rgb_dist(out_px, expected_sky);
        }
        let mean_residual = total_residual / ink_pixels.len() as f32;
        assert!(
            mean_residual < 24.0,
            "expected inpainted residual mean < 24.0 vs sky, got {mean_residual}"
        );

        Ok(())
    }

    #[test]
    fn blur_patch_confines_sampling_inside_dark_box_next_to_white_gutter() -> Result<(), String> {
        let width = 320_u32;
        let height = 180_u32;
        // White page (255, 255, 255)
        let mut frame = CaptureFrame {
            width,
            height,
            scale_factor: 1.0,
            rgba: [255_u8, 255, 255, 255].repeat((width * height) as usize),
        };

        // Dark #171F2C narration box
        let dark_box = PhysicalRect {
            x: 40,
            y: 40,
            width: 240,
            height: 100,
        };
        fill_rect(&mut frame, dark_box, [23, 31, 44, 255]);

        // White text inside dark box starting 2px from box edge (x=42, y=42)
        let line1 = PhysicalRect {
            x: 42,
            y: 42,
            width: 236,
            height: 28,
        };
        let line2 = PhysicalRect {
            x: 42,
            y: 78,
            width: 236,
            height: 28,
        };

        let mut text_pixels = Vec::new();
        for line in [line1, line2] {
            for gx in (line.x..line.x + line.width - 4).step_by(18) {
                let stroke = PhysicalRect {
                    x: gx,
                    y: line.y + 2,
                    width: 3,
                    height: line.height - 4,
                };
                fill_rect(&mut frame, stroke, [255, 255, 255, 255]);
                for y in stroke.y..stroke.y + stroke.height {
                    for x in stroke.x..stroke.x + stroke.width {
                        text_pixels.push((x, y));
                    }
                }
            }
        }

        let union = PhysicalRect {
            x: 42,
            y: 42,
            width: 236,
            height: 64,
        };
        let border_bg = sample_bubble_background(&frame, union);
        let (patch, masks) = render_blur_patch(&frame, &[line1, line2], border_bg)
            .ok_or_else(|| "render_blur_patch returned None".to_owned())?;
        assert_eq!(masks.union_box, union);

        // All output pixels inside union_box must remain dark (< 80 luminance — no white gutter bleed).
        for y in union.y..union.y + union.height {
            for x in union.x..union.x + union.width {
                let px = patch_px(&patch, x, y)
                    .ok_or_else(|| format!("missing blur pixel at ({x}, {y})"))?;
                let lum = relative_luminance(px);
                assert!(
                    lum < 80.0,
                    "white gutter bleed or unblurred peak at ({x}, {y}): lum={lum}"
                );
            }
        }

        // High-contrast white text edges must be strongly obscured.
        for &(x, y) in &text_pixels {
            let px = patch_px(&patch, x, y)
                .ok_or_else(|| format!("missing text pixel at ({x}, {y})"))?;
            let lum = relative_luminance(px);
            assert!(
                lum < 80.0,
                "original white text edge not obscured at ({x}, {y}): lum={lum}"
            );
        }

        // External white gutter pixels outside dark_box in patch_rect stay white (unmodified).
        let gutter_px = patch_px(&patch, masks.patch_rect.x + 2, masks.patch_rect.y + 2)
            .ok_or_else(|| "missing gutter pixel".to_owned())?;
        assert_eq!(gutter_px, [255, 255, 255, 255]);

        Ok(())
    }

    #[test]
    fn bfs_filter_drops_thin_hollow_box_border_touching_edges() -> Result<(), String> {
        let width = 200_u32;
        let height = 120_u32;
        let mut frame = CaptureFrame {
            width,
            height,
            scale_factor: 1.0,
            rgba: [255_u8, 255, 255, 255].repeat((width * height) as usize),
        };

        let line = PhysicalRect {
            x: 40,
            y: 24,
            width: 120,
            height: 56,
        };

        // 2px hollow frame around line perimeter: area ~ 688 / 6720 = 0.102 < 0.24
        fill_rect(
            &mut frame,
            PhysicalRect {
                x: 40,
                y: 24,
                width: 120,
                height: 2,
            },
            [20, 24, 32, 255],
        );
        fill_rect(
            &mut frame,
            PhysicalRect {
                x: 40,
                y: 78,
                width: 120,
                height: 2,
            },
            [20, 24, 32, 255],
        );
        fill_rect(
            &mut frame,
            PhysicalRect {
                x: 40,
                y: 24,
                width: 2,
                height: 56,
            },
            [20, 24, 32, 255],
        );
        fill_rect(
            &mut frame,
            PhysicalRect {
                x: 158,
                y: 24,
                width: 2,
                height: 56,
            },
            [20, 24, 32, 255],
        );

        // Interior solid text strokes (disconnected from hollow border)
        let interior = PhysicalRect {
            x: 84,
            y: 40,
            width: 32,
            height: 24,
        };
        fill_rect(&mut frame, interior, [20, 24, 32, 255]);

        let masks = extract_text_masks(&frame, &[line])
            .ok_or_else(|| "extract_text_masks returned None".to_owned())?;

        // Check hollow border pixels are excluded from core_mask.
        let pw = masks.patch_rect.width as usize;
        let is_core = |fx: u32, fy: u32| -> bool {
            let lx = (fx - masks.patch_rect.x) as usize;
            let ly = (fy - masks.patch_rect.y) as usize;
            masks.core_mask[ly * pw + lx]
        };

        for x in 40..160 {
            assert!(
                !is_core(x, 24) && !is_core(x, 79),
                "top/bottom hollow frame leaked into core_mask at x={x}"
            );
        }
        for y in 24..80 {
            assert!(
                !is_core(40, y) && !is_core(159, y),
                "left/right hollow frame leaked into core_mask at y={y}"
            );
        }

        // Interior text must still be preserved in core_mask.
        let mut interior_hits = 0usize;
        for y in interior.y..interior.y + interior.height {
            for x in interior.x..interior.x + interior.width {
                if is_core(x, y) {
                    interior_hits += 1;
                }
            }
        }
        assert_eq!(
            interior_hits,
            (interior.width * interior.height) as usize,
            "interior text was unexpectedly dropped"
        );

        Ok(())
    }

    #[test]
    fn guards_empty_invalid_and_frame_boundary_inputs() -> Result<(), String> {
        let empty_frame = CaptureFrame {
            width: 0,
            height: 0,
            scale_factor: 1.0,
            rgba: Vec::new(),
        };
        assert!(
            extract_text_masks(
                &empty_frame,
                &[PhysicalRect {
                    x: 0,
                    y: 0,
                    width: 10,
                    height: 10
                }]
            )
            .is_none()
        );

        let valid = CaptureFrame {
            width: 40,
            height: 24,
            scale_factor: 1.0,
            rgba: [255_u8, 255, 255, 255].repeat(40 * 24),
        };
        assert!(extract_text_masks(&valid, &[]).is_none());
        assert!(
            extract_text_masks(
                &valid,
                &[PhysicalRect {
                    x: 100,
                    y: 100,
                    width: 10,
                    height: 10
                }]
            )
            .is_none()
        );

        let edge_line = PhysicalRect {
            x: 0,
            y: 0,
            width: 60,
            height: 30,
        };
        let (erase_patch, masks) = render_erase_patch(&valid, &[edge_line])
            .ok_or_else(|| "edge erase failed".to_owned())?;
        assert_eq!(
            masks.union_box,
            PhysicalRect {
                x: 0,
                y: 0,
                width: 40,
                height: 24
            }
        );
        assert_eq!(erase_patch.rect, masks.patch_rect);
        assert_eq!(erase_patch.rgba.len(), 40 * 24 * 4);

        let (blur_patch, _) = render_blur_patch(&valid, &[edge_line], [255, 255, 255, 255])
            .ok_or_else(|| "edge blur failed".to_owned())?;
        assert_eq!(blur_patch.rgba.len(), 40 * 24 * 4);

        Ok(())
    }
}
