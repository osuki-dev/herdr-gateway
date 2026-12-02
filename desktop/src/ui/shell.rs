//! The window: sidebar, main pane, inspector and the title band in one
//! `SplitView`. The band is the session's header: its mark, title and state
//! on the leading side, its actions trailing, so nothing overlaps however
//! long the title gets.

use std::sync::Arc;

use rune::{col, el, row, text, Color, Cx, El, SurfaceFit};
use rune_kit::shell::{SidebarToggle, SplitView, Toolbar, INSPECTOR};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Card, ControlSize, IconButtonVariant, Kit, Menu,
    MenuItem,
};

use super::copy::{tr, tr_ref};
use super::{
    art, composer, home, inbox, sessions, settings, tasks, tiles, timeline, title_of, Activity,
    OpenMenu,
};
use super::{Mode, UiState};
use crate::branding::{APP_MARK_PNG, APP_NAME};
use crate::model::commands::Command;
use crate::theme::look::Look;

pub fn view(s: &UiState, cx: &mut Cx<UiState>, k: &Kit, layer: &mut Vec<El>) -> El {
    let look = s.look();
    let pane_gap = s.cfg.appearance.split_gap();
    let side_gap = if pane_gap > 1.0 { pane_gap } else { 0.0 };

    let scale = cx.env().scale;
    let plugin_drawer = s.right_open && s.active_plugin_drawer.is_some();
    let inspector_here = (s.right_open && s.mode == Mode::Session) || plugin_drawer;
    // A row's details take the right-hand slot while they are open; an open
    // terminal takes it over both, and the inspector comes last.
    let details = (s.mode == Mode::Session
        && s.active_plugin_page.is_none()
        && !plugin_drawer
        && s.inspect_pane.is_open())
    .then(|| timeline::detail_pane(s, k))
    .flatten();
    let term_in_drawer = s.term.mounted()
        && (s.term.open || (details.is_none() && !inspector_here))
        && !s.has_terminal_tile()
        && s.active_plugin_page.as_deref() != Some("terminal");
    let right_w = if term_in_drawer {
        s.term.pane.shown_width()
    } else if details.is_some() {
        s.inspect_pane.shown_width()
    } else if inspector_here {
        s.right.shown_width()
    } else {
        0.0
    };
    let right_open_any = right_w > 0.5;
    let tiled = s.mode == Mode::Session && s.in_split();
    let has_session_toolbar =
        s.mode == Mode::Session && !s.in_split() && s.active_plugin_page.is_none();
    let main_inner_edges = [false, right_open_any, false, s.sidebar.is_open()];
    let (main_radii, _) = docked_panel_corners(
        main_inner_edges,
        pane_gap,
        if s.active_plugin_page.is_some() {
            0.0
        } else {
            k.radius.lg
        },
    );

    let page = if let Some(pid) = s.active_plugin_page.as_deref() {
        let ctx = crate::plugin::PluginViewContext {
            s,
            k,
            look: &look,
            tile_id: "page",
            scale,
            surface: crate::plugin::PluginSlot::Page,
        };
        let content = s
            .plugins
            .get(pid)
            .and_then(|p| crate::plugin::window::render(p.as_ref(), &ctx, layer))
            .unwrap_or_else(|| el().key("empty-plugin-page"));
        let mut content = if pid == "terminal" {
            let scheme = if k.dark {
                crate::theme::color_scheme::ColorScheme::Dark
            } else {
                crate::theme::color_scheme::ColorScheme::Light
            };
            let alpha = if look.see_through {
                look.surface_alpha(SEE_THROUGH_CARD[usize::from(look.dark)])
            } else {
                look.surface_alpha(1.0)
            };
            content.fill(
                super::terminal_panel::surface(s, k, scheme)
                    .alpha(crate::theme::look::cap_wayland_panel_alpha(alpha)),
            )
        } else {
            content.fill(k.c.bg_base.alpha(look.surface_alpha(1.0)))
        };
        if pane_gap > 1.0 {
            let (radii, sides) = docked_panel_corners(main_inner_edges, pane_gap, k.radius.lg);
            content = content.corners(radii).clip_corners(radii);
            if sides.iter().any(|&bw| bw > 0.0) {
                content = content.border_sides(sides, k.c.border_muted);
            }
        }
        content = look.window_panel_material(content);
        super::card_stage("plugin-page", content)
    } else {
        match s.mode {
            // Composed for the card's size: the first frame guesses, the
            // layout read re-runs the view once the card is laid out.
            Mode::Home => home::view(
                s,
                k,
                cx.layout_size("main-pane").unwrap_or([1080.0, 860.0]),
                cx.layout_size("home-dock"),
                layer,
            ),
            Mode::Session if s.in_split() => tiles::view(
                s,
                k,
                tiles::toggle_clearance(s, crate::platform::titlebar_inset(cx.titlebar_inset())),
                right_open_any,
                scale,
                layer,
            ),
            Mode::Session => session(s, k, &look, layer),
            Mode::Inbox => {
                let ctx = crate::plugin::PluginViewContext {
                    s,
                    k,
                    look: &look,
                    tile_id: "inbox",
                    scale,
                    surface: crate::plugin::PluginSlot::Page,
                };
                s.plugins
                    .get("inbox")
                    .and_then(|p| p.render_surface(&ctx, layer))
                    .unwrap_or_else(|| inbox::view(s, k))
            }
            Mode::Tasks => {
                let ctx = crate::plugin::PluginViewContext {
                    s,
                    k,
                    look: &look,
                    tile_id: "tasks",
                    scale,
                    surface: crate::plugin::PluginSlot::Page,
                };
                s.plugins
                    .get("tasks")
                    .and_then(|p| p.render_surface(&ctx, layer))
                    .unwrap_or_else(|| tasks::view(s, k, layer))
            }
            Mode::Mao => {
                let ctx = crate::plugin::PluginViewContext {
                    s,
                    k,
                    look: &look,
                    tile_id: "mao",
                    scale,
                    surface: crate::plugin::PluginSlot::Page,
                };
                let content = s
                    .plugins
                    .get("mao")
                    .and_then(|p| crate::plugin::window::render(p.as_ref(), &ctx, layer))
                    .unwrap_or_else(|| super::orchestration::page_view(s, k, layer));
                let mut surface = content.fill(k.c.bg_base);
                if pane_gap > 1.0 {
                    surface = surface.clip_corners(main_radii);
                }
                super::card_stage("mao", surface)
            }
            Mode::Settings => {
                let ctx = crate::plugin::PluginViewContext {
                    s,
                    k,
                    look: &look,
                    tile_id: "settings",
                    scale,
                    surface: crate::plugin::PluginSlot::Page,
                };
                s.plugins
                    .get("settings")
                    .and_then(|p| p.render_surface(&ctx, layer))
                    .unwrap_or_else(|| settings::view(s, k, layer))
            }
        }
    };
    let mut main = col().key("main").w_full().h_full().min_h(0.0);
    // Only single-session mode stays inside `y = TOOLBAR_HEIGHT..window_h`.
    // Every other mode lifts by `-TOOLBAR_HEIGHT` to `y = 0` and clips its own
    // full-height bounds; clipping `"main"` there would slice off the top
    // `TOOLBAR_HEIGHT` band (including every split tile's header).
    if has_session_toolbar && pane_gap > 1.0 {
        main = main.clip_corners([0.0, 0.0, main_radii[2], main_radii[3]]);
    }
    // Pages cross-fade and lift a little as the mode changes.
    let page_key = match s.active_plugin_page.as_deref() {
        Some(pid) => format!("page-plugin-{pid}"),
        None => format!("page-{:?}", s.mode),
    };
    let page = look.arrive(page.key(page_key), 0);
    let main = main.child(page.grow(1.0).min_h(0.0));
    // Home is full-bleed artwork; a toolbar strip would sit as a band over
    // the hero. Settings / hub live in the sidebar footer there.
    let frame = super::panes::FRAME;
    let sidebar = col()
        .key("sidebar-frame")
        .pb(frame)
        .child(sessions::view(s, k, layer).w_full().grow(1.0).min_h(0.0));
    let mut split = SplitView::new(main)
        .sidebar(&s.sidebar, super::sidebar_pane, sidebar)
        .sidebar_padding(6.0, 6.0 + side_gap)
        .sidebar_leading(home_brand(
            s,
            k,
            &look,
            crate::platform::titlebar_inset(cx.titlebar_inset()),
        ));
    // Home has no toolbar of its own; its card still starts on the
    // sidebar's top row, as every page's does.
    // Settings, Inbox and Tasks have none either: their panes take the
    // whole card. Nor has split view: each pane's header is its toolbar.
    split = split.toolbar(
        if matches!(
            s.mode,
            Mode::Home | Mode::Settings | Mode::Inbox | Mode::Tasks | Mode::Mao
        ) || (s.mode == Mode::Session && s.in_split())
            || s.active_plugin_page.is_some()
        {
            Toolbar::new()
        } else {
            toolbar(s, k, &look, layer)
        },
    );
    // Each right-hand pane shares the same customizable gap/divider as the
    // sidebar and split tiles.
    let wash = if look.see_through {
        look.surface_alpha(SEE_THROUGH_FLOOR[usize::from(look.dark)])
    } else {
        0.0
    };
    if term_in_drawer {
        let scheme = if k.dark {
            crate::theme::color_scheme::ColorScheme::Dark
        } else {
            crate::theme::color_scheme::ColorScheme::Light
        };
        // The terminal's own background is its panel's floor, corner to
        // corner, a breath of the desktop through it as the card has.
        let alpha = if look.see_through {
            look.surface_alpha(SEE_THROUGH_CARD[usize::from(look.dark)])
        } else {
            look.surface_alpha(1.0)
        };
        let surface = super::terminal_panel::surface(s, k, scheme).alpha(alpha);
        let controls = crate::plugin::window_controls(
            s,
            k,
            s.cfg.general.language,
            "terminal",
            crate::plugin::PluginSlot::Drawer,
            layer,
        );
        let view = super::terminal_panel::view(s, k, scheme, scale, layer, controls);
        let ctx = crate::plugin::PluginViewContext::new(
            s,
            k,
            &look,
            "terminal-dock",
            scale,
            crate::plugin::PluginSlot::Drawer,
        );
        let view = crate::plugin::window::chrome("terminal", &ctx, view, layer);
        split = split.inspector(
            &s.term.pane,
            super::terminal_pane,
            right_panel(k, &look, wash, Some(surface), side_gap, view),
        );
    } else if let Some(pane) = details {
        split = split.inspector(
            &s.inspect_pane,
            super::inspect_pane,
            right_panel(k, &look, wash, None, side_gap, pane),
        );
    } else if inspector_here {
        let pid = s.active_plugin_drawer.as_deref().unwrap_or("git");
        let ctx = crate::plugin::PluginViewContext {
            s,
            k,
            look: &look,
            tile_id: "drawer",
            scale,
            surface: crate::plugin::PluginSlot::Drawer,
        };
        let drawer_content = s
            .plugins
            .get(pid)
            .and_then(|p| crate::plugin::window::render(p.as_ref(), &ctx, layer))
            .unwrap_or_else(|| super::git_panel::view(s, k, layer));
        split = split.inspector(
            &s.right,
            super::right_pane,
            right_panel(k, &look, wash, None, side_gap, drawer_content),
        );
    }
    let mut split = split
        .titlebar_inset(crate::platform::titlebar_inset(cx.titlebar_inset()))
        .flat_main(true)
        .frame_inset(0.0)
        .pane_motion(super::panes::motion())
        .reduced_motion(!look.motion || cx.is_reduced_motion())
        .sidebar_toggle(
            SidebarToggle::new()
                .size(ControlSize::Large)
                .in_header()
                .unread(s.waiting_count() > 0)
                .shortcut(super::keymap::sidebar_label()),
        );
    split = split.toolbar_in_panel();
    // The window floor, the theme's world on it, the sidebar's panel, and
    // the chrome over them: the shell itself lays no floor of its own.
    let home = s.mode == Mode::Home;
    let mut chrome = k.clone();
    chrome.c.bg_deep = k.c.bg_deep.alpha(0.0);
    // `card_floor`, `sidebar_panel`, `right_panel`, and `tiles` draw curved
    // borders that follow each panel's corner radii; suppress `SplitView`'s
    // unrounded `main-pane` border.
    chrome.c.border_muted = chrome.c.border_muted.alpha(0.0);
    let window = cx.layout_size("shell");
    if s.active_plugin_page.is_some() {
        chrome.radius.lg = 0.0;
    }
    if look.see_through {
        // The desktop shows around the panels; each lays its own floor, the
        // main card with the theme's wallpaper in it.
        chrome.c.bg_base = k.c.bg_base.alpha(0.0);
        if tiled {
            hide_card(&mut chrome);
        }
        let root = el()
            .key("window-stage")
            .w_full()
            .h_full()
            .child(sidebar_panel(
                s,
                k,
                look.surface_alpha(SEE_THROUGH_FLOOR[usize::from(look.dark)]),
                window,
            ))
            .children(
                (!tiled && s.active_plugin_page.is_none())
                    .then(|| {
                        card_floor(
                            s,
                            k,
                            window,
                            right_w,
                            look.surface_alpha(SEE_THROUGH_CARD[usize::from(look.dark)]),
                            true,
                        )
                    })
                    .flatten(),
            )
            .child(split.build(&chrome));
        return root.on_layout(|s: &mut UiState, r| s.fits.window = r[2]);
    }
    let mut stage = el().key("window-stage").w_full().h_full().fill(k.c.bg_deep);
    let mut panel_wash = 0.0;
    let mut main_alpha = 1.0;
    if let Some((backdrop, wash)) = backdrop(s, k, &look, window) {
        // The main card lets a breath of the wallpaper through (Home draws
        // its own stage over a clear card).
        main_alpha = if home {
            0.0
        } else {
            look.surface_alpha(CARD_ALPHA)
        };
        stage = stage.child(backdrop);
        if home {
            // Home keeps the wallpaper whole; the sidebar's lists read over
            // a calmer patch of it, inside their panel.
            panel_wash = wash;
        } else {
            stage = stage.child(
                el().key("window-wash")
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .fill(k.c.bg_deep.alpha(wash))
                    .a11y_hidden(),
            );
        }
    }
    if tiled || s.active_plugin_page.is_none() {
        chrome.c.bg_base = chrome.c.bg_base.alpha(0.0);
    } else {
        chrome.c.bg_base = k.c.bg_base.alpha(main_alpha);
    }
    if tiled {
        hide_card(&mut chrome);
    }
    let root = stage
        .child(sidebar_panel(s, k, panel_wash, window))
        .children(
            (!tiled && s.active_plugin_page.is_none())
                .then(|| card_floor(s, k, window, right_w, main_alpha, false))
                .flatten(),
        )
        .child(split.build(&chrome));
    // The window's width bounds the right-hand panes (`UiState::fit_panes`).
    root.on_layout(|s: &mut UiState, r| s.fits.window = r[2])
}

