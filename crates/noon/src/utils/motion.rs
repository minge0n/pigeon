use std::time::Duration;

use gpui::{
    Animation, AnimationElement, AnimationExt, App, ElementId, IntoElement, RenderOnce,
    SpringAnimation, SpringAnimationElement, SpringConfig, StatefulInteractiveElement, Styled,
    Window, px,
};

pub const TASK_COMPLETE_MS: u64 = 600;
pub const SPINNER_PERIOD_MS: u64 = 700;

pub struct MotionDuration;

impl MotionDuration {
    pub const FAST_MS: u64 = 120;
    pub const DEFAULT_MS: u64 = 180;
    pub const MID_MS: u64 = 260;
    pub const SLOW_MS: u64 = 360;
    pub const OVERLAY_MS: u64 = 150;
    pub const TOAST_MS: u64 = 180;
    pub const PANEL_MS: u64 = 170;
    pub const SETTLE_MS: u64 = 140;

    pub const FAST: Duration = Duration::from_millis(Self::FAST_MS);
    pub const DEFAULT: Duration = Duration::from_millis(Self::DEFAULT_MS);
    pub const MID: Duration = Duration::from_millis(Self::MID_MS);
    pub const SLOW: Duration = Duration::from_millis(Self::SLOW_MS);
    pub const OVERLAY: Duration = Duration::from_millis(Self::OVERLAY_MS);
    pub const TOAST: Duration = Duration::from_millis(Self::TOAST_MS);
    pub const PANEL: Duration = Duration::from_millis(Self::PANEL_MS);
    pub const SETTLE: Duration = Duration::from_millis(Self::SETTLE_MS);

    pub fn effective(duration: Duration, reduce_motion: bool) -> Duration {
        if reduce_motion {
            Duration::ZERO
        } else {
            duration
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CubicBezier {
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
}

impl CubicBezier {
    pub const EASE: Self = Self::new(0.2, 0.0, 0.0, 1.0);
    pub const EASE_OUT: Self = Self::new(0.16, 1.0, 0.3, 1.0);
    pub const EASE_SPRING: Self = Self::EASE_OUT;
    pub const EASE_IN_OUT: Self = Self::new(0.65, 0.0, 0.35, 1.0);

    pub const fn new(x1: f32, y1: f32, x2: f32, y2: f32) -> Self {
        Self { x1, y1, x2, y2 }
    }

    pub fn sample(self, x: f32) -> f32 {
        let x = x.clamp(0.0, 1.0);
        if x <= 0.0 {
            return 0.0;
        }
        if x >= 1.0 {
            return 1.0;
        }
        let mut lo = 0.0f32;
        let mut hi = 1.0f32;
        let mut t = x;
        for _ in 0..16 {
            let cx = cubic(t, self.x1, self.x2);
            if (cx - x).abs() < 1e-5 {
                break;
            }
            if cx < x {
                lo = t;
            } else {
                hi = t;
            }
            t = 0.5 * (lo + hi);
        }
        cubic(t, self.y1, self.y2).clamp(0.0, 1.0)
    }

    pub fn easing(self) -> impl Fn(f32) -> f32 + 'static {
        move |t| self.sample(t)
    }

    pub fn animation(self, duration: Duration) -> Animation {
        Animation::new(duration).with_easing(self.easing())
    }
}

fn cubic(t: f32, p1: f32, p2: f32) -> f32 {
    let inv = 1.0 - t;
    3.0 * inv * inv * t * p1 + 3.0 * inv * t * t * p2 + t * t * t
}

pub fn checkbox_complete_progress(elapsed_ms: u64, reduce_motion: bool) -> (f32, f32) {
    if reduce_motion {
        return (1.0, 1.0);
    }
    let fill_t = (elapsed_ms as f32 / MotionDuration::MID_MS as f32).clamp(0.0, 1.0);
    let fill = CubicBezier::EASE_OUT.sample(fill_t);

    let tick_elapsed = elapsed_ms.saturating_sub(80);
    let tick_t = (tick_elapsed as f32 / MotionDuration::MID_MS as f32).clamp(0.0, 1.0);
    let tick = CubicBezier::EASE_OUT.sample(tick_t);
    (fill, tick)
}

pub fn prefers_reduced_motion(cx: &App) -> bool {
    cx.reduce_motion()
}

pub const OVERLAY_RISE_PX: f32 = 6.0;
pub const TOAST_RISE_PX: f32 = 10.0;
pub const SETTLE_RISE_PX: f32 = 4.0;

/// Critically damped spring that settles in roughly [`MotionDuration::PANEL_MS`].
pub const SETTLE_SPRING: SpringConfig = SpringConfig::new(1156.0, 68.0, 1.0);

/// Critically damped spring for hover and selection colors. It settles in roughly
/// [`MotionDuration::FAST_MS`].
pub const HOVER_SPRING: SpringConfig = SpringConfig::new(2500.0, 100.0, 1.0);
const PHASE_EPSILON: f32 = 0.01;

pub fn lerp(from: f32, to: f32, t: f32) -> f32 {
    from + (to - from) * t
}

/// How opaque a pane is while its size goes from `from_px` to `to_px`. It fades as it folds away or
/// unfolds, and a pane that only gets another size stays opaque.
fn folding_opacity(from_px: f32, to_px: f32, size_px: f32) -> f32 {
    if from_px.min(to_px) > 0.0 {
        1.0
    } else {
        size_px / from_px.max(to_px).max(1.0)
    }
}

/// One-shot GPUI entrance and size transitions eased with [`CubicBezier::EASE_OUT`].
///
/// Each transition replays whenever its element id changes, so callers key the id on the
/// state that should retrigger it. GPUI renders the end state when
/// [`prefers_reduced_motion`] is set.
pub trait MotionExt: Styled + IntoElement + Sized + 'static {
    /// Fades in while rising `rise_px` into place. Positions the element `relative`.
    fn rise_in(
        self,
        id: impl Into<ElementId>,
        rise_px: f32,
        duration: Duration,
    ) -> AnimationElement<Self> {
        self.with_animation(
            id,
            CubicBezier::EASE_OUT.animation(duration),
            move |el, t| el.relative().top(px(lerp(rise_px, 0.0, t))).opacity(t),
        )
    }

    /// Springs toward `target`, starting at the target on first mount and keeping velocity when
    /// the target changes mid-flight.
    fn spring_to(
        self,
        id: impl Into<ElementId>,
        target: f32,
        animator: impl FnOnce(Self, f32) -> Self + 'static,
    ) -> SpringAnimationElement<Self> {
        self.with_spring(
            id,
            SpringAnimation::new(SETTLE_SPRING)
                .to(target)
                .with_epsilon(0.05),
            animator,
        )
    }

    fn fade_in(self, id: impl Into<ElementId>, duration: Duration) -> AnimationElement<Self> {
        self.with_animation(id, CubicBezier::EASE_OUT.animation(duration), |el, t| {
            el.opacity(t)
        })
    }

    fn width_transition(
        self,
        id: impl Into<ElementId>,
        from_px: f32,
        to_px: f32,
        duration: Duration,
    ) -> AnimationElement<Self> {
        self.with_animation(
            id,
            CubicBezier::EASE_OUT.animation(duration),
            move |el, t| {
                let width = lerp(from_px, to_px, t);
                el.w(px(width))
                    .flex_shrink_0()
                    .overflow_hidden()
                    .opacity(folding_opacity(from_px, to_px, width))
            },
        )
    }

    fn height_transition(
        self,
        id: impl Into<ElementId>,
        from_px: f32,
        to_px: f32,
        duration: Duration,
    ) -> AnimationElement<Self> {
        self.with_animation(
            id,
            CubicBezier::EASE_OUT.animation(duration),
            move |el, t| {
                let height = lerp(from_px, to_px, t);
                el.h(px(height))
                    .flex_shrink_0()
                    .overflow_hidden()
                    .opacity(folding_opacity(from_px, to_px, height))
            },
        )
    }
}

impl<E: Styled + IntoElement + 'static> MotionExt for E {}

fn eased_phase(is_on: bool) -> SpringAnimation<bool> {
    SpringAnimation::new(HOVER_SPRING)
        .to(is_on)
        .with_epsilon(PHASE_EPSILON)
}

/// How far an element is into its hovered and its selected look, each from 0.0 to 1.0.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Emphasis {
    pub hover: f32,
    pub selected: f32,
}

