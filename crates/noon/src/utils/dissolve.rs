use std::sync::Arc;

use gpui::{Bounds, Hsla, IntoElement, Pixels, Styled, canvas, fill, point, px, size};

use crate::utils::motion::MotionDuration;

pub const MAX_PARTICLES: usize = 7000;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DissolveOptions {
    pub duration_ms: u64,
    pub collapse: bool,
    pub stagger_ms: u64,
}

impl Default for DissolveOptions {
    fn default() -> Self {
        Self {
            duration_ms: 900,
            collapse: true,
            stagger_ms: 45,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DissolveParticle {
    pub x: f32,
    pub y: f32,
    pub size: f32,
    pub color: Hsla,
    pub delay_ms: f32,
    pub life_ms: f32,
    pub dx: f32,
    pub dy: f32,
    pub wobble: f32,
    pub phase: f32,
}

#[derive(Debug, Clone)]
pub struct DissolveEffect {
    width: f32,
    height: f32,
    options: DissolveOptions,
    particles: Vec<DissolveParticle>,
    end_ms: f32,
}

impl DissolveEffect {
    pub fn from_rect(width: f32, height: f32, ink: Hsla, options: DissolveOptions) -> Self {
        let w = width.max(1.0);
        let h = height.max(1.0);
        let mut cell = 2.0f32;
        while ((w / cell).ceil() * (h / cell).ceil()) as usize > MAX_PARTICLES && cell < 8.0 {
            cell += 1.0;
        }

        let duration = options.duration_ms.max(1) as f32;
        let sweep = duration * 0.42;
        let mut seed = 0x9e37_79b9u32;
        let mut next_unit = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed as f32) / (u32::MAX as f32)
        };

        let cols = (w / cell).ceil() as usize;
        let rows = (h / cell).ceil() as usize;
        let mut particles = Vec::with_capacity((cols * rows).min(MAX_PARTICLES));
        let mut end_ms = sweep;

        for row in 0..rows {
            let py = row as f32 * cell;
            for col in 0..cols {
                if particles.len() >= MAX_PARTICLES {
                    break;
                }
                let px_x = col as f32 * cell;
                let along = px_x / w;
                let delay_ms = along * sweep + next_unit() * duration * 0.06;
                let life_ms = duration * (0.38 + next_unit() * 0.24);
                end_ms = end_ms.max(delay_ms + life_ms);
                particles.push(DissolveParticle {
                    x: px_x,
                    y: py,
                    size: cell,
                    color: ink,
                    delay_ms,
                    life_ms,
                    dx: (next_unit() * 1.6 - 0.35) * 46.0,
                    dy: -(14.0 + next_unit() * 52.0),
                    wobble: 2.0 + next_unit() * 5.0,
                    phase: next_unit() * std::f32::consts::TAU,
                });
            }
        }

        Self {
            width: w,
            height: h,
            options,
            particles,
            end_ms: end_ms + 32.0,
        }
    }

    pub fn particles(&self) -> &[DissolveParticle] {
        &self.particles
    }

    pub fn options(&self) -> DissolveOptions {
        self.options
    }

    pub fn is_finished(&self, elapsed_ms: u64) -> bool {
        elapsed_ms as f32 >= self.end_ms
    }

    pub fn collapsed_height(&self, elapsed_ms: u64, reduce_motion: bool) -> f32 {
        if !self.options.collapse {
            return self.height;
        }
        let fold_start = if reduce_motion {
            MotionDuration::FAST_MS as f32
        } else {
            self.options.duration_ms as f32 * 0.45
        };
        let t = ((elapsed_ms as f32 - fold_start) / MotionDuration::MID_MS as f32).clamp(0.0, 1.0);
        self.height * (1.0 - t)
    }

    pub fn render_canvas(
        self: Arc<Self>,
        elapsed_ms: u64,
        reduce_motion: bool,
    ) -> impl IntoElement {
        let w = self.width;
        let h = self.collapsed_height(elapsed_ms, reduce_motion);
        canvas(
            move |_bounds, _window, _cx| (),
            move |bounds: Bounds<Pixels>, _, window, _cx| {
                if reduce_motion {
                    let fade =
                        1.0 - (elapsed_ms as f32 / MotionDuration::FAST_MS as f32).clamp(0.0, 1.0);
                    if fade > 0.01
                        && let Some(first) = self.particles.first()
                    {
                        window.paint_quad(fill(bounds, first.color.opacity(fade * 0.18)));
                    }
                    return;
                }
                let t = elapsed_ms as f32;
                let origin_x: f32 = bounds.origin.x.into();
                let origin_y: f32 = bounds.origin.y.into();
                for p in &self.particles {
                    let u = (t - p.delay_ms) / p.life_ms;
                    if u >= 1.0 {
                        continue;
                    }
                    if u <= 0.0 {
                        let quad = Bounds::new(
                            point(px(origin_x + p.x), px(origin_y + p.y)),
                            size(px(p.size), px(p.size)),
                        );
                        window.paint_quad(fill(quad, p.color));
                        continue;
                    }
                    let go = 1.0 - (1.0 - u) * (1.0 - u);
                    let x = origin_x + p.x + p.dx * go + (p.phase + u * 6.0).sin() * p.wobble * u;
                    let y = origin_y + p.y + p.dy * go;
                    let s = p.size * (1.0 - u * 0.55);
                    let alpha = (1.0 - u) * (1.0 - u * 0.4);
                    let quad = Bounds::new(point(px(x), px(y)), size(px(s), px(s)));
                    window.paint_quad(fill(quad, p.color.opacity(alpha)));
                }
            },
        )
        .w(px(w))
        .h(px(h))
    }
}