/// Corner radii `[top_left, top_right, bottom_right, bottom_left]` and border
/// widths `[top, right, bottom, left]` for a docked panel whose
/// `inner_edges = [top, right, bottom, left]` face see-through gaps.
///
/// Any corner touching at least one interior gap (`it || il`, etc.) rounds to
/// `r` so separated panels keep crisp `k.radius.lg` curves; outer window
/// corners stay `0.0` so the OS/compositor window mask clips them cleanly.
pub(super) fn docked_panel_corners(
    inner_edges: [bool; 4],
    split_gap: f32,
    r: f32,
) -> ([f32; 4], [f32; 4]) {
    if split_gap <= 1.0 || r <= 0.0 {
        return ([0.0; 4], [0.0; 4]);
    }
    let [it, ir, ib, il] = inner_edges;
    let radii = [
        if it || il { r } else { 0.0 },
        if it || ir { r } else { 0.0 },
        if ib || ir { r } else { 0.0 },
        if ib || il { r } else { 0.0 },
    ];
    let sides = [
        if it || radii[0] > 0.0 || radii[1] > 0.0 {
            1.0
        } else {
            0.0
        },
        if ir || radii[1] > 0.0 || radii[2] > 0.0 {
            1.0
        } else {
            0.0
        },
        if ib || radii[2] > 0.0 || radii[3] > 0.0 {
            1.0
        } else {
            0.0
        },
        if il || radii[0] > 0.0 || radii[3] > 0.0 {
            1.0
        } else {
            0.0
        },
    ];
    (radii, sides)
}

