//! Native launch intro: calm theme backdrop reveal, hero settle, theme title,
//! then a seamless dissolve into the loaded workspace without double-stacked
//! wallpapers or decode pop-in flashes.

use super::art;
use crate::theme::{color_scheme::ColorScheme, look::Look};
use rune::{col, el, row, text, El, ImageCache, Spring};
use rune_kit::Kit;

// App motion tokens: micro 150, short 200, medium 300, long 400 ms.
const HOLD: f32 = 0.85;
const DEADLINE: f32 = 1.25;
const EXIT: f32 = 0.28;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplashKind {
    Boot,
    Theme,
}

#[derive(Debug, Clone)]
pub struct Splash {
    pub kind: SplashKind,
    pub elapsed: f32,
    origin: Option<f64>,
    exit_at: Option<f32>,
    landing: std::cell::Cell<Option<[f32; 4]>>,
    art_ready_at: std::cell::Cell<Option<f32>>,
}

impl Splash {
    pub fn start(kind: SplashKind) -> Self {
        Self {
            kind,
            elapsed: 0.0,
            origin: None,
            exit_at: None,
            landing: Default::default(),
            art_ready_at: Default::default(),
        }
    }
    pub fn data_ready(kind: SplashKind, agents_seen: bool, hub_ready: bool) -> bool {
        kind == SplashKind::Theme || (agents_seen && hub_ready)
    }
    pub fn tick(&mut self, t: f64, agents_seen: bool, hub_ready: bool) -> bool {
        let origin = *self.origin.get_or_insert(t - self.elapsed as f64);
        self.elapsed = self.elapsed.max((t - origin).max(0.0) as f32);
        if self.exit_at.is_none()
            && ((Self::data_ready(self.kind, agents_seen, hub_ready) && self.elapsed >= HOLD)
                || self.elapsed >= DEADLINE)
        {
            self.exit_at = Some(self.elapsed);
        }
        self.exit_at.is_none_or(|at| self.elapsed - at < EXIT)
    }

    pub fn view(
        &self,
        images: &ImageCache,
        k: &Kit,
        look: &Look,
        scheme: ColorScheme,
    ) -> Option<El> {
        // Freeze the measured destination before travel starts. A late Home
        // layout must not redirect the artwork in the middle of its flight.
        if self.elapsed <= 0.16 {
            self.landing
                .set(rune::memo::window_layout_with("home-figure", |mut r| {
                    // Home lifts its stage under the empty toolbar using a
                    // visual offset; Rune's layout reads exclude transforms.
                    r[1] -= rune_kit::shell::TOOLBAR_HEIGHT;
                    r
                }));
        }
        let exit = self
            .exit_at
            .map_or(0.0, |at| ((self.elapsed - at) / EXIT).clamp(0.0, 1.0));
        if exit >= 1.0 {
            return None;
        }
        Some(stage(
            images,
            k,
            look,
            scheme,
            self.elapsed,
            self.landing.get(),
            &self.art_ready_at,
            exit,
        ))
    }
}

fn beat(t: f32, start: f32, duration: f32) -> f32 {
    ((t - start) / duration).clamp(0.0, 1.0)
}
fn ease(t: f32) -> f32 {
    1.0 - (1.0 - t).powi(3)
}