impl Emphasis {
    pub fn strongest(self) -> f32 {
        self.hover.max(self.selected)
    }
}

type EmphasisStyle<E> = Box<dyn FnOnce(E, Emphasis) -> E>;

/// Eases an element between its resting, hovered and selected looks. `style` runs on every frame
/// of the change.
#[derive(IntoElement)]
pub struct HoverFade<E>
where
    E: StatefulInteractiveElement + IntoElement + 'static,
{
    id: ElementId,
    element: E,
    is_selected: bool,
    style: EmphasisStyle<E>,
}

impl<E> HoverFade<E>
where
    E: StatefulInteractiveElement + IntoElement + 'static,
{
    pub fn new(
        id: impl Into<ElementId>,
        element: E,
        is_selected: bool,
        style: impl FnOnce(E, Emphasis) -> E + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            element,
            is_selected,
            style: Box::new(style),
        }
    }
}

impl<E> RenderOnce for HoverFade<E>
where
    E: StatefulInteractiveElement + IntoElement + 'static,
{
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let hover = HoverPhase {
            id: self.id.clone(),
            element: self.element,
            selected: 0.0,
            style: self.style,
        };
        hover.with_spring(
            (self.id, "selected"),
            eased_phase(self.is_selected),
            |mut hover, selected| {
                hover.selected = selected.0.clamp(0.0, 1.0);
                hover
            },
        )
    }
}

#[derive(IntoElement)]
struct HoverPhase<E>
where
    E: StatefulInteractiveElement + IntoElement + 'static,
{
    id: ElementId,
    element: E,
    selected: f32,
    style: EmphasisStyle<E>,
}

impl<E> RenderOnce for HoverPhase<E>
where
    E: StatefulInteractiveElement + IntoElement + 'static,
{
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let hovered = window.use_keyed_state(self.id.clone(), cx, |_, _| false);
        let is_hovered = *hovered.read(cx);
        let Self {
            id,
            element,
            selected,
            style,
        } = self;
        element
            .on_hover(move |is_hovered, _, cx| {
                hovered.update(cx, |hovered, cx| {
                    *hovered = *is_hovered;
                    cx.notify();
                })
            })
            .with_spring((id, "hover"), eased_phase(is_hovered), move |el, hover| {
                let hover = hover.0.clamp(0.0, 1.0);
                style(el, Emphasis { hover, selected })
            })
    }
}

#[cfg(test)]
mod tests {
    use super::folding_opacity;

    #[test]
    fn a_pane_fades_as_it_folds_and_stays_opaque_at_every_other_size() {
        assert_eq!(folding_opacity(240.0, 0.0, 60.0), 0.25);
        assert_eq!(folding_opacity(0.0, 240.0, 240.0), 1.0);
        assert_eq!(folding_opacity(560.0, 380.0, 380.0), 1.0);
    }
}