/// The main card drawn by nothing: no floor, no hairline (split view, whose
/// panes are the cards).
fn hide_card(chrome: &mut Kit) {
    chrome.c.bg_base = chrome.c.bg_base.alpha(0.0);
    chrome.c.border_muted = chrome.c.border_muted.alpha(0.0);
}

/// The least of the window floor that returns under the sidebar's lists,
/// so a picture there is felt rather than read (light, dark): a picture
/// over a light floor reads louder.
const SIDEBAR_WASH: [f32; 2] = [0.62, 0.4];

/// The main card's opacity over the window's wallpaper outside Home.
const CARD_ALPHA: f32 = 0.9;

/// On a see-through window, how much of the window floor each panel lays
/// over the (compositor-blurred) desktop before its own surface (light,
/// dark): enough that its words read over any desktop.
const SEE_THROUGH_FLOOR: [f32; 2] = [0.82, 0.78];
/// A single tint for the main card leaves the desktop visible through it.
const SEE_THROUGH_CARD: [f32; 2] = [0.86, 0.82];

/// The main card's floor: rounds every corner facing an interior gap (`sidebar`
/// or `right_panel` when `split_gap > 1.0`) while keeping outer window edges
/// flush. Rides the panes' spring as the sidebar and right-hand pane open.
fn card_floor(
    s: &UiState,
    k: &Kit,
    window: Option<[f32; 2]>,
    right_w: f32,
    fill_alpha: f32,
    with_backdrop: bool,
) -> Option<El> {
    let [w, h] = window?;
    let left = if s.sidebar.is_open() {
        s.sidebar.width()
    } else {
        0.0
    };
    let right = right_w;
    let (cw, ch) = ((w - left - right).max(0.0), h.max(0.0));
    let pane_gap = s.cfg.appearance.split_gap();
    let (radii, sides) = docked_panel_corners(
        [false, right > 0.5, false, s.sidebar.is_open()],
        pane_gap,
        k.radius.lg,
    );
    let fill_alpha = crate::theme::look::cap_wayland_panel_alpha(fill_alpha);
    let mut floor = el()
        .key("card-floor")
        .pin(Some(left), Some(0.0), Some(right), Some(0.0))
        .fill(k.c.bg_base.alpha(fill_alpha))
        .motion(super::panes::SPRING)
        .a11y_hidden();
    if pane_gap > 1.0 {
        floor = floor.corners(radii).clip_corners(radii);
        if sides.iter().any(|&bw| bw > 0.0) {
            floor = floor.border_sides(sides, k.c.border_muted);
        }
    }
    floor = s.look().window_panel_material(floor);
    let wall = with_backdrop
        .then(|| {
            s.images.as_ref().and_then(|images| {
                let art = crate::theme::apply::backdrop(s.scheme(), s.mode == Mode::Home)?;
                (art.look.opacity > 0.01).then(|| {
                    art::place(images, &art, "window-backdrop", cw, ch)
                        .absolute(0.0, 0.0)
                        .opacity(art.look.opacity)
                        .opacity_motion(crate::theme::look::MOVE)
                })
            })
        })
        .flatten();
    Some(floor.children(wall))
}

