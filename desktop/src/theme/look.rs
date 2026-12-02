//! The desktop's material language on top of a rune-kit [`Kit`]: glass
//! panels, light from behind, glow on what is lit, springy entrances.
//!
//! Every colour here is a kit token at some alpha, so a theme pack drives the
//! whole look. [`Look::of`] reads the owner's accessibility choices: with
//! "reduce transparency" panels turn solid, with "reduce motion" entrances and
//! pulses hold still (Rune's loops already honour the system setting; this
//! honours the app's own switch too).

use rune::{el, El, Shadow, Spring, Transition};
use rune_kit::Kit;

use crate::config::Appearance;

/// What the materials may do this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Look {
    pub glass: bool,
    /// The window is see-through: the frame around the sidebar and the
    /// main card shows the desktop (glass on a platform that can).
    pub see_through: bool,
    /// Backdrop blur is allowed: glass, the window is small enough that
    /// Rune's blur textures stay within [`BLUR_PIXEL_BUDGET`], and not
    /// see-through (the compositor blurs the desktop behind it then, and the
    /// app's own frost pass would be a second, paid one).
    pub blur: bool,
    pub motion: bool,
    pub dark: bool,
    /// User's custom global desktop opacity (`0.35..=1.0`), when configured
    /// and transparency is not reduced.
    pub opacity: Option<f32>,
}

/// The most device pixels a window may have before frosted panels fall back
/// to a translucent fill. While any element blurs its backdrop Rune keeps a
/// window-sized copy of the frame per target format (4 or 8 bytes a pixel)
/// plus a half-resolution float pyramid, never freed for the rest of the run,
/// and each new resource class commits another allocator block (64 MiB on
/// NVIDIA). A large window therefore pays ~130 MiB for the frost; a small one
/// shares blocks the frame already holds. 3 Mpx is a 1600×1200 window at 1×
/// or a 1200×800 one at 2×; the owner's full-width 2542×1396 stays above it.
pub const BLUR_PIXEL_BUDGET: f32 = 3_000_000.0;

/// A soft, slightly bouncy spring for things that arrive.
pub const ARRIVE: Spring = Spring::new(0.42, 0.18);
/// A tight spring for things that move between places.
pub const MOVE: Spring = Spring::new(0.36, 0.1);
/// How long emphasis takes to move between things (a split pane's focus):
/// a short cross-fade, instant under reduce motion.
const FOCUS_FADE: Spring = Spring::new(0.15, 0.0);

/// Apply the owner's text size, density and corner profile to a kit: every
/// type token scales, compact density tightens line heights, and the radii
/// follow the shape. Shape and size are the owner's choices, never a theme's.
pub fn tune_kit(k: &mut Kit, appearance: &Appearance) {
    let scale = appearance.text_scale();
    let lines = if appearance.density == crate::config::Density::Compact {
        0.92
    } else {
        1.0
    };
    let style = |t: &mut rune::TextStyle| {
        t.size *= scale;
        if t.line_height > 0.0 {
            t.line_height *= scale * lines;
        }
    };
    let ty = &mut k.ty;
    for t in [
        &mut ty.ui,
        &mut ty.ui_medium,
        &mut ty.ui_compact,
        &mut ty.small,
        &mut ty.small_medium,
        &mut ty.body,
        &mut ty.body_medium,
        &mut ty.text_small,
        &mut ty.text_small_medium,
        &mut ty.text_xsmall,
        &mut ty.text_xsmall_medium,
        &mut ty.mono,
    ] {
        style(t);
    }
    let f = appearance.shape.factor();
    let r = &mut k.radius;
    r.xs = 4.0 * f;
    r.sm = 6.0 * f;
    r.md = 8.0 * f;
    r.lg = 12.0 * f;
    r.xl = 16.0 * f;
}