#[allow(clippy::too_many_arguments)]
fn stage(
    images: &ImageCache,
    k: &Kit,
    look: &Look,
    scheme: ColorScheme,
    t: f32,
    landing: Option<[f32; 4]>,
    art_ready_at: &std::cell::Cell<Option<f32>>,
    exit: f32,
) -> El {
    let [w, h] =
        rune::memo::layout_with("theme-splash", |r| [r[2], r[3]]).unwrap_or([1120.0, 760.0]);
    let center = [w * 0.5, h * 0.44];
    let leave = ease(exit);
    let accent = k.c.bg_accent;

    let wallpaper = crate::theme::apply::backdrop(scheme, landing.is_some())
        .or_else(|| crate::theme::apply::backdrop(scheme, true));
    let launch_art = crate::theme::apply::launch(scheme);
    let home_art = landing.and_then(|_| crate::theme::apply::home_artwork(scheme));

    // Gate artwork fade-in on actual decoded pixels so large custom theme
    // wallpapers/illustrations never pop in harshly mid-animation.
    let decoded = [&wallpaper, &launch_art, &home_art]
        .into_iter()
        .flatten()
        .all(|a| art::image(images, &a.bytes).size().is_some());
    if decoded && art_ready_at.get().is_none() {
        art_ready_at.set(Some(t));
    }
    let ready_at = art_ready_at.get();
    let art_fade = if !look.motion {
        if decoded {
            1.0
        } else {
            0.0
        }
    } else if let Some(at) = ready_at {
        ease(beat(t, at, 0.24))
    } else {
        0.0
    };
    let lift_start = ready_at.unwrap_or(0.0) + 0.14;
    let lift = if look.motion {
        ease(beat(t, lift_start, 0.48))
    } else {
        1.0
    };

    let side = (h * 0.36).clamp(120.0, 280.0).min(w * 0.6);
    let start = [center[0] - side * 0.5, center[1] - side * 0.5, side, side];
    let destination = landing.unwrap_or(start);
    let rise_offset = if look.motion && landing.is_none() {
        (1.0 - art_fade) * 10.0
    } else {
        0.0
    };
    let hero_rect = [
        start[0] + (destination[0] - start[0]) * lift,
        start[1] + (destination[1] - start[1]) * lift + rise_offset,
        start[2] + (destination[2] - start[2]) * lift,
        start[3] + (destination[3] - start[3]) * lift,
    ];

    // Single matched full-window backdrop (never double-stacked) so dissolving
    // into the workspace matches the theme wallpaper opacity 1:1 with zero flash.
    let mut world = el()
        .key("launch-world")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(k.c.bg_base)
        .child(look.light("launch-primary-field", [0.3, 0.35], [0.8, 0.8], accent))
        .child(look.light("launch-info-field", [0.85, 0.75], [0.7, 0.8], k.c.info.icon));
    if let Some(wallpaper) = wallpaper.as_ref() {
        let settle = if look.motion {
            1.025 - 0.025 * ease(beat(t, ready_at.unwrap_or(0.0), 0.65))
        } else {
            1.0
        };
        world = world.child(
            art::cover(images, wallpaper, "launch-window-wallpaper", w, h)
                .absolute(0.0, 0.0)
                .opacity(wallpaper.look.opacity * art_fade)
                .scale(settle),
        );
    }

    let draw_hero = |art: Option<&crate::theme::apply::Art>, key: &str, rect: [f32; 4]| {
        let [x, y, width, height] = rect;
        let picture = if let Some(art) = art {
            if landing.is_some() && !art.look.cover {
                let (picture, _) = art::contained(images, art, width, height);
                let overlap = (height * 0.1).clamp(24.0, 64.0);
                picture
                    .clip_fade(width * 0.04, 0.0, width * 0.04, overlap + height * 0.14)
                    .opacity(art.look.opacity)
            } else {
                art::place(images, art, key, width, height)
                    .clip_fade(
                        0.0,
                        0.0,
                        0.0,
                        if landing.is_some() {
                            height * 0.45
                        } else {
                            0.0
                        },
                    )
                    .opacity(art.look.opacity)
            }
        } else if let Some(bytes) = crate::theme::apply::identity().logo {
            art::picture(images, bytes, rune::SurfaceFit::Fit).size(width, height)
        } else {
            art::picture(images, crate::branding::APP_ICON_PNG, rune::SurfaceFit::Fit)
                .size(width, height)
        };
        el().key(key.to_string())
            .absolute(x, y)
            .size(width, height)
            .child(picture)
    };

    let hero_scale = if look.motion {
        0.96 + 0.04 * art_fade
    } else {
        1.0
    };
    let same_hero = match (&launch_art, &home_art) {
        (Some(a), Some(b)) => std::sync::Arc::ptr_eq(&a.bytes, &b.bytes),
        _ => false,
    };
    let mut hero = el()
        .key("launch-hero")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0));
    if let Some(home) = home_art.as_ref().filter(|_| !same_hero) {
        hero = hero
            .child(
                draw_hero(launch_art.as_ref(), "launch-source", hero_rect)
                    .opacity(art_fade * (1.0 - lift))
                    .scale(hero_scale),
            )
            .child(
                draw_hero(Some(home), "launch-landing", hero_rect)
                    .opacity(art_fade * lift)
                    .scale(hero_scale),
            );
    } else {
        hero = hero.child(
            draw_hero(
                launch_art.as_ref().or(home_art.as_ref()),
                "launch-source",
                hero_rect,
            )
            .opacity(art_fade)
            .scale(hero_scale),
        );
    }

    let name = crate::theme::apply::current_title()
        .map(|x| x.0)
        .unwrap_or_else(|| crate::branding::APP_NAME.to_string());
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated = name.chars().count() > 32;
    let mut name: String = name.chars().take(32).collect();
    if truncated {
        name = name.chars().take(31).chain(['…']).collect();
    }
    let title_alpha = if look.motion {
        ease(beat(t, 0.08, 0.28))
    } else {
        1.0
    };
    let prompt = col()
        .key("launch-prompt")
        .absolute(0.0, h * 0.77)
        .w_full()
        .items_center()
        .opacity(title_alpha * (1.0 - leave))
        .child(
            row()
                .gap(8.0)
                .center_y()
                .child(text("›").font(k.ty.mono).color(accent))
                .child(text(name).font(k.ty.mono).color(k.c.text_base)),
        );

    el().key("theme-splash")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .clip_soft(0.0)
        .motion(Spring::NONE)
        .opacity(1.0 - leave)
        .child(world)
        .child(hero)
        .child(prompt)
        .on_press(|s: &mut super::UiState| {
            if s.splash.as_ref().is_some_and(|intro| intro.elapsed >= 0.3) {
                s.splash = None;
            }
        })
        .a11y_hidden()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn readiness_holds_the_intro_but_a_dead_hub_cannot_block_the_workspace() {
        let mut ready = Splash::start(SplashKind::Boot);
        assert!(ready.tick(10.0, true, true));
        assert!(ready.tick(10.7, true, true));
        assert!(ready.exit_at.is_none());
        assert!(ready.tick(10.9, true, true));
        assert!(!ready.tick(11.2, true, true));
        let mut offline = Splash::start(SplashKind::Boot);
        assert!(offline.tick(0.0, false, false));
        assert!(offline.tick(1.25, false, false));
        assert!(!offline.tick(1.55, false, false));
    }
}