/// How much of the page colour the sidebar's panel lays over the window
/// floor (light, dark): a half step between the floor and the main card,
/// so the card stays the one surface that leads.
const SIDEBAR_TINT: [f32; 2] = [0.62, 0.5];

/// The sidebar's panel: a flush surface behind its contents from top to bottom
/// along the window's leading edge, rounding its trailing corners when
/// separated by a see-through `split_gap > 1.0` and collapsing to a 1pt
/// hairline divider at `1pt`.
fn sidebar_panel(s: &UiState, k: &Kit, wash: f32, window: Option<[f32; 2]>) -> El {
    let open = s.sidebar.is_open();
    let motion = if s.sidebar.is_resizing() {
        rune::Spring::NONE
    } else {
        super::panes::SPRING
    };
    let look = s.look();
    let pane_gap = s.cfg.appearance.split_gap();
    let side_gap = if pane_gap > 1.0 { pane_gap } else { 0.0 };
    let width = (s.sidebar.width() - side_gap).max(0.0);
    let (radii, sides) = docked_panel_corners([false, true, false, false], pane_gap, k.radius.lg);
    // Composite the theme surface in the same layer as the workspace so the
    // sidebar also picks up palette changes when the OS appearance stays put.
    let fill_alpha = crate::theme::look::cap_wayland_panel_alpha(if !look.glass {
        1.0
    } else if look.see_through {
        look.sidebar_alpha(SIDEBAR_TINT[usize::from(look.dark)])
    } else {
        let tint = look.sidebar_alpha(SIDEBAR_TINT[usize::from(look.dark)]);
        (wash + (1.0 - wash) * tint).min(1.0)
    });
    let mut panel = col()
        .key("sidebar-panel")
        .fill(k.c.layer_01.alpha(fill_alpha));
    if pane_gap > 1.0 {
        panel = panel
            .corners(radii)
            .clip_corners(radii)
            .border_sides(sides, k.c.border_muted);
    } else {
        panel = panel
            .clip_soft(0.0)
            .border_sides([0.0, 1.0, 0.0, 0.0], k.c.border_muted);
    }
    panel = look.window_panel_material(panel);
    if let (true, Some(images), Some([_, h])) = (open && look.glass, s.images.as_ref(), window) {
        // In see-through mode the window wallpaper only covers the main card.
        let cover = crate::theme::apply::sidebar_cover(s.scheme()).or_else(|| {
            look.see_through
                .then(|| crate::theme::apply::backdrop(s.scheme(), s.mode == Mode::Home))
                .flatten()
        });
        if let Some(cover) = cover {
            let opacity = crate::theme::look::safe_art_opacity(
                k.c.layer_01,
                &[(k.c.text_base, 4.5), (k.c.text_muted, 4.5)],
                cover.look.opacity,
            );
            if opacity > 0.01 {
                panel = panel.child(
                    art::cover(images, &cover, "sidebar-art", width, h.max(0.0))
                        .absolute(0.0, 0.0)
                        .opacity(opacity),
                );
            }
        }
    }
    panel
        .pin(Some(0.0), Some(0.0), None, Some(0.0))
        .w(width)
        .opacity(if open { 1.0 } else { 0.0 })
        .opacity_motion(super::panes::SPRING)
        .motion(motion)
        .a11y_hidden()
}