/// The most opacity a picture of unknown content may have over `base` while
/// every `(ink, minimum ratio)` keeps its contrast (the App's
/// `safeArtworkOpacity`): composited art lies anywhere between `base` dimmed
/// toward black and toward white, and the worst case is the luminance closest
/// to the ink. At most `requested`.
pub fn safe_art_opacity(base: rune::Color, inks: &[(rune::Color, f32)], requested: f32) -> f32 {
    if requested.is_nan() || requested <= 0.0 {
        return 0.0;
    }
    let lum = |r: f32, g: f32, b: f32| 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let safe = |o: f32| {
        let low = lum(base.r * (1.0 - o), base.g * (1.0 - o), base.b * (1.0 - o));
        let high = lum(
            base.r * (1.0 - o) + o,
            base.g * (1.0 - o) + o,
            base.b * (1.0 - o) + o,
        );
        inks.iter().all(|(ink, minimum)| {
            let v = ink.luminance();
            let closest = v.clamp(low, high);
            (v.max(closest) + 0.05) / (v.min(closest) + 0.05) >= *minimum
        })
    };
    let requested = requested.min(1.0);
    if !safe(0.0) {
        return 0.0;
    }
    if safe(requested) {
        return requested;
    }
    let (mut lo, mut hi) = (0.0, requested);
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        if safe(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    lo
}

/// How much of `base` to lay over a picture shown at `opacity` so the inks
/// keep their contrast over it: 0 when it already does, up to 1.
pub fn wash_for(base: rune::Color, inks: &[(rune::Color, f32)], opacity: f32) -> f32 {
    if opacity <= 0.0 {
        return 0.0;
    }
    let safe = safe_art_opacity(base, inks, opacity);
    (1.0 - safe / opacity).clamp(0.0, 1.0)
}

/// Keeps independent panel fills strictly below `1.0` (`254/255`, visually
/// opaque) on Linux see-through windows so `rune`'s Wayland backdrop controller
/// keeps `ext_background_effect_surface_v1` / `org_kde_kwin_blur` active on
/// panel rects instead of falling back to whole-window blur across transparent
/// `split_gap` strips.
pub fn cap_wayland_panel_alpha(alpha: f32) -> f32 {
    #[cfg(target_os = "linux")]
    {
        if crate::platform::see_through_window() {
            return alpha.min(0.996);
        }
    }
    alpha
}

impl Look {
    /// Decides whether backdrop blur fits the budget from the window's device
    /// pixels (`ui::fx::viewport_pixels`, 0 before the first frame). Glass goes
    /// solid once the GPU refused an allocation, so the window keeps drawing.
    pub fn of(appearance: &Appearance, dark: bool) -> Self {
        let lost = crate::ui::fx::gpu_lost();
        let pixels = crate::ui::fx::viewport_pixels();
        let glass = !appearance.reduced_transparency && !lost;
        let see_through = glass && crate::platform::see_through_window();
        let opacity = if glass {
            appearance.custom_opacity()
        } else {
            None
        };
        Self {
            glass,
            see_through,
            blur: glass && !see_through && pixels > 0.0 && pixels <= BLUR_PIXEL_BUDGET,
            motion: !appearance.reduced_motion,
            dark,
            opacity,
        }
    }

    /// Unified surface alpha across panels, cards, tiles, and drawers.
    /// Returns `1.0` under reduce transparency, the user's custom opacity when
    /// set, or `default_alpha` otherwise (capped below `1.0` on Linux
    /// see-through windows so Wayland keeps per-panel blur regions active).
    pub fn surface_alpha(&self, default_alpha: f32) -> f32 {
        let raw = if !self.glass {
            1.0
        } else {
            match self.opacity {
                Some(custom) => custom.clamp(Appearance::MIN_OPACITY, 1.0),
                None => default_alpha,
            }
        };
        cap_wayland_panel_alpha(raw)
    }

    /// Sidebar and secondary chrome alpha: tracks custom desktop opacity while
    /// preserving a touch more translucency than the main card (solid at 100%).
    pub fn sidebar_alpha(&self, default_alpha: f32) -> f32 {
        let raw = if !self.glass {
            1.0
        } else {
            match self.opacity {
                Some(custom) if custom >= 0.995 => 1.0,
                Some(custom) => (custom * 0.92).clamp(0.30, 1.0),
                None => default_alpha,
            }
        };
        cap_wayland_panel_alpha(raw)
    }

    /// Marks an independent top-level panel (sidebar, main card floor, split/floating
    /// tile, or right drawer) as a per-element backdrop blur region on Linux Wayland
    /// (`ext_background_effect_v1` / `org_kde_kwin_blur`). This restricts compositor
    /// blur strictly to each panel's rounded bounds so `alpha = 0` `split_gap` strips
    /// between panels show sharp, unblurred desktop wallpaper just like separate native
    /// OS windows. Scoped to Linux so macOS keeps custom theme fills instead of
    /// replacing them with `NSVisualEffectView`.
    pub fn window_panel_material(&self, e: El) -> El {
        #[cfg(target_os = "linux")]
        {
            if crate::platform::see_through_window() {
                return e.system_material(rune::SystemMaterial::Popover);
            }
        }
        e
    }

    /// The rim light on a panel's top edge.
    fn rim(&self, k: &Kit) -> (rune::Color, rune::Color) {
        if self.dark {
            (k.c.white.alpha(0.16), k.c.white.alpha(0.04))
        } else {
            (k.c.white.alpha(0.9), k.c.black.alpha(0.08))
        }
    }

    /// A translucent panel over the page (a frosted sheet over the theme's
    /// artwork when the window is within the blur budget, a translucent fill
    /// otherwise), with a top-lit rim. Solid under reduce transparency. At
    /// most four blurred panels per frame read their backdrop.
    pub fn panel(&self, k: &Kit, e: El, radius: f32) -> El {
        let e = e
            .radius(radius)
            .clip_rounded(radius)
            .fill(self.panel_fill(k))
            .border(0.0, k.c.bg_accent.alpha(0.0));
        if self.glass && self.blur {
            e.backdrop_blur(18.0)
        } else {
            e
        }
    }

    /// Unified floating surface for dropdown popups, anchored pickers, modals,
    /// and overlays: a denser raised fill (so underlying text never bleeds
    /// through in Light or Dark mode), rounded clip, hairline border, and
    /// standard overlay elevation shadow layers.
    pub fn floating_surface(&self, k: &Kit, e: El, radius: f32) -> El {
        let fill = if self.glass {
            let alpha = match (self.blur, self.dark) {
                (true, true) => 0.94,
                (true, false) => 0.96,
                (false, _) => 0.99,
            };
            k.c.surface_raised_base.alpha(alpha)
        } else {
            k.c.surface_raised_base
        };
        let mut e = e
            .radius(radius)
            .clip_rounded(radius)
            .fill(fill)
            .border(1.0, k.c.border_muted);
        if self.glass && self.blur {
            e = e.backdrop_blur(20.0);
        }
        for shadow in k.shadow_layers(&k.elevation.overlay) {
            e = e.box_shadow(shadow);
        }
        e
    }

    /// Unified backdrop scrim behind centered modals and command sheets.
    pub fn modal_scrim(&self, k: &Kit, key: impl Into<String>) -> El {
        rune::el()
            .key(key.into())
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(k.c.black.alpha(if self.dark { 0.45 } else { 0.24 }))
            .token_motion(k.motion.overlay)
            .a11y_hidden()
    }

    /// A [`Look::panel`]'s fill: the raised surface, translucent on glass
    /// (denser without the blur, which then carries the frost).
    pub fn panel_fill(&self, k: &Kit) -> rune::Color {
        if !self.glass {
            return k.c.surface_raised_base.alpha(cap_wayland_panel_alpha(1.0));
        }
        let default_tint = match (self.blur, self.dark) {
            (true, true) => 0.62,
            (true, false) => 0.70,
            (false, true) => 0.86,
            (false, false) => 0.90,
        };
        k.c.surface_raised_base
            .alpha(self.surface_alpha(default_tint))
    }

    /// A quieter card for list items: the layer colour, hairline border.
    pub fn row_card(&self, k: &Kit, e: El, radius: f32) -> El {
        let fill = if self.glass {
            let default_alpha = if self.dark { 0.55 } else { 0.65 };
            let alpha = match self.opacity {
                Some(custom) if custom >= 0.995 => 1.0,
                Some(custom) => (custom * 0.84).clamp(0.25, 1.0),
                None => default_alpha,
            };
            k.c.layer_01.alpha(alpha)
        } else {
            k.c.layer_01
        };
        e.radius(radius).fill(fill).border(1.0, k.c.border_muted)
    }

    /// Light coming through from behind `e`: two soft shadow layers in
    /// `color`, `strength` 0..=1.
    pub fn glow(&self, e: El, color: rune::Color, strength: f32) -> El {
        let s = strength.clamp(0.0, 1.0);
        if s <= 0.0 {
            return e;
        }
        // Light themes show a coloured shadow more readily: keep it softer.
        let s = if self.dark { s } else { s * 0.7 };
        e.box_shadow(Shadow {
            x: 0.0,
            y: 0.0,
            blur: 36.0,
            spread: 2.0,
            color: color.alpha(0.30 * s),
            inset: false,
        })
        .box_shadow(Shadow {
            x: 0.0,
            y: 0.0,
            blur: 10.0,
            spread: 0.0,
            color: color.alpha(0.35 * s),
            inset: false,
        })
    }

    /// The surface of something emphasised (the focused composer, a card
    /// waiting on the owner, a selected item) given its resting `surface`:
    /// a faint shift toward `tone` that keeps the surface's own alpha. No
    /// light, rim or outline; the shift is the whole mark. Pass the accent
    /// for focus and selection, a status colour for what wants the owner.
    pub fn emphasis(&self, surface: rune::Color, tone: rune::Color) -> rune::Color {
        // In OKLab, so the step is as faint over a dark surface as a light one.
        let shift = if self.dark { 0.06 } else { 0.05 };
        let [l, a, b, _] = surface.to_oklab();
        let [tl, ta, tb, _] = tone.to_oklab();
        let m = |x: f32, y: f32| x + (y - x) * shift;
        rune::Color::from_oklab([m(l, tl), m(a, ta), m(b, tb), surface.a])
    }

    /// The spring emphasis moves between things on: a ~150 ms cross-fade,
    /// none under reduce motion.
    pub fn focus_fade(&self) -> Spring {
        if self.motion {
            FOCUS_FADE
        } else {
            Spring::NONE
        }
    }

    /// A panel's rim with a hint of `color` along its top edge: lit, not
    /// outlined (an outline in the accent reads as a warning in light themes).
    pub fn accent_rim(&self, k: &Kit, e: El, color: rune::Color) -> El {
        let (light_top, bottom) = self.rim(k);
        if self.dark {
            e.border_gradient(1.0, color.alpha(0.55), bottom)
        } else {
            // A hint of the accent mixed into the light rim, not a coloured outline.
            e.border_gradient(1.0, light_top.mix(color, 0.18).alpha(0.8), bottom)
        }
    }

    /// Vivid 3-stop theme highlight palette `[primary, secondary, bridge]` for
    /// borderless gradient glows and animated focus auras.
    ///
    /// Some light themes (such as `scene-voyager`) intentionally use near-black
    /// ink as `bg_accent`; painting a translucent glow in ink looks like muddy
    /// grey soot. When `bg_accent` lacks chroma, we pull the theme's authentic
    /// vivid cursor/link/ANSI accents instead.
    pub fn highlight_colors(&self, k: &Kit) -> [rune::Color; 3] {
        highlight_colors_for(k, self.dark)
    }

    /// Borderless lit glass chrome shared by workspace windows and the input
    /// deck: zero hard outline; active focus is carried by soft ambient theme
    /// luminescence and depth shadow.
    pub fn luminous(&self, k: &Kit, e: El, active: bool) -> El {
        let [accent, _, _] = self.highlight_colors(k);
        let e = e.border(0.0, accent.alpha(0.0)).box_shadow(Shadow {
            x: 0.0,
            y: 12.0,
            blur: 36.0,
            spread: -8.0,
            color: k.c.black.alpha(if self.dark { 0.48 } else { 0.10 }),
            inset: false,
        });
        self.glow(e, accent, if active { 0.42 } else { 0.0 })
    }

    /// A two-tone edge light; glows smoothly in the theme's highlight gradient.
    #[allow(dead_code)]
    pub fn energy_line(&self, k: &Kit, key: &str, busy: bool) -> El {
        let [c0, c1, _] = self.highlight_colors(k);
        let line = el()
            .key(key.to_string())
            .h(2.0)
            .linear_gradient(
                std::f32::consts::FRAC_PI_2,
                [
                    (0.0, c0.alpha(0.0)),
                    (0.20, c0),
                    (0.55, c1),
                    (0.80, c0),
                    (1.0, c0.alpha(0.0)),
                ],
            )
            .a11y_hidden();
        let line = self.spark(line, c0);
        if busy && self.motion {
            self.pulse(line)
        } else {
            line
        }
    }

    /// A small lit mark (a status dot): a tight glow sized for it.
    pub fn spark(&self, e: El, color: rune::Color) -> El {
        e.box_shadow(Shadow {
            x: 0.0,
            y: 0.0,
            blur: 12.0,
            spread: 1.0,
            color: color.alpha(if self.dark { 0.55 } else { 0.35 }),
            inset: false,
        })
    }

    /// A soft ambient light pinned behind a stage, centred at `center`
    /// (0..=1 of the stage) in `color`.
    pub fn light(&self, key: &str, center: [f32; 2], radius: [f32; 2], color: rune::Color) -> El {
        let peak = if self.dark { 0.26 } else { 0.20 };
        el().key(key.to_string())
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .radial_gradient(
                center,
                radius,
                [
                    (0.0, color.alpha(peak)),
                    (0.55, color.alpha(peak * 0.35)),
                    (1.0, color.alpha(0.0)),
                ],
            )
            .a11y_hidden()
    }

    /// An element arriving: slides up a little and fades, `i` steps late.
    pub fn arrive(&self, e: El, i: usize) -> El {
        if !self.motion {
            return e.transition(Transition::opacity());
        }
        e.transition(
            Transition::offset(0.0, 14.0)
                .combined(Transition::opacity())
                .combined(Transition::scale(0.985)),
        )
        .motion(ARRIVE)
        .enter_delay(0.045 * i as f32)
    }

    /// Shared dialog entrance/exit: scale and rise, with the same spring for
    /// command, shortcut and pairing surfaces. Reduced motion keeps a fade.
    pub fn dialog_motion(&self, panel: El) -> El {
        if !self.motion {
            return panel.transition(Transition::opacity());
        }
        panel
            .transition(
                Transition::opacity()
                    .combined(Transition::offset(0.0, 12.0))
                    .combined(Transition::scale(0.96)),
            )
            .motion(Spring::new(0.32, 0.16))
    }

    /// A gentle breathing pulse on `e` (opacity 0.55..1 over 1.8 s); still
    /// under reduce motion. Uses bounded `Cycle` fps so working sidebar dots
    /// never spin 60/120 Hz full-window redraws on 4K displays.
    pub fn pulse(&self, e: El) -> El {
        if !self.motion {
            return e;
        }
        e.cycle(rune::Cycle {
            period: 1.8,
            phase: 0.0,
            stops: &[(0.0, 0.55), (0.5, 1.0), (1.0, 0.55)],
            still: 1.0,
            fps: 12.0,
        })
    }

    /// A slower, softer breath for a mark that waits (opacity 0.4..1 over
    /// 2.8 s); still under reduce motion.
    pub fn breathe(&self, e: El) -> El {
        if !self.motion {
            return e;
        }
        e.cycle(rune::Cycle {
            period: 2.8,
            phase: 0.0,
            stops: &[(0.0, 0.4), (0.5, 1.0), (1.0, 0.4)],
            still: 1.0,
            fps: 12.0,
        })
    }

    /// The kit's hover and press overlays on a card, with a slight press
    /// shrink.
    pub fn pressable(&self, k: &Kit, e: El) -> El {
        let e = k.interactive(e);
        if self.motion {
            e.press_scale(0.985)
        } else {
            e
        }
    }
}

fn oklab_chroma(c: rune::Color) -> f32 {
    let [_, a, b, _] = c.to_oklab();
    (a * a + b * b).sqrt()
}

fn oklab_rotate(c: rune::Color, radians: f32) -> rune::Color {
    let [l, a, b, alpha] = c.to_oklab();
    let (sin, cos) = radians.sin_cos();
    rune::Color::from_oklab([l, a * cos - b * sin, a * sin + b * cos, alpha])
}

fn lift_luminous(c: rune::Color, dark: bool) -> rune::Color {
    let [l, a, b, _] = c.to_oklab();
    let target_l = if dark {
        l.clamp(0.62, 0.84)
    } else {
        l.clamp(0.54, 0.72)
    };
    let chroma = (a * a + b * b).sqrt();
    let scale = if chroma > 0.001 && chroma < 0.12 {
        (0.12 / chroma).min(1.25)
    } else {
        1.0
    };
    rune::Color::from_oklab([target_l, a * scale, b * scale, 1.0])
}

fn shift_tonal(c: rune::Color, delta_l: f32, delta_hue_rad: f32) -> rune::Color {
    let rotated = oklab_rotate(c, delta_hue_rad);
    let [l, a, b, alpha] = rotated.to_oklab();
    rune::Color::from_oklab([(l + delta_l).clamp(0.30, 0.82), a, b, alpha])
}

/// Extract a harmonious 3-stop highlight spectrum `[c0, c1, c2]` strictly from
/// the current theme's primary accent (never mixing unrelated terminal ANSI
/// rainbow hues or hardcoded fallback colours).
pub fn highlight_colors_for(k: &Kit, dark: bool) -> [rune::Color; 3] {
    let scheme = if dark {
        crate::theme::color_scheme::ColorScheme::Dark
    } else {
        crate::theme::color_scheme::ColorScheme::Light
    };
    let term_cursor = crate::theme::apply::terminal(scheme)
        .as_ref()
        .and_then(|t| rune::color::hex(&t.cursor));

    let raw_c0 = if oklab_chroma(k.c.bg_accent) >= 0.03 {
        k.c.bg_accent
    } else if oklab_chroma(k.c.text_accent) >= 0.03 {
        k.c.text_accent
    } else if let Some(c) = term_cursor.filter(|c| oklab_chroma(*c) >= 0.03) {
        c
    } else {
        // Genuinely neutral/monochrome theme: stay neutral using its own border/muted ink.
        k.c.border_strong.mix(k.c.text_muted, 0.45)
    };

    companion_highlight_colors(raw_c0, dark)
}

/// Companion theme highlight stops `[c0, c1, c2]` for a GPU shader given `c0`
/// (linear RGB) and the current light/dark scheme: stays strictly inside the
/// theme's own hue family via subtle tonal/analogous shifts.
pub fn companion_highlight_colors(c0: rune::Color, dark: bool) -> [rune::Color; 3] {
    let base = lift_luminous(c0, dark);
    let c1 = shift_tonal(base, 0.04, 0.14);
    let c2 = shift_tonal(base, if dark { -0.07 } else { -0.06 }, -0.12);
    [base, c1, c2]
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::Color;

    /// Composited art lies between `base` dimmed toward black and toward
    /// white; at the opacity returned, every ink keeps its ratio against both.
    #[test]
    fn art_opacity_keeps_text_contrast_over_any_picture() {
        let lum = |c: Color| c.luminance();
        let ratio = |a: f32, b: f32| (a.max(b) + 0.05) / (a.min(b) + 0.05);
        let white = Color::WHITE;
        let ink = Color::BLACK.mix(white, 0.18);
        for requested in [0.2, 0.6, 1.0] {
            let o = safe_art_opacity(white, &[(ink, 4.5)], requested);
            assert!(o <= requested);
            let darkest = lum(white) * (1.0 - o);
            assert!(ratio(lum(ink), darkest) >= 4.5 - 1e-3, "{requested}: {o}");
        }
        // Light art cannot hurt dark text on white much; a full black picture can.
        assert!(safe_art_opacity(white, &[(ink, 4.5)], 1.0) < 1.0);
        assert_eq!(safe_art_opacity(white, &[(ink, 4.5)], 0.0), 0.0);
        // The wash makes up exactly the difference.
        let w = wash_for(white, &[(ink, 4.5)], 1.0);
        let o = safe_art_opacity(white, &[(ink, 4.5)], 1.0);
        assert!((1.0 - w - o).abs() < 1e-4);
    }

    #[test]
    fn custom_window_opacity_applies_uniformly_and_respects_reduce_transparency() {
        let mut ap = Appearance::default();
        assert_eq!(ap.custom_opacity(), None);
        let default_look = Look::of(&ap, true);
        assert_eq!(default_look.surface_alpha(0.82), 0.82);

        ap.window_opacity = Some(0.60);
        let custom_look = Look::of(&ap, true);
        assert!((custom_look.surface_alpha(0.82) - 0.60).abs() < 1e-4);
        assert!((custom_look.panel_fill(&Kit::neutral(true)).a - 0.60).abs() < 1e-4);
        assert!(custom_look.sidebar_alpha(0.50) < 0.60);

        // Extreme values clamp to readable bounds.
        let solid = cap_wayland_panel_alpha(1.0);
        ap.window_opacity = Some(0.05);
        assert_eq!(ap.custom_opacity(), Some(Appearance::MIN_OPACITY));
        ap.window_opacity = Some(1.0);
        let solid_custom = Look::of(&ap, true);
        assert_eq!(solid_custom.surface_alpha(0.82), solid);
        assert_eq!(solid_custom.sidebar_alpha(0.50), solid);

        // Reduce transparency overrides custom opacity back to solid.
        ap.window_opacity = Some(0.50);
        ap.reduced_transparency = true;
        let reduced = Look::of(&ap, true);
        assert_eq!(reduced.surface_alpha(0.82), solid);
        assert_eq!(reduced.sidebar_alpha(0.50), solid);
        assert_eq!(reduced.panel_fill(&Kit::neutral(true)).a, solid);
    }

    #[test]
    fn highlight_colors_stay_within_theme_hue_and_neutral_themes_stay_neutral() {
        // A blue theme accent keeps all three aura stops inside the blue hue family
        // rather than mixing unrelated magenta/amber terminal ANSI colours.
        let blue = Color {
            r: 0.15,
            g: 0.26,
            b: 1.0,
            a: 1.0,
        };
        let mut blue_kit = Kit::neutral(false);
        blue_kit.c.bg_accent = blue;
        blue_kit.c.text_accent = blue;
        let [c0, c1, c2] = highlight_colors_for(&blue_kit, false);
        let hue_cos = |x: Color, y: Color| {
            let [_, xa, xb, _] = x.to_oklab();
            let [_, ya, yb, _] = y.to_oklab();
            (xa * ya + xb * yb) / ((xa * xa + xb * xb).sqrt() * (ya * ya + yb * yb).sqrt())
        };
        assert!(hue_cos(blue, c0) > 0.99, "c0 drifted from theme accent");
        assert!(hue_cos(c0, c1) > 0.95, "c1 drifted out of theme hue");
        assert!(hue_cos(c0, c2) > 0.95, "c2 drifted out of theme hue");

        // A genuinely neutral/monochrome accent stays neutral instead of inventing orange.
        let gray = Color {
            r: 0.5,
            g: 0.5,
            b: 0.5,
            a: 1.0,
        };
        let [n0, n1, n2] = companion_highlight_colors(gray, true);
        for c in [n0, n1, n2] {
            assert!(
                oklab_chroma(c) < 0.01,
                "neutral theme glow should stay neutral, got chroma {}",
                oklab_chroma(c)
            );
        }
    }
}
