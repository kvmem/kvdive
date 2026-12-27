//! Pure-Rust premultiplied-BGRA analytical SDF canvas for aesthetic native HUD,
//! expanding click-ripple halos, and translucent active-control edge auras.
//! Compiles on all platforms (pure math) so rendering primitives are unit-tested everywhere.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub const fn with_alpha(self, a: u8) -> Self {
        Self {
            r: self.r,
            g: self.g,
            b: self.b,
            a,
        }
    }
}

/// Cohesive dark-glass semantic accent palette (muted, crisp, Linear/macOS inspired).
pub fn state_accent(state: &str) -> Rgba {
    match state {
        "listening" | "preview" => Rgba::new(56, 189, 248, 255), // Sky Cyan #38BDF8
        "transcribing" => Rgba::new(251, 191, 36, 255),          // Warm Amber #FBBF24
        "thinking" => Rgba::new(167, 139, 250, 255),             // Soft Violet #A78BFA
        "acting" => Rgba::new(96, 165, 250, 255),                // Electric Blue #60A5FA
        "confirm" | "takeover" => Rgba::new(251, 146, 60, 255),  // Warm Orange #FB923C
        "muted" | "standby" => Rgba::new(148, 163, 184, 255),    // Cool Slate #94A3B8
        "error" => Rgba::new(251, 113, 133, 255),                // Coral Rose #FB7185
        _ => Rgba::new(52, 211, 153, 255),                       // Emerald Mint #34D399
    }
}

/// Premultiplied BGRA top-down offscreen pixel buffer suitable for `UpdateLayeredWindow`.
pub struct Canvas {
    pub width: i32,
    pub height: i32,
    /// Little-endian 0xAARRGGBB (in memory bytes: [B, G, R, A]), premultiplied by alpha.
    pub pixels: Vec<u32>,
}

impl Canvas {
    pub fn new(width: i32, height: i32) -> Self {
        let w = width.max(1);
        let h = height.max(1);
        Self {
            width: w,
            height: h,
            pixels: vec![0u32; (w as usize) * (h as usize)],
        }
    }

    pub fn clear(&mut self) {
        self.pixels.fill(0);
    }

    /// Blend straight-alpha `(r, g, b, a)` over the existing premultiplied pixel at `(x, y)`.
    #[inline]
    pub fn blend_pixel(&mut self, x: i32, y: i32, c: Rgba) {
        if c.a == 0 || x < 0 || y < 0 || x >= self.width || y >= self.height {
            return;
        }
        let idx = (y as usize) * (self.width as usize) + (x as usize);
        let sa = c.a as u32;
        let sr = (c.r as u32 * sa + 127) / 255;
        let sg = (c.g as u32 * sa + 127) / 255;
        let sb = (c.b as u32 * sa + 127) / 255;
        if sa == 255 {
            self.pixels[idx] = (255u32 << 24) | (sr << 16) | (sg << 8) | sb;
            return;
        }
        let dst = self.pixels[idx];
        let inv = 255 - sa;
        let da = (dst >> 24) & 0xFF;
        let dr = (dst >> 16) & 0xFF;
        let dg = (dst >> 8) & 0xFF;
        let db = dst & 0xFF;

        let oa = (sa + (da * inv + 127) / 255).min(255);
        let or = (sr + (dr * inv + 127) / 255).min(oa);
        let og = (sg + (dg * inv + 127) / 255).min(oa);
        let ob = (sb + (db * inv + 127) / 255).min(oa);
        self.pixels[idx] = (oa << 24) | (or << 16) | (og << 8) | ob;
    }

    /// Analytical signed distance to an axis-aligned rounded rectangle (negative inside).
    #[inline]
    fn sd_round_rect(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
        let qx = (px - cx).abs() - (hx - r);
        let qy = (py - cy).abs() - (hy - r);
        let out_d = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
        let in_d = qx.max(qy).min(0.0);
        out_d + in_d - r
    }