/// A side panel's surface: the window floor at `wash`, the page colour over
/// it at the sidebar's tint, rounding its leading corners when separated by
/// `side_gap > 0` and collapsing to a 1pt leading hairline divider at `1pt`.
fn panel_surface(k: &Kit, look: &Look, key: &str, wash: f32, side_gap: f32) -> El {
    let tint = look.sidebar_alpha(SIDEBAR_TINT[usize::from(look.dark)]);
    let gap = if side_gap > 0.0 { side_gap } else { 1.0 };
    let (radii, sides) = docked_panel_corners([false, false, false, true], gap, k.radius.lg);
    let surface = col()
        .key(key.to_string())
        .fill(
            k.c.bg_deep
                .alpha(crate::theme::look::cap_wayland_panel_alpha(wash)),
        )
        .child(
            el().key(format!("{key}-tint"))
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .fill(k.c.bg_base.alpha(tint))
                .a11y_hidden(),
        );
    if side_gap > 0.0 {
        surface
            .corners(radii)
            .clip_corners(radii)
            .border_sides(sides, k.c.border_muted)
    } else {
        surface
            .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_muted)
            .clip_soft(0.0)
    }
}

/// A right-hand pane flush against the window's top, trailing, and bottom edges,
/// separated from the main workspace by `side_gap` (`0.0` at 1pt hairline, or
/// the customizable see-through gap when `> 1pt`).
fn right_panel(
    k: &Kit,
    look: &Look,
    wash: f32,
    surface: Option<Color>,
    side_gap: f32,
    content: El,
) -> El {
    let mut panel = panel_surface(k, look, "right-panel", wash, side_gap);
    if let Some(surface) = surface {
        let gap = if side_gap > 0.0 { side_gap } else { 1.0 };
        let (radii, sides) = docked_panel_corners([false, false, false, true], gap, k.radius.lg);
        let surface = surface.alpha(crate::theme::look::cap_wayland_panel_alpha(surface.a));
        panel = col().key("right-panel").fill(surface);
        panel = if side_gap > 0.0 {
            panel
                .corners(radii)
                .clip_corners(radii)
                .border_sides(sides, k.c.border_muted)
        } else {
            panel
                .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_muted)
                .clip_soft(0.0)
        };
    }
    panel = look.window_panel_material(panel);
    col()
        .key("right-frame")
        .w_full()
        .h_full()
        .pl(side_gap)
        .child(
            panel
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(content.w_full().h_full().min_h(0.0)),
        )
}

