//! The synthetic reel's picture (developer-only, `XREVEAL_SYNTH=1`, not part of any release
//! path): one shared renderer for both OSes' synth sources, so the Mac and the PC measure the
//! same frames. Nothing here touches an OS — pure bytes in, NV12 out.

/// The reel presents at a TRUE 30 fps (one slot per content frame), mirroring the harness's
/// reel-30.mp4: frame generation then has real work (fill 30 -> 60), and the 60 fps capture
/// can see the generated intermediates. A duplicated 60 fps feed would make the input claim
/// the target already and every interpolation an identity. `XREVEAL_SYNTH_FPS` overrides it
/// for measurement — 60 fps content is the prototype's binding go/no-go case (#302).
pub fn fps() -> f64 {
    std::env::var("XREVEAL_SYNTH_FPS").ok().and_then(|v| v.parse().ok()).filter(|f| *f > 0.0).unwrap_or(30.0)
}

pub const WIDTH: usize = 1280;
pub const HEIGHT: usize = 720;
/// NV12: the Y plane, then the interleaved UV plane at half resolution.
pub const Y_LEN: usize = WIDTH * HEIGHT;
pub const FRAME_BYTES: usize = Y_LEN + Y_LEN / 2;
/// The picture is 64 s of content, then it loops.
pub const LOOP_S: f64 = 64.0;

/// Renders content frame `n` (one slot per content frame at `fps`) into `out` as NV12.
pub fn render_content(n: u64, fps: f64, out: &mut [u8]) {
    let (y, uv) = out.split_at_mut(Y_LEN);
    let t = (n as f64 / fps) % LOOP_S; // content time, seconds
    let content_frame = n as i64;

    // The picture is quantised to content frames; with generation on, the frame generator
    // fills the gap between consecutive content frames with interpolation intermediates.
    match t {
        // 0-4 s: warm-up, a static vertical gradient.
        t if t < 4.0 => {
            for (row, row_bytes) in y.as_chunks_mut::<WIDTH>().0.iter_mut().enumerate() {
                row_bytes.fill((16 + (row * 219 / HEIGHT) as i32) as u8);
            }
            uv.fill(128);
        }
        // 4-19 s: the ping-pong grating pan (200/900/1500 px per content second).
        t if t < 19.0 => {
            let s = t - 4.0;
            grating_pan(y, uv, 200.0 * s + 700.0 * (s - 5.0).max(0.0) + 300.0 * (s - 10.0).max(0.0));
        }
        // 19-29 s: slow pan under the HUD, with live stepping elements.
        t if t < 29.0 => {
            grating_pan(y, uv, 120.0 * (t - 19.0));
            draw_rect(y, 36, 36, 366, 84, 235);
            draw_rect(y, 1100, 40, 1240, 76, 235);
            draw_rect(y, 34, 682, 394, 708, 235);
            draw_rect(y, 44, 44, 356, 76, 235);
            let dot = 1108 + 13 * content_frame.rem_euclid(10);
            draw_rect(y, dot as u32, 58, (dot + 9) as u32, 68, 235);
            let bar = (12 * content_frame.rem_euclid(30)).min(348);
            draw_rect(y, 38, 686, (38 + bar) as u32, 704, 232);
        }
        // 29-34 s: five 1 s scenes, hard cuts between them.
        t if t < 34.0 => {
            let scene = (t - 29.0) as usize % 5;
            let (v, c) = match scene {
                0 => (64u8, 110u8),
                1 => (30, 128),
                2 => (16, 128),
                3 => (110, 120),
                _ => (45, 105),
            };
            y.fill(v);
            uv.fill(c);
            if scene == 0 {
                draw_rect(y, 600, 320, 680, 400, 235);
            }
        }
        // 34-49 s: vertical scroll + per-content-frame flicker.
        t if t < 49.0 => {
            grating_scroll(y, uv, 240.0 * (t - 34.0));
            let flick = if content_frame.rem_euclid(2) == 0 { 3 } else { -3 };
            shift_luma(y, flick);
        }
        // 49-64 s: reverse pan, flashes every 2 s, solid frames at 57/60/63.
        _ => {
            grating_pan_reverse(y, uv, 300.0 * (t - 49.0));
            if (t.floor() as i64).rem_euclid(2) == 0 {
                shift_luma(y, 30);
            }
            if (57.0..58.0).contains(&t) {
                y.fill(42);
                uv.fill(128);
            } else if (60.0..61.0).contains(&t) {
                y.fill(95);
                uv.fill(128);
            } else if (63.0..64.0).contains(&t) {
                y.fill(80);
                uv.fill(128);
            }
        }
    }
}