    /// Draw a smooth anti-aliased rounded glass card with vertical gradient, soft drop shadow,
    /// top specular sheen, hairline border, and subtle radial accent aura near the status dot.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_glass_card(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        shadow_spread: f32,
        accent: Rgba,
        glow_cx: f32,
        glow_cy: f32,
        glow_radius: f32,
        glow_strength: f32,
    ) {
        let cx = x + w * 0.5;
        let cy = y + h * 0.5;
        let hx = w * 0.5;
        let hy = h * 0.5;
        let r = radius.min(hx).min(hy).max(1.0);

        let pad = shadow_spread.ceil() as i32 + 2;
        let x0 = ((x as i32) - pad).max(0);
        let y0 = ((y as i32) - pad).max(0);
        let x1 = (((x + w).ceil() as i32) + pad).min(self.width);
        let y1 = (((y + h).ceil() as i32) + pad + 4).min(self.height);

        for py_i in y0..y1 {
            let py = py_i as f32 + 0.5;
            let ty = ((py - y) / h.max(1.0)).clamp(0.0, 1.0);
            for px_i in x0..x1 {
                let px = px_i as f32 + 0.5;
                // Soft downward-offset shadow
                if shadow_spread > 0.5 {
                    let sd_sh = Self::sd_round_rect(px, py - 3.0, cx, cy, hx, hy, r);
                    if sd_sh > -1.0 && sd_sh < shadow_spread {
                        let t = (1.0 - (sd_sh.max(0.0) / shadow_spread)).clamp(0.0, 1.0);
                        let sh_a = (t * t * 92.0).round() as u8;
                        if sh_a > 0 {
                            self.blend_pixel(px_i, py_i, Rgba::new(2, 4, 10, sh_a));
                        }
                    }
                }

                let sd = Self::sd_round_rect(px, py, cx, cy, hx, hy, r);
                if sd >= 0.8 {
                    continue;
                }
                let fill_cov = (0.5 - sd).clamp(0.0, 1.0);
                if fill_cov > 0.0 {
                    // Obsidian vertical gradient (#171D2A -> #0D1119)
                    let base_r = 23.0 * (1.0 - ty) + 13.0 * ty;
                    let base_g = 29.0 * (1.0 - ty) + 17.0 * ty;
                    let base_b = 42.0 * (1.0 - ty) + 25.0 * ty;

                    // Subtle top-left accent bloom
                    let dx = px - glow_cx;
                    let dy = py - glow_cy;
                    let gd = (dx * dx + dy * dy).sqrt();
                    let gt = (1.0 - gd / glow_radius.max(1.0)).clamp(0.0, 1.0);
                    let bloom = gt * gt * glow_strength;

                    let fr = (base_r + (accent.r as f32 - base_r) * bloom).clamp(0.0, 255.0) as u8;
                    let fg = (base_g + (accent.g as f32 - base_g) * bloom).clamp(0.0, 255.0) as u8;
                    let fb = (base_b + (accent.b as f32 - base_b) * bloom).clamp(0.0, 255.0) as u8;
                    let fa = (238.0 * fill_cov).round() as u8;
                    self.blend_pixel(px_i, py_i, Rgba::new(fr, fg, fb, fa));
                }

                // Hairline glass rim highlight (1.1px stroke inside perimeter)
                if (-1.6..=0.6).contains(&sd) {
                    let ring_d = (sd + 0.55).abs();
                    let ring_cov = (1.0 - ring_d / 0.95).clamp(0.0, 1.0);
                    if ring_cov > 0.0 {
                        // Subtle brighter top rim for realistic glass bevel
                        let top_boost = (1.0 - ty * 2.5).clamp(0.0, 1.0);
                        let rim_a = ((28.0 + 24.0 * top_boost) * ring_cov).round() as u8;
                        let rim_r = (210.0 + (accent.r as f32 - 210.0) * 0.25) as u8;
                        let rim_g = (220.0 + (accent.g as f32 - 220.0) * 0.25) as u8;
                        let rim_b = (238.0 + (accent.b as f32 - 238.0) * 0.25) as u8;
                        self.blend_pixel(px_i, py_i, Rgba::new(rim_r, rim_g, rim_b, rim_a));
                    }
                }
            }
        }
    }

    /// Draw a filled anti-aliased rounded rectangle (pills, active step row, dividers).
    #[allow(clippy::too_many_arguments)]
    pub fn fill_round_rect(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        color: Rgba,
        border: Option<Rgba>,
    ) {
        if w <= 0.5 || h <= 0.5 {
            return;
        }
        let cx = x + w * 0.5;
        let cy = y + h * 0.5;
        let hx = w * 0.5;
        let hy = h * 0.5;
        let r = radius.min(hx).min(hy).max(0.5);

        let x0 = (x.floor() as i32 - 1).max(0);
        let y0 = (y.floor() as i32 - 1).max(0);
        let x1 = ((x + w).ceil() as i32 + 1).min(self.width);
        let y1 = ((y + h).ceil() as i32 + 1).min(self.height);

        for py_i in y0..y1 {
            let py = py_i as f32 + 0.5;
            for px_i in x0..x1 {
                let px = px_i as f32 + 0.5;
                let sd = Self::sd_round_rect(px, py, cx, cy, hx, hy, r);
                if sd >= 0.8 {
                    continue;
                }
                let cov = (0.5 - sd).clamp(0.0, 1.0);
                if cov > 0.0 && color.a > 0 {
                    let a = ((color.a as f32) * cov).round() as u8;
                    self.blend_pixel(px_i, py_i, color.with_alpha(a));
                }
                if let Some(bc) = border {
                    if (-1.5..=0.5).contains(&sd) && bc.a > 0 {
                        let ring = (1.0 - (sd + 0.5).abs() / 0.85).clamp(0.0, 1.0);
                        let ba = ((bc.a as f32) * ring).round() as u8;
                        self.blend_pixel(px_i, py_i, bc.with_alpha(ba));
                    }
                }
            }
        }
    }

    /// Draw a smooth anti-aliased glowing status circle with soft radial aura.
    pub fn draw_glow_dot(
        &mut self,
        cx: f32,
        cy: f32,
        core_r: f32,
        aura_r: f32,
        color: Rgba,
        aura_strength: f32,
    ) {
        let bound = aura_r.max(core_r + 2.0).ceil() as i32 + 1;
        let x0 = (cx as i32 - bound).max(0);
        let y0 = (cy as i32 - bound).max(0);
        let x1 = (cx as i32 + bound).min(self.width);
        let y1 = (cy as i32 + bound).min(self.height);
        for py_i in y0..y1 {
            let dy = (py_i as f32 + 0.5) - cy;
            for px_i in x0..x1 {
                let dx = (px_i as f32 + 0.5) - cx;
                let d = (dx * dx + dy * dy).sqrt();
                if d < aura_r && aura_strength > 0.0 {
                    let t = (1.0 - d / aura_r).clamp(0.0, 1.0);
                    let a = (t * t * 145.0 * aura_strength).round().min(255.0) as u8;
                    if a > 0 {
                        self.blend_pixel(px_i, py_i, color.with_alpha(a));
                    }
                }
                if d < core_r + 1.0 {
                    let cov = (core_r + 0.5 - d).clamp(0.0, 1.0);
                    let a = ((color.a as f32) * cov).round() as u8;
                    if a > 0 {
                        self.blend_pixel(px_i, py_i, color.with_alpha(a));
                    }
                }
            }
        }
    }

    /// Draw a silky anti-aliased expanding ripple ring (for click-point / UIA target halo).
    pub fn draw_ripple_ring(&mut self, cx: f32, cy: f32, radius: f32, thickness: f32, color: Rgba) {
        if color.a == 0 || radius <= 0.5 {
            return;
        }
        let half_t = thickness * 0.5;
        let bound = (radius + half_t + 3.0).ceil() as i32;
        let x0 = (cx as i32 - bound).max(0);
        let y0 = (cy as i32 - bound).max(0);
        let x1 = (cx as i32 + bound).min(self.width);
        let y1 = (cy as i32 + bound).min(self.height);
        for py_i in y0..y1 {
            let dy = (py_i as f32 + 0.5) - cy;
            for px_i in x0..x1 {
                let dx = (px_i as f32 + 0.5) - cx;
                let d = (dx * dx + dy * dy).sqrt();
                let dist_ring = (d - radius).abs();
                if dist_ring < half_t + 1.2 {
                    let cov = (half_t + 0.6 - dist_ring).clamp(0.0, 1.0);
                    let a = ((color.a as f32) * cov).round() as u8;
                    if a > 0 {
                        self.blend_pixel(px_i, py_i, color.with_alpha(a));
                    }
                }
            }
        }
    }

    /// Draw a glowing hollow rounded target highlight box (for UIA buttons/inputs).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_target_box(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        stroke: f32,
        color: Rgba,
    ) {
        if color.a == 0 || w < 4.0 || h < 4.0 {
            return;
        }
        let cx = x + w * 0.5;
        let cy = y + h * 0.5;
        let hx = w * 0.5;
        let hy = h * 0.5;
        let r = radius.min(hx).min(hy).max(2.0);
        let half_s = stroke * 0.5;
        let pad = (half_s + 5.0).ceil() as i32;
        let x0 = (x.floor() as i32 - pad).max(0);
        let y0 = (y.floor() as i32 - pad).max(0);
        let x1 = ((x + w).ceil() as i32 + pad).min(self.width);
        let y1 = ((y + h).ceil() as i32 + pad).min(self.height);

        for py_i in y0..y1 {
            let py = py_i as f32 + 0.5;
            for px_i in x0..x1 {
                let px = px_i as f32 + 0.5;
                let sd = Self::sd_round_rect(px, py, cx, cy, hx, hy, r);
                // Soft inner tint
                if sd < 0.0 {
                    let tint_a = ((color.a as f32) * 0.10).round() as u8;
                    if tint_a > 0 {
                        self.blend_pixel(px_i, py_i, color.with_alpha(tint_a));
                    }
                }
                let ad = sd.abs();
                // Soft outer glow + crisp stroke
                if ad < half_s + 4.0 {
                    let glow = (1.0 - ad / (half_s + 4.0)).clamp(0.0, 1.0);
                    let ga = ((color.a as f32) * glow * glow * 0.35).round() as u8;
                    if ga > 0 {
                        self.blend_pixel(px_i, py_i, color.with_alpha(ga));
                    }
                    let cov = (half_s + 0.6 - ad).clamp(0.0, 1.0);
                    let sa = ((color.a as f32) * cov).round() as u8;
                    if sa > 0 {
                        self.blend_pixel(px_i, py_i, color.with_alpha(sa));
                    }
                }
            }
        }
    }

    /// Fill an edge-aura strip whose alpha fades smoothly inward from the screen rim.
    /// `edge`: 0 = top, 1 = bottom, 2 = left, 3 = right.
    pub fn draw_edge_aura(&mut self, edge: u8, accent: Rgba, intensity: f32) {
        self.clear();
        let inten = intensity.clamp(0.0, 1.0);
        if inten <= 0.01 {
            return;
        }
        let w = self.width;
        let h = self.height;
        for y in 0..h {
            for x in 0..w {
                let d_norm = match edge {
                    0 => y as f32 / (h.max(1) as f32),
                    1 => (h - 1 - y) as f32 / (h.max(1) as f32),
                    2 => x as f32 / (w.max(1) as f32),
                    _ => (w - 1 - x) as f32 / (w.max(1) as f32),
                };
                // Crisp 2px outer rim + soft exponential inward fade
                let rim = if d_norm < 0.22 { 1.0 } else { 0.0 };
                let glow = (1.0 - d_norm).clamp(0.0, 1.0).powf(2.4);
                let alpha_f = (rim * 165.0 + glow * 80.0).min(195.0) * inten;
                let a = alpha_f.round().clamp(0.0, 255.0) as u8;
                if a > 0 {
                    self.blend_pixel(x, y, accent.with_alpha(a));
                }
            }
        }
    }

    /// Alpha-composite a horizontal slice `[src_y .. src_y + view_h]` of a premultiplied-BGRA
    /// `src` canvas onto `self` at `(dst_x, dst_y)` using exact Porter-Duff source-over blending.
    pub fn blit_premultiplied_subrect(
        &mut self,
        src: &Canvas,
        src_y: i32,
        dst_x: i32,
        dst_y: i32,
        view_h: i32,
    ) {
        if view_h <= 0 || src.width <= 0 || src.height <= 0 {
            return;
        }
        let copy_w = src.width.min(self.width - dst_x);
        if copy_w <= 0 {
            return;
        }
        for row in 0..view_h {
            let sy = src_y + row;
            let dy = dst_y + row;
            if sy < 0 || sy >= src.height || dy < 0 || dy >= self.height {
                continue;
            }
            let s_off = (sy as usize) * (src.width as usize);
            let d_off = (dy as usize) * (self.width as usize);
            for col in 0..copy_w {
                let dx = dst_x + col;
                if dx < 0 || dx >= self.width {
                    continue;
                }
                let spx = src.pixels[s_off + col as usize];
                let sa = (spx >> 24) & 0xFF;
                if sa == 0 {
                    continue;
                }
                if sa == 255 {
                    self.pixels[d_off + dx as usize] = spx;
                    continue;
                }
                let sr = (spx >> 16) & 0xFF;
                let sg = (spx >> 8) & 0xFF;
                let sb = spx & 0xFF;
                let dpx = self.pixels[d_off + dx as usize];
                let inv = 255 - sa;
                let da = (dpx >> 24) & 0xFF;
                let dr = (dpx >> 16) & 0xFF;
                let dg = (dpx >> 8) & 0xFF;
                let db = dpx & 0xFF;
                let oa = (sa + (da * inv + 127) / 255).min(255);
                let or = (sr + (dr * inv + 127) / 255).min(oa);
                let og = (sg + (dg * inv + 127) / 255).min(oa);
                let ob = (sb + (db * inv + 127) / 255).min(oa);
                self.pixels[d_off + dx as usize] = (oa << 24) | (or << 16) | (og << 8) | ob;
            }
        }
    }

    /// Composite grayscale anti-aliased text mask (`scratch_bgra` rendered white-on-black)
    /// into this premultiplied canvas with the desired text color.
    pub fn composite_text_mask(
        &mut self,
        scratch_bgra: &[u32],
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        color: Rgba,
    ) {
        if color.a == 0 {
            return;
        }
        let cx0 = x0.max(0).min(self.width);
        let cy0 = y0.max(0).min(self.height);
        let cx1 = x1.max(cx0).min(self.width);
        let cy1 = y1.max(cy0).min(self.height);
        let w = self.width as usize;
        for y in cy0..cy1 {
            let row = (y as usize) * w;
            for x in cx0..cx1 {
                let px = scratch_bgra[row + x as usize];
                // Grayscale AA writes R==G==B; take green channel as coverage
                let cov = (px >> 8) & 0xFF;
                if cov > 0 {
                    let ea = ((cov * color.a as u32) + 127) / 255;
                    if ea > 0 {
                        self.blend_pixel(x, y, color.with_alpha(ea as u8));
                    }
                }
            }
        }
    }

    /// Render a crisp 32x32 dark-glass badge icon for the Windows system tray,
    /// with a colored state ring and an optional indigo corner dot when a slow-brain
    /// background worker is running.
    pub fn draw_tray_badge(&mut self, accent: Rgba, worker_active: bool) {
        self.clear();
        let w = self.width as f32;
        let h = self.height as f32;
        let cx = w * 0.5;
        let cy = h * 0.5;
        let r_outer = w.min(h) * 0.45;
        self.fill_round_rect(
            cx - r_outer,
            cy - r_outer,
            r_outer * 2.0,
            r_outer * 2.0,
            r_outer,
            Rgba::new(15, 23, 42, 245),
            Some(accent.with_alpha(235)),
        );
        self.draw_ripple_ring(
            cx,
            cy,
            r_outer * 0.78,
            (w * 0.09).max(2.0),
            accent.with_alpha(245),
        );
        self.draw_glow_dot(cx, cy, r_outer * 0.30, r_outer * 0.58, accent, 0.95);
        if worker_active {
            let bx = w * 0.78;
            let by = h * 0.78;
            let br = (w * 0.17).max(4.0);
            self.fill_round_rect(
                bx - br - 1.0,
                by - br - 1.0,
                (br + 1.0) * 2.0,
                (br + 1.0) * 2.0,
                br + 1.0,
                Rgba::new(15, 23, 42, 255),
                None,
            );
            self.draw_glow_dot(
                bx,
                by,
                br * 0.72,
                br * 0.95,
                Rgba::new(129, 140, 248, 255),
                1.0,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glass_card_and_ripple_produce_valid_premultiplied_alpha() {
        let mut c = Canvas::new(240, 140);
        let acc = state_accent("acting");
        c.draw_glass_card(
            10.0, 10.0, 220.0, 120.0, 16.0, 8.0, acc, 32.0, 32.0, 80.0, 0.22,
        );
        c.draw_glow_dot(32.0, 32.0, 6.0, 14.0, acc, 0.8);
        c.draw_ripple_ring(120.0, 70.0, 24.0, 3.0, acc);

        // Verify premultiplied invariant (R, G, B <= A) for every single pixel
        for &px in &c.pixels {
            let a = (px >> 24) & 0xFF;
            let r = (px >> 16) & 0xFF;
            let g = (px >> 8) & 0xFF;
            let b = px & 0xFF;
            assert!(
                r <= a && g <= a && b <= a,
                "non-premultiplied pixel {px:#010x}"
            );
        }
        // Corner pixel outside shadow stays transparent; center pixel is opaque-ish dark glass
        assert_eq!(c.pixels[0] >> 24, 0);
        let center_a = c.pixels[70 * 240 + 120] >> 24;
        assert!(
            center_a >= 200,
            "expected solid glass center, got alpha={center_a}"
        );
    }

    #[test]
    fn edge_aura_fades_smoothly_inward() {
        let mut c = Canvas::new(100, 10);
        c.draw_edge_aura(0, state_accent("thinking"), 1.0);
        let outer_a = c.pixels[50] >> 24;
        let inner_a = c.pixels[9 * 100 + 50] >> 24;
        assert!(outer_a > 120);
        assert!(inner_a < outer_a);
    }

    #[test]
    fn tray_badge_renders_colored_ring_and_worker_indicator() {
        let mut c_idle = Canvas::new(32, 32);
        c_idle.draw_tray_badge(state_accent("ready"), false);
        let mut c_busy = Canvas::new(32, 32);
        c_busy.draw_tray_badge(state_accent("ready"), true);
        let center_a = (c_idle.pixels[16 * 32 + 16] >> 24) & 0xFF;
        assert!(center_a > 200, "tray badge center should be opaque");
        assert_ne!(c_idle.pixels[25 * 32 + 25], c_busy.pixels[25 * 32 + 25]);
    }

    #[test]
    fn blit_premultiplied_subrect_clips_and_preserves_alpha_invariant() {
        let mut dst = Canvas::new(60, 40);
        dst.fill_round_rect(
            0.0,
            0.0,
            60.0,
            40.0,
            4.0,
            Rgba::new(15, 20, 32, 230),
            None,
        );
        let mut src = Canvas::new(40, 80);
        src.fill_round_rect(
            4.0,
            30.0,
            32.0,
            24.0,
            6.0,
            Rgba::new(56, 189, 248, 160),
            None,
        );
        // Blit slice starting at src_y=25 with height=20 into dst at (10, 10)
        dst.blit_premultiplied_subrect(&src, 25, 10, 10, 20);
        for &px in &dst.pixels {
            let a = (px >> 24) & 0xFF;
            let r = (px >> 16) & 0xFF;
            let g = (px >> 8) & 0xFF;
            let b = px & 0xFF;
            assert!(r <= a && g <= a && b <= a);
        }
        // Pixel at dst (25, 20) corresponds to src (15, 35) -> tinted bright cyan/blue
        let tinted = dst.pixels[20 * 60 + 25];
        let base = dst.pixels[5 * 60 + 5];
        assert!((tinted & 0xFF) > (base & 0xFF));
    }
}