/// The theme's wallpaper across the whole window, behind sidebar and card:
/// `home.wallpaper` on Home, `shell.wallpaper` elsewhere, placed as the pack
/// asks at its opacity. With it, how much of the floor to lay back over the
/// sidebar so its text keeps its contrast over any picture. None under
/// reduce transparency: the chrome stays solid.
fn backdrop(s: &UiState, k: &Kit, look: &Look, window: Option<[f32; 2]>) -> Option<(El, f32)> {
    if !look.glass {
        return None;
    }
    let images = s.images.as_ref()?;
    let art = crate::theme::apply::backdrop(s.scheme(), s.mode == Mode::Home)?;
    let [w, h] = window?;
    let opacity = art.look.opacity;
    if opacity <= 0.01 {
        return None;
    }
    let wash = crate::theme::look::wash_for(
        k.c.bg_deep,
        &[(k.c.text_base, 4.5), (k.c.text_muted, 4.5)],
        opacity,
    )
    .max(SIDEBAR_WASH[usize::from(look.dark)]);
    Some((
        art::place(images, &art, "window-backdrop", w, h)
            .absolute(0.0, 0.0)
            .opacity(opacity)
            .opacity_motion(crate::theme::look::MOVE),
        wash,
    ))
}

/// Mark + name in the sidebar title bar; press returns to Home. The mark
/// carries a soft accent glow: the one lit thing in the chrome.
fn home_brand(s: &UiState, k: &Kit, look: &Look, lights: f32) -> El {
    let language = s.cfg.general.language;
    // Keep a fixed cross-size: the titlebar row stretches children to its full
    // height, and a stretched text run top-aligns while the mark stays centred.
    const MARK: f32 = 20.0;
    const MARK_RADIUS: f32 = 4.5;
    let mark = match s.images.as_ref() {
        Some(images) => art::picture(images, Arc::<[u8]>::from(APP_MARK_PNG), SurfaceFit::Fill)
            .key("home-mark")
            .w(MARK)
            .h(MARK)
            .radius(MARK_RADIUS)
            .clip_rounded(MARK_RADIUS),
        None => el()
            .key("home-mark")
            .w(MARK)
            .h(MARK)
            .radius(MARK_RADIUS)
            .fill(k.c.bg_accent),
    };
    let mark = look.glow(mark, k.c.bg_accent, 0.35);
    // With no window controls at the leading edge the mark lines up with
    // the rows' icons below it; past traffic lights it keeps a small gap.
    let lead = if lights > 0.0 { 6.0 } else { 12.0 };
    let width = rune::memo::layout_with("sidebar-frame", |r| r[2])
        .unwrap_or_else(|| s.sidebar.shown_width());
    let name_width = rune::text::measure(APP_NAME, &[], k.ty.ui_medium, None).0;
    let show_name = width >= lights + lead + MARK + 8.0 + name_width + 48.0;
    row()
        .key("home-brand")
        .ml(lead)
        .gap(8.0)
        .h(MARK)
        .center_y()
        .role("button")
        .label(tr_ref(language, "Home"))
        .child(mark)
        .children(show_name.then(|| {
            text(APP_NAME)
                .key("home-name")
                .font(k.ty.ui_medium.lh(MARK))
                .color(if s.mode == Mode::Home {
                    k.c.text_base
                } else {
                    k.c.text_muted
                })
        }))
        .on_press(|s: &mut UiState| s.go(Mode::Home))
}

fn page_title(s: &UiState) -> String {
    let language = s.cfg.general.language;
    match s.mode {
        Mode::Home => tr(language, "New session"),
        Mode::Inbox => tr(language, "Inbox"),
        Mode::Tasks => tr(language, "Tasks"),
        Mode::Mao => tr(language, "Shepherd · Orchestration"),
        Mode::Settings => tr(language, "Settings"),
        Mode::Session => s
            .current()
            .map_or_else(|| s.status.clone(), super::title_of),
    }
}

fn status_interesting(status: &str) -> bool {
    let s = status.trim();
    !(s.is_empty()
        || s == "Starting…"
        || s == "Sent"
        || s == "Demo"
        || s.starts_with("Opening ")
        || s.starts_with("Theme: ")
        || s.ends_with(" messages")
        || s.ends_with(" agent(s) discovered"))
}