/// The mixed-frequency grating, offset `d` px through a 3840 px ping-pong strip. Luma only;
/// chroma stays neutral.
fn grating_pan(y: &mut [u8], uv: &mut [u8], d: f64) {
    let off = triangle(d, 3840.0) as f32;
    // Per-x: the x-only terms (fine 7 px grating only in every third 640 px zone).
    let mut cx = [0f32; WIDTH];
    for (i, c) in cx.iter_mut().enumerate() {
        let x = i as f32 + off;
        *c = 46.0 * (std::f32::consts::TAU * x / 16.0).sin()
            + 34.0 * (std::f32::consts::TAU * x / 97.0).sin()
            + (((x as i64 / 640).rem_euclid(3) == 0) as i32 as f32) * 18.0 * (std::f32::consts::TAU * x / 7.0).sin();
    }
    for (row, row_bytes) in y.as_chunks_mut::<WIDTH>().0.iter_mut().enumerate() {
        let s = (std::f32::consts::TAU * row as f32 / 131.0).sin() * 0.25 + 0.75; // y shading
        for (col, b) in row_bytes.iter_mut().enumerate() {
            *b = clamp_luma(112.0 + cx[col] * s);
        }
    }
    uv.fill(128);
}

/// The tall strip scrolled vertically: vertical gratings plus a 2 px checkerboard patch.
fn grating_scroll(y: &mut [u8], uv: &mut [u8], d: f64) {
    let off = triangle(d, 1440.0);
    for (row, row_bytes) in y.as_chunks_mut::<WIDTH>().0.iter_mut().enumerate() {
        let sy = row as f64 + off;
        let base = 118.0 + 40.0 * (std::f64::consts::TAU * sy / 23.0).sin();
        let fine = 26.0 * (std::f64::consts::TAU * sy / 61.0).sin();
        for (col, b) in row_bytes.iter_mut().enumerate() {
            let x = col as f64;
            let mut v = base + fine * (std::f64::consts::TAU * x / 89.0).sin();
            if (80.0..400.0).contains(&x) && (80.0..400.0).contains(&(sy % 2160.0)) {
                v = if ((x as i64 / 4 + sy as i64 / 4).rem_euclid(2)) == 0 { 200.0 } else { 40.0 };
            }
            *b = clamp_luma(v as f32);
        }
    }
    uv.fill(128);
}

/// The grating panning the other way (the strip runs right to left).
fn grating_pan_reverse(y: &mut [u8], uv: &mut [u8], d: f64) {
    let off = 3840.0 - triangle(d, 3840.0);
    let mut cx = [0f32; WIDTH];
    for (i, c) in cx.iter_mut().enumerate() {
        let x = i as f32 + off as f32;
        *c = 46.0 * (std::f32::consts::TAU * x / 16.0).sin()
            + (((x as i64 / 640).rem_euclid(3) == 0) as i32 as f32) * 18.0 * (std::f32::consts::TAU * x / 7.0).sin();
    }
    for (row, row_bytes) in y.as_chunks_mut::<WIDTH>().0.iter_mut().enumerate() {
        let s = (std::f32::consts::TAU * row as f32 / 131.0).sin() * 0.25 + 0.75;
        for (col, b) in row_bytes.iter_mut().enumerate() {
            *b = clamp_luma(112.0 + cx[col] * s);
        }
    }
    uv.fill(128);
}

/// Triangle wave in [0, p): the smooth ping-pong of distance `d`.
fn triangle(d: f64, p: f64) -> f64 {
    let m = d % (2.0 * p);
    if m <= p {
        m
    } else {
        2.0 * p - m
    }
}

fn clamp_luma(v: f32) -> u8 {
    v.round().clamp(16.0, 235.0) as u8
}

/// Fills an inclusive-exclusive rectangle on the Y plane (chroma stays neutral: white).
fn draw_rect(y: &mut [u8], x1: u32, y1: u32, x2: u32, y2: u32, v: u8) {
    for row in y1..y2.min(HEIGHT as u32) {
        let base = row as usize * WIDTH;
        for col in x1..x2.min(WIDTH as u32) {
            y[base + col as usize] = v;
        }
    }
}

/// Shifts every luma value by `d`, clamped to limited range.
fn shift_luma(y: &mut [u8], d: i32) {
    for b in y.iter_mut() {
        *b = ((*b as i32) + d).clamp(16, 235) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warmup_is_a_rising_gradient_with_neutral_chroma() {
        let mut frame = vec![0u8; FRAME_BYTES];
        render_content(0, 30.0, &mut frame);
        let (y, uv) = frame.split_at(Y_LEN);
        assert_eq!(y[0], 16);
        assert!(y[Y_LEN - WIDTH] > y[0], "the gradient rises downward");
        assert!(uv.iter().all(|&c| c == 128));
    }

    #[test]
    fn the_hud_segment_draws_white_boxes_over_the_pan() {
        let n = 30.0 * 20.0f64; // t = 20 s: in the 19-29 s HUD segment
        let mut frame = vec![0u8; FRAME_BYTES];
        render_content(n as u64, 30.0, &mut frame);
        let (y, _) = frame.split_at(Y_LEN);
        assert_eq!(y[40 * WIDTH + 40], 235, "the HUD box at (40,40)");
    }

    #[test]
    fn fps_override_takes_any_positive_rate() {
        // SAFETY: tests here are the only readers of this variable in the suite.
        unsafe {
            std::env::set_var("XREVEAL_SYNTH_FPS", "60");
        }
        assert_eq!(fps(), 60.0);
        // SAFETY: as above.
        unsafe {
            std::env::remove_var("XREVEAL_SYNTH_FPS");
        }
        assert_eq!(fps(), 30.0);
    }
}