/// The session's identity on the band's leading side: mark, title, agent
/// and model, branch, and what it is doing.
fn session_identity(s: &UiState, k: &Kit, look: &Look) -> El {
    let language = s.cfg.general.language;
    let mut line = row()
        .key("session-identity")
        .gap(10.0)
        .center_y()
        .shrink()
        .min_w(0.0);
    let Some(info) = s.current() else {
        return line.child(
            text(s.status.clone())
                .font(k.ty.ui_medium)
                .color(k.c.text_muted)
                .truncate(),
        );
    };
    let activity = s.activity(info);
    let mut meta = vec![s.agent_name(&info.agent_id)];
    if let Some(m) = &info.model {
        let name = super::labels::format_model_name(m, "", None);
        if !name.is_empty() {
            meta.push(name);
        }
    }
    if let Some(folder) = UiState::folder_name(info) {
        meta.push(folder);
    }

    line = line
        .child(
            look.glow(
                el().key("session-mark")
                    .size(26.0, 26.0)
                    .radius(k.radius.md)
                    .fill(super::agents::color(&info.agent_id, s.dark).alpha(0.14))
                    .center()
                    .child(super::agents::mark(&info.agent_id, 16.0, s.dark)),
                super::agents::color(&info.agent_id, s.dark),
                if activity == Activity::Working {
                    0.45
                } else {
                    0.0
                },
            )
            .a11y_hidden(),
        )
        .child(
            col()
                .key("session-words")
                .gap(0.0)
                .shrink()
                .min_w(0.0)
                .child(
                    text(title_of(info))
                        .key("session-title")
                        .font(k.ty.ui_medium.lh(17.0))
                        .color(k.c.text_base)
                        .truncate(),
                )
                .child({
                    let mut meta_row = row().gap(6.0).center_y();
                    meta_row = meta_row.child(
                        text(meta.join(" · "))
                            .key("session-meta")
                            .font(k.ty.caption().lh(14.0))
                            .color(k.c.text_faint)
                            .truncate(),
                    );
                    meta_row
                }),
        );
    if activity != Activity::Idle {
        let word = super::Fit::of("main") == super::Fit::Wide;
        line = line.child(super::activity_mark(k, look, activity, language, word));
    }
    line
}

/// Fork, Compact, Rename, Pin and Delete: the session header's overflow.
fn session_more(s: &UiState, k: &Kit, layer: &mut Vec<El>, asid: &str, busy: bool) -> El {
    let language = s.cfg.general.language;
    let open = s.menu == Some(OpenMenu::SessionMore);
    let (rename_id, delete_id, pin_id) = (asid.to_string(), asid.to_string(), asid.to_string());
    let (fork_id, compact_id) = (asid.to_string(), asid.to_string());
    let pinned = s.cfg.general.pinned.iter().any(|p| p == asid);
    Menu::new("session-more")
        .trigger(
            super::icons::header_button(&super::icons::MORE, tr_ref(language, "More"))
                .expanded(open)
                .on_press(move |s: &mut UiState| {
                    s.menu = (!open).then_some(OpenMenu::SessionMore);
                })
                .build(k)
                .key("session-more-btn"),
        )
        .open(open)
        .on_close(|s: &mut UiState| s.menu = None)
        .item(
            MenuItem::new(tr(language, "Fork session")).on_select(move |s: &mut UiState| {
                s.menu = None;
                s.send(Command::ForkSession {
                    asid: muqun_gateway::agents::AgentSessionId(fork_id.clone()),
                    message_id: None,
                });
            }),
        )
        .item(
            MenuItem::new(tr(language, "Compact history"))
                .disabled(busy)
                .on_select(move |s: &mut UiState| {
                    s.menu = None;
                    s.send(Command::CompactSession {
                        asid: muqun_gateway::agents::AgentSessionId(compact_id.clone()),
                    });
                }),
        )
        .separator()
        .item(
            MenuItem::new(tr(language, "Rename…")).on_select(move |s: &mut UiState| {
                s.menu = None;
                let title = s
                    .session_by_id(&rename_id)
                    .map(title_of)
                    .unwrap_or_default();
                s.rename_asid = Some(rename_id.clone());
                s.rename_edit = rune::TextEdit::new(title);
                s.rename_edit.focused = true;
            }),
        )
        .item(
            MenuItem::new(if pinned {
                tr(language, "Unpin")
            } else {
                tr(language, "Pin")
            })
            .on_select(move |s: &mut UiState| {
                s.menu = None;
                s.edit(crate::config::ConfigEdit::TogglePin(pin_id.clone()));
            }),
        )
        .separator()
        .item(
            MenuItem::new(tr(language, "Delete session"))
                .danger(true)
                .on_select(move |s: &mut UiState| {
                    s.menu = None;
                    s.send(Command::DeleteSession(
                        muqun_gateway::agents::AgentSessionId(delete_id.clone()),
                    ));
                }),
        )
        .build(k, layer)
}

fn toolbar(s: &UiState, k: &Kit, look: &Look, layer: &mut Vec<El>) -> Toolbar {
    let language = s.cfg.general.language;
    let mut bar = Toolbar::new();
    match s.mode {
        Mode::Session => {
            bar = bar.leading(session_identity(s, k, look));
            let asid = s.selected.clone().unwrap_or_default();
            let busy = s.busy();
            // A squeezed column keeps the title readable: Split folds away
            // (Ctrl+\\ still splits), then the change count.
            let fit = super::Fit::of("main");
            if fit == super::Fit::Wide {
                bar = bar.trailing(
                    super::icons::header_button(
                        &super::icons::ADD_PANE,
                        tr_ref(language, "Split view"),
                    )
                    .disabled(asid.is_empty())
                    .help(tr_ref(language, "Open another session beside this one"))
                    .shortcut(super::keymap::label(super::keymap::Action::AddSplit))
                    .on_press(|s: &mut UiState| s.split())
                    .build(k)
                    .key("split-session"),
                );
            }
            if !asid.is_empty() {
                for btn in s.plugins.render_session_header_actions(s, k, None) {
                    bar = bar.trailing(btn);
                }
                bar = bar.trailing(session_more(s, k, layer, &asid, busy));
            }
        }
        _ => {
            bar = bar.title(page_title(s));
            if status_interesting(&s.status) {
                bar = bar.trailing(
                    Badge::new(s.status.clone())
                        .variant(BadgeVariant::Subtle)
                        .build(k)
                        .key("status"),
                );
            }
        }
    }
    bar.trailing(right_panel_toggle(s, k))
}

pub(super) fn right_panel_toggle(s: &UiState, k: &Kit) -> El {
    let open = s.right_panel_open();
    let label = tr_ref(
        s.cfg.general.language,
        if open {
            "Hide right panel"
        } else {
            "Show right panel"
        },
    );
    super::icons::header_button(&INSPECTOR, label)
        .variant(if open {
            IconButtonVariant::Contrast
        } else {
            IconButtonVariant::GhostMuted
        })
        .on_press_tx(|s: &mut UiState, tx: &mut rune::Tx| {
            s.toggle_right_panel();
            if s.term.open {
                s.focus_terminal_tx(tx);
            } else if !s.right_panel_open() {
                if s.in_split() {
                    s.focus_pane_input(tx);
                } else if s.mode == Mode::Session {
                    tx.focus("draft", false);
                }
            }
        })
        .build(k)
        .key("dock-toggle")
}

/// A hairline of light under the title band, in the session agent's colour.
pub fn light_rule(k: &Kit, color: rune::Color, strength: f32) -> El {
    el().key("light-rule")
        .w_full()
        .h(1.0)
        .fill(k.c.border_muted)
        .linear_gradient(
            std::f32::consts::FRAC_PI_2,
            [
                (0.0, color.alpha(0.0)),
                (0.25, color.alpha(0.75 * strength)),
                (0.75, color.alpha(0.75 * strength)),
                (1.0, color.alpha(0.0)),
            ],
        )
        .a11y_hidden()
}

fn session(s: &UiState, k: &Kit, look: &Look, layer: &mut Vec<El>) -> El {
    let body = if s.diff_view_open() {
        timeline::changes(s, k)
    } else {
        timeline::view(s, k)
    };
    let body = body
        .on_drop_files(|s: &mut UiState, files, _| composer::attach_dropped_files(s, files))
        .on_drop_hover(|s: &mut UiState, over, _| s.drop_hover = over);
    let mut page = col().key("session").w_full().min_h(0.0);
    if let Some(info) = s.current() {
        let working = s.activity(info) == Activity::Working;
        let color = super::agents::color(&info.agent_id, s.dark);
        let rule = light_rule(k, color, if working { 1.0 } else { 0.45 });
        page = page.child(if working { look.pulse(rule) } else { rule });
    }
    if s.revert_staged {
        page = page.child(revert_banner(s, k));
    }
    let chat = col()
        .key("session-chat")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .min_h(0.0)
        .child(body)
        .child(composer::view(s, k, layer));
    let main = match (s.active_tile_inline_panel(), s.selected.as_deref()) {
        (Some(panel), Some(asid)) => row()
            .key("session-split-body")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(chat)
            .child(super::git_panel::tile_inline_drawer(
                s, k, layer, s.focus, asid, panel, 380.0,
            )),
        _ => chat.w_full(),
    };
    page.children(s.plugins.render_session_banners(s, k))
        .child(main)
}

fn revert_banner(s: &UiState, k: &Kit) -> El {
    let language = s.cfg.general.language;
    Card::new()
        .accent(k.c.warning.icon)
        .title(tr_ref(language, "Rollback staged"), None)
        .description(tr(
            language,
            "Confirm to restore files to the marked message, or cancel.",
        ))
        .action(
            Button::new(tr_ref(language, "Confirm"))
                .variant(ButtonVariant::Submit)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut UiState| {
                    if let Some(asid) = s.selected.clone() {
                        s.send(Command::CommitRevert {
                            asid: muqun_gateway::agents::AgentSessionId(asid),
                        });
                    }
                })
                .build(k)
                .key("revert-commit"),
        )
        .action(
            Button::new(tr_ref(language, "Cancel"))
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut UiState| {
                    if let Some(asid) = s.selected.clone() {
                        s.send(Command::ClearRevert {
                            asid: muqun_gateway::agents::AgentSessionId(asid),
                        });
                    }
                })
                .build(k)
                .key("revert-clear"),
        )
        .build(k)
        .key("revert-banner")
        .mx(16.0)
        .mt(8.0)
}
