//! Pictures in the timeline: where a message's or a tool's images are on
//! disk (App `MessageAttachments` / `ToolFiles`), the thumbnails, and the
//! full-size zoom a click opens (App `image-preview-modal`).

use std::path::{Path, PathBuf};

use muqun_gateway::agents::message_images::resolve_host_media;
use muqun_gateway::agents::{MessageImageAsset, TimelineItem, ToolCall};
use rune::{col, el, icon, row, text, Cursor, El, SurfaceFit};
use rune_kit::Kit;

use super::{glyphs, Tcx};
use crate::ui::UiState;

const MAX_W: f32 = 480.0;
const THUMB_H: f32 = 240.0;
const MAX_IMAGES: usize = 8;

pub fn image_ext(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff")
    )
}

fn session_directory<'a>(s: &'a UiState, asid: &str) -> Option<&'a str> {
    s.session_by_id(asid).and_then(|i| i.directory.as_deref())
}

fn session_is_remote(s: &UiState, asid: &str) -> bool {
    let comp = s.computer_of_session(asid);
    UiState::is_remote_computer_id(comp.as_deref().unwrap_or_else(|| s.current_computer()))
}

fn push_resolved(out: &mut Vec<PathBuf>, src: &str, directory: Option<&str>) {
    let Some(path) = resolve_host_media(src, directory) else {
        return;
    };
    if !image_ext(&path) && !path.is_file() {
        return;
    }
    if path.is_file() && !out.iter().any(|p| p == &path) {
        out.push(path);
    }
}

/// A gateway URL's picture: the local file it stands for (on local sessions),
/// else the copy fetched into the media cache.
fn push_hosted(out: &mut Vec<PathBuf>, src: &str, directory: Option<&str>, remote: bool) {
    let before = out.len();
    if !remote {
        push_resolved(out, src, directory);
    }
    if out.len() == before {
        if let Some(path) = crate::model::media::cached(src) {
            if !out.iter().any(|p| p == &path) {
                out.push(path);
            }
        }
    }
}

/// App `messageImageForSource`: exact `src` match, image mime, not unavailable.
fn message_image_for_source<'a>(
    assets: Option<&'a [MessageImageAsset]>,
    src: &str,
) -> Option<&'a MessageImageAsset> {
    assets?.iter().find(|asset| {
        asset.src == src
            && asset.unavailable_reason.is_none()
            && asset.mime.starts_with("image/")
            && asset.mime[6..]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
    })
}

fn looks_like_image_uri(uri: &str) -> bool {
    uri.starts_with("data:image/")
        || matches!(
            Path::new(uri.split('?').next().unwrap_or(uri))
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .as_deref(),
            Some("png" | "jpg" | "jpeg" | "gif" | "webp")
        )
}

fn push_asset(
    out: &mut Vec<PathBuf>,
    asset: &MessageImageAsset,
    directory: Option<&str>,
    remote: bool,
) {
    let before = out.len();
    for candidate in [
        asset.thumbnail_url.as_deref(),
        asset.preview_url.as_deref(),
        (!asset.url.is_empty()).then_some(asset.url.as_str()),
        (!asset.src.is_empty()).then_some(asset.src.as_str()),
    ]
    .into_iter()
    .flatten()
    {
        push_hosted(out, candidate, directory, remote);
        if out.len() > before {
            break;
        }
    }
}

/// App `MessageAttachments`: walk `attachments`, resolve each through
/// `image_assets`, else treat a clear image URI as a local file; with no
/// attachments, the assets a markdown body embeds.
pub fn item_image_paths(s: &UiState, asid: &str, item: &TimelineItem) -> Vec<PathBuf> {
    let remote = session_is_remote(s, asid);
    let directory = (!remote).then(|| session_directory(s, asid)).flatten();
    let mut paths = Vec::new();
    let assets = item.image_assets.as_deref();
    for src in item.attachments.iter().flatten() {
        if let Some(path) = crate::model::media::cached_upload(s.current_computer(), src) {
            if !paths.contains(&path) {
                paths.push(path);
            }
        } else if let Some(asset) = message_image_for_source(assets, src) {
            push_asset(&mut paths, asset, directory, remote);
        } else if looks_like_image_uri(src) || src.starts_with("/api/") {
            push_hosted(&mut paths, src, directory, remote);
        }
        if paths.len() >= MAX_IMAGES {
            return paths;
        }
    }
    if paths.is_empty() {
        for asset in assets.into_iter().flatten() {
            if asset.unavailable_reason.is_some() || !asset.mime.starts_with("image/") {
                continue;
            }
            push_asset(&mut paths, asset, directory, remote);
            if paths.len() >= MAX_IMAGES {
                break;
            }
        }
    }
    paths
}

/// Pictures a message carries that are not drawable yet (still being
/// fetched from the gateway): each holds a placeholder.
pub fn pending_images(item: &TimelineItem, shown: usize) -> usize {
    let carried = item
        .image_assets
        .iter()
        .flatten()
        .filter(|a| a.unavailable_reason.is_none() && a.mime.starts_with("image/"))
        .count();
    carried.min(MAX_IMAGES).saturating_sub(shown)
}

/// Whether a message carries pictures at all (shown or on their way).
pub fn carries_images(item: &TimelineItem) -> bool {
    item.attachments.as_ref().is_some_and(|a| !a.is_empty())
        || item
            .image_assets
            .iter()
            .flatten()
            .any(|a| a.unavailable_reason.is_none() && a.mime.starts_with("image/"))
        || match &item.part {
            muqun_gateway::agents::AgentPart::Text { text } => text.contains("[Image #"),
            _ => false,
        }
}

/// The images a tool returned (`content[]` file / image items, ACP's nested
/// `content`, inline pictures the core kept as files), and the picture a
/// read-like tool opened.
pub fn tool_image_paths(s: &UiState, asid: &str, call: &ToolCall) -> Vec<PathBuf> {
    let remote = session_is_remote(s, asid);
    let directory = (!remote).then(|| session_directory(s, asid)).flatten();
    let mut paths = Vec::new();
    for src in crate::model::media::tool_image_refs(call) {
        push_hosted(&mut paths, &src, directory, remote);
        if paths.len() >= MAX_IMAGES {
            break;
        }
    }
    paths
}

/// A picture's size from its header, remembered: rows are laid out before
/// the picture decodes, and a row that changes height later jumps.
fn dimensions(path: &Path) -> Option<[u32; 2]> {
    thread_local! {
        static SIZES: std::cell::RefCell<std::collections::HashMap<PathBuf, Option<[u32; 2]>>> =
            Default::default();
    }
    SIZES.with(|sizes| {
        *sizes
            .borrow_mut()
            .entry(path.to_path_buf())
            .or_insert_with(|| image::image_dimensions(path).ok().map(|(w, h)| [w, h]))
    })
}

/// Keep one cache entry for a file across staged, timeline and full-size views.
pub(crate) fn picture_file(images: &rune::ImageCache, path: &Path) -> rune::Image {
    images.file(path, THUMB_H, 2.0)
}

/// One picture at `height`, as wide as its shape asks (within reason): a
/// button that opens it full size.
fn thumbnail(k: &Kit, s: &UiState, path: &Path, key: String, height: f32) -> El {
    let open = path.to_path_buf();
    thumbnail_with(k, s, path, key, height, move |s: &mut UiState| {
        s.open_attachment_image(&open)
    })
}

/// [`thumbnail`] that does `open` when pressed.
fn thumbnail_with(
    k: &Kit,
    s: &UiState,
    path: &Path,
    key: String,
    height: f32,
    open: impl Fn(&mut UiState) + 'static,
) -> El {
    let Some(images) = s.images.as_ref().filter(|_| path.is_file()) else {
        return placeholder(k, key, height);
    };
    // `ImageCache::file` keeps a strong handle via Pixels::keep while drawn.
    let image = picture_file(images, path);
    // The picture's own shape: a wide one gets shorter, never cropped.
    let (width, height) = match image.size().or_else(|| dimensions(path)) {
        Some([w, h]) if w > 0 && h > 0 => {
            let aspect = w as f32 / h as f32;
            let width = (height * aspect).clamp(64.0, MAX_W);
            (width, (width / aspect).clamp(40.0, height))
        }
        _ => (height * 4.0 / 3.0, height),
    };
    let label = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    k.interactive(
        el().key(key)
            .pixels_fit(image.pixels(), SurfaceFit::Fill)
            .w(width)
            .shrink()
            .h(height)
            .radius(k.radius.md)
            .clip_rounded(k.radius.md),
    )
    .cursor(Cursor::Pointer)
    .label(label)
    .on_press(open)
}

/// Where a picture on its way will be.
fn placeholder(k: &Kit, key: String, height: f32) -> El {
    col()
        .key(key)
        .w(height * 4.0 / 3.0)
        .h(height)
        .center()
        .radius(k.radius.md)
        .fill(k.c.layer_02)
        .child(
            icon(&rune_kit::glyphs::FILE_IMAGE, 18.0)
                .color(k.c.icon_faint)
                .a11y_hidden(),
        )
}

/// A row of pictures (wrapping), each opening full size, then `pending`
/// placeholders for those still on their way.
pub fn gallery_sized(
    cx: &Tcx,
    id: &str,
    paths: &[PathBuf],
    pending: usize,
    height: f32,
) -> Option<El> {
    gallery_with(cx, id, paths, pending, &[], height)
}

/// [`gallery_sized`], then the pictures that are on another computer.
pub fn gallery_with(
    cx: &Tcx,
    id: &str,
    paths: &[PathBuf],
    pending: usize,
    elsewhere: &[Elsewhere],
    height: f32,
) -> Option<El> {
    cx.s.images.as_ref()?;
    if paths.is_empty() && pending == 0 && elsewhere.is_empty() {
        return None;
    }
    let mut gallery = row()
        .key(format!("imgs-{id}"))
        .gap(8.0)
        .flex_wrap()
        .w_full();
    for (i, path) in paths.iter().enumerate() {
        gallery = gallery.child(thumbnail(cx.k, cx.s, path, format!("img-{id}-{i}"), height));
    }
    for i in 0..pending {
        gallery = gallery.child(placeholder(cx.k, format!("img-{id}-p{i}"), height));
    }
    for (i, picture) in elsewhere.iter().enumerate() {
        if let Some(tile) = elsewhere_tile(cx, picture, format!("img-{id}-x{i}"), height) {
            gallery = gallery.child(tile);
        }
    }
    Some(gallery)
}

/// A picture a row names by a path that is not on this computer, and the
/// computer the reference itself names, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Elsewhere {
    pub path: String,
    pub origin: Option<String>,
    /// A gateway presented it (a Muqun call's result named the file and
    /// its computer), rather than the session's words naming a path.
    pub presented: bool,
}

/// `src` as a picture path that is not here.
fn elsewhere_path(src: &str) -> Option<String> {
    let raw = src.trim();
    let raw = raw.strip_prefix("file://").unwrap_or(raw);
    let raw = raw.strip_prefix("localhost").unwrap_or(raw);
    let raw = crate::ui::timeline::without_position(raw);
    if !crate::ui::file_lookup::is_rooted(raw)
        || raw.starts_with("/api/")
        || !image_ext(Path::new(raw))
    {
        return None;
    }
    let here = match raw.strip_prefix("~/") {
        Some(rest) => dirs::home_dir().map(|h| h.join(rest)),
        None => Some(PathBuf::from(raw)),
    };
    if here.is_some_and(|p| p.exists()) {
        return None;
    }
    Some(raw.to_string())
}

/// `![alt](src)` targets in `text`.
fn markdown_images(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("![") {
        rest = &rest[at + 2..];
        let Some(close) = rest.find("](") else { break };
        let after = &rest[close + 2..];
        let Some(end) = after.find(')') else { break };
        out.push(after[..end].trim().trim_matches(['<', '>']));
        rest = &after[end..];
    }
    out
}

/// The pictures a row of a session on this computer names that are on
/// another computer: its images, attachments, markdown pictures, a tool's
/// pictures and the pictures a Muqun call presented. A remote session's
/// pictures come as the gateway's media instead.
pub fn elsewhere(
    s: &UiState,
    asid: &str,
    item: &TimelineItem,
    call: Option<&ToolCall>,
) -> Vec<Elsewhere> {
    let computer = s
        .computer_of_session(asid)
        .unwrap_or_else(|| s.current_computer().to_string());
    if UiState::is_remote_computer_id(&computer) {
        return Vec::new();
    }
    let mut refs: Vec<(String, Option<String>)> = Vec::new();
    for asset in item.image_assets.iter().flatten() {
        refs.push((asset.src.clone(), None));
    }
    for src in item.attachments.iter().flatten() {
        refs.push((src.clone(), None));
    }
    if let muqun_gateway::agents::AgentPart::Text { text } = &item.part {
        refs.extend(
            markdown_images(text)
                .into_iter()
                .map(|t| (t.to_string(), None)),
        );
    }
    if let Some(call) = call {
        refs.extend(
            crate::model::media::tool_image_refs(call)
                .into_iter()
                .map(|r| (r, None)),
        );
        if let Some(m) = crate::model::tool_view::muqun(call) {
            refs.extend(m.files.into_iter().map(|f| (f.path, Some(f.server_id))));
        }
    }
    let mut out: Vec<Elsewhere> = Vec::new();
    for (src, origin) in refs {
        let Some(path) = elsewhere_path(&src) else {
            continue;
        };
        let presented = origin.is_some();
        if let Some(seen) = out.iter_mut().find(|e| e.path == path) {
            seen.origin = seen.origin.take().or(origin);
            seen.presented |= presented;
        } else if out.len() < MAX_IMAGES {
            out.push(Elsewhere {
                path,
                origin,
                presented,
            });
        }
    }
    out
}

/// One picture from another computer, in whatever state it is: always the
/// same size, so a row does not jump when it arrives.
fn elsewhere_tile(cx: &Tcx, picture: &Elsewhere, key: String, height: f32) -> Option<El> {
    use crate::model::media::{Picture, PictureKey};
    let (s, k) = (cx.s, cx.k);
    let names = |ids: &[String]| {
        ids.iter()
            .map(|c| s.computer_name(c))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let path = picture.path.clone();
    let file_name = Path::new(&path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.clone());
    let computers = match s.picture_sources(cx.asid, &path, picture.origin.as_deref()) {
        Ok(computers) => computers,
        Err(false) => return None,
        Err(true) => {
            let open = path.clone();
            return Some(notice_tile(
                cx,
                key,
                height,
                cx.t("Not on this computer"),
                file_name,
                cx.t("This computer").to_string(),
                Some((
                    cx.t("Look on other computers"),
                    Box::new(move |s: &mut UiState| {
                        s.open_timeline_file(&open);
                        s.widen_lookup();
                    }),
                )),
            ));
        }
    };
    let picture_key = PictureKey {
        path: path.clone(),
        computers: computers.clone(),
    };
    let lang = cx.lang;
    let budget = (!picture.presented).then_some(cx.asid);
    let Some(state) = s.picture(&picture_key, budget) else {
        return Some(notice_tile(
            cx,
            key,
            height,
            &file_name,
            String::new(),
            names(&computers),
            Some((
                cx.t("Load picture"),
                Box::new(move |s: &mut UiState| s.load_picture(&picture_key)),
            )),
        ));
    };
    Some(match state {
        Picture::Refused => return None,
        Picture::Ready { computer, file } => {
            let name = s.computer_name(&computer);
            let open = path.clone();
            col()
                .key(key.clone())
                .gap(4.0)
                .child(thumbnail_with(
                    k,
                    s,
                    &file,
                    format!("{key}-img"),
                    height,
                    move |s: &mut UiState| s.open_computer_file(&computer, &open),
                ))
                .child(source_caption(k, name))
        }
        Picture::Loading => col()
            .key(key.clone())
            .gap(4.0)
            .child(placeholder(k, format!("{key}-wait"), height))
            .child(source_caption(
                k,
                crate::ui::copy::tr_ref(lang, "Loading from {computers}…")
                    .replace("{computers}", &names(&computers)),
            )),
        Picture::TooLarge { computer } => {
            let name = s.computer_name(&computer);
            let line =
                crate::ui::file_lookup::probe_line(lang, &name, &crate::hub::FileProbe::TooLarge);
            notice_tile(
                cx,
                key,
                height,
                cx.t("Too large to show here"),
                line,
                name,
                Some((
                    cx.t("Open in viewer"),
                    Box::new(move |s: &mut UiState| s.open_computer_file(&computer, &path)),
                )),
            )
        }
        Picture::Missing => notice_tile(
            cx,
            key,
            height,
            cx.t("File not found"),
            crate::ui::file_lookup::probe_line(
                lang,
                &names(&computers),
                &crate::hub::FileProbe::Missing,
            ),
            names(&computers),
            None,
        ),
        Picture::Unreachable => notice_tile(
            cx,
            key,
            height,
            cx.t("Could not open this file"),
            crate::ui::file_lookup::probe_line(
                lang,
                &names(&computers),
                &crate::hub::FileProbe::Unreachable,
            ),
            names(&computers),
            Some((
                cx.t("Retry"),
                Box::new(move |s: &mut UiState| s.retry_picture(&picture_key)),
            )),
        ),
        Picture::Unavailable(probe) => notice_tile(
            cx,
            key,
            height,
            cx.t("Could not open this file"),
            crate::ui::file_lookup::probe_line(lang, &names(&computers), &probe),
            names(&computers),
            None,
        ),
    })
}

/// The computer a picture is from, under it.
fn source_caption(k: &Kit, words: String) -> El {
    row()
        .key("source")
        .gap(5.0)
        .center_y()
        .child(
            icon(&glyphs::COMPUTER, 11.0)
                .color(k.c.icon_faint)
                .a11y_hidden(),
        )
        .child(
            text(words)
                .font(k.ty.small)
                .color(k.c.text_faint)
                .single_line()
                .truncate(),
        )
}

type TileAction = (&'static str, Box<dyn Fn(&mut UiState)>);

/// A picture's place when there is no picture to draw: why, and what to do.
fn notice_tile(
    cx: &Tcx,
    key: String,
    height: f32,
    title: &str,
    detail: String,
    source: String,
    action: Option<TileAction>,
) -> El {
    let k = cx.k;
    let mut card = col()
        .key("why")
        .w(height * 4.0 / 3.0)
        .h(height)
        .center()
        .gap(6.0)
        .padding(12.0)
        .radius(k.radius.md)
        .fill(k.c.layer_02)
        .child(
            icon(&rune_kit::glyphs::FILE_IMAGE, 18.0)
                .color(k.c.icon_faint)
                .a11y_hidden(),
        )
        .child(
            text(title)
                .font(k.ty.small_medium)
                .color(k.c.text_base)
                .wrap_anywhere(),
        )
        .child(
            text(detail)
                .font(k.ty.small)
                .color(k.c.text_muted)
                .wrap_anywhere(),
        );
    if let Some((label, act)) = action {
        card = card.child(
            rune_kit::Button::new(label)
                .variant(rune_kit::ButtonVariant::Outline)
                .control_size(rune_kit::ControlSize::Small)
                .on_press(move |s: &mut UiState| act(s))
                .build(k),
        );
    }
    col()
        .key(key)
        .gap(4.0)
        .child(card)
        .child(source_caption(k, source))
}

/// Non-image workspace files resolved by Gateway into `image_assets` (matching
/// App `MessageAttachments` `files` filter), shown as compact clickable chips
/// that open each file in Desktop's built-in viewer (or remote file viewer).
pub fn file_chips(cx: &Tcx, item: &TimelineItem) -> Option<El> {
    let directory = session_directory(cx.s, cx.asid);
    let files = item_file_refs(item, directory);
    if files.is_empty() {
        return None;
    }
    let k = cx.k;
    let mut wrap = row()
        .key(format!("files-{}", item.id))
        .gap(6.0)
        .flex_wrap()
        .w_full();
    for (i, file) in files.into_iter().enumerate() {
        let open_src = file.src.clone();
        let label = if file.parent.is_empty() {
            file.name.clone()
        } else {
            format!("{}/{}", file.parent, file.name)
        };
        let mut chip = row()
            .key(format!("file-{}-{i}", item.id))
            .px(9.0)
            .py(5.0)
            .gap(6.0)
            .center_y()
            .radius(k.radius.sm)
            .fill(k.c.layer_01.alpha(0.72))
            .border(1.0, k.c.border_weak)
            .child(
                icon(&glyphs::DOCUMENT, 12.5)
                    .color(k.c.icon_accent)
                    .a11y_hidden(),
            )
            .child(
                text(file.name)
                    .font(k.ty.small_medium)
                    .color(k.c.text_base)
                    .single_line(),
            );
        if !file.parent.is_empty() {
            chip = chip.child(
                text(file.parent)
                    .font(k.ty.small)
                    .color(k.c.text_faint)
                    .single_line(),
            );
        }
        chip = chip.child(
            icon(&glyphs::OPEN, 11.0)
                .color(k.c.icon_faint)
                .a11y_hidden(),
        );
        wrap = wrap.child(
            k.interactive(chip)
                .cursor(Cursor::Pointer)
                .role("button")
                .label(format!("{}: {label}", cx.t("Open file")))
                .help(file.src)
                .on_press(move |s: &mut UiState| s.open_timeline_file(&open_src)),
        );
    }
    Some(wrap)
}

fn format_bytes(bytes: u64) -> String {
    match bytes {
        b if b < 1024 => format!("{b} B"),
        b if b < 1024 * 1024 => format!("{:.0} KB", b as f64 / 1024.0),
        b => format!("{:.1} MB", b as f64 / (1024.0 * 1024.0)),
    }
}

fn tool_media_pictures(
    s: &UiState,
    asid: &str,
    item: &TimelineItem,
    call: &ToolCall,
    target_path: &str,
) -> Vec<PathBuf> {
    let directory = session_directory(s, asid);
    // Prefer gateway-resolved `image_assets` (which use remote cached
    // `preview_url` cleanly), then merge any direct local tool image refs.
    let mut pictures = if item.image_assets.is_some() {
        item_image_paths(s, asid, item)
    } else {
        Vec::new()
    };
    for path in tool_image_paths(s, asid, call) {
        if pictures.len() >= MAX_IMAGES {
            break;
        }
        if !pictures.iter().any(|existing| existing == &path) {
            pictures.push(path);
        }
    }
    // On this computer, if gateway-hosted `/api/agent-images/...` URLs are not
    // cached locally yet (or their preview fetch failed), fall back directly to
    // the tool's local target image path so the thumbnail renders immediately
    // instead of staying stuck on a placeholder while clicking still opens it.
    if pictures.is_empty() && !target_path.is_empty() && !session_is_remote(s, asid) {
        let bare = crate::ui::timeline::without_position(target_path);
        if image_ext(Path::new(bare)) {
            push_resolved(&mut pictures, bare, directory);
        }
    }
    pictures
}

/// Unified inline media/file card for any tool call that read or returned
/// images or files (Codex `image_view`, Antigravity `read_file`, Claude `Read`,
/// OpenCode/Pi/DeepSeek `read`, Copilot `view`, Cursor/FX/Qoder/T3).
pub fn tool_media_preview(
    cx: &Tcx,
    item: &TimelineItem,
    call: &ToolCall,
    target_path: &str,
) -> Option<El> {
    let k = cx.k;
    let directory = session_directory(cx.s, cx.asid);

    let pictures = tool_media_pictures(cx.s, cx.asid, item, call, target_path);
    let pending = pending_images(item, pictures.len());
    let files = tool_file_refs(item, directory, target_path);

    let mut stack = col()
        .key(format!("tool-media-{}", item.id))
        .w_full()
        .gap(6.0);
    let mut any = false;

    let away = elsewhere(cx.s, cx.asid, item, Some(call));
    if let Some(gallery) = gallery_with(
        cx,
        &format!("tool-{}", item.id),
        &pictures,
        pending,
        &away,
        210.0,
    ) {
        let first_asset = item
            .image_assets
            .iter()
            .flatten()
            .find(|a| a.unavailable_reason.is_none() && a.mime.starts_with("image/"));
        let display_src = if !target_path.is_empty() {
            target_path.to_owned()
        } else if let Some(asset) = first_asset {
            asset
                .src
                .strip_prefix("file://localhost")
                .or_else(|| asset.src.strip_prefix("file://"))
                .unwrap_or(&asset.src)
                .to_owned()
        } else {
            pictures
                .first()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let display_name = Path::new(&display_src)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| display_src.clone());
        let mut meta_parts: Vec<String> = Vec::new();
        if let Some((w, h)) = first_asset.and_then(|a| a.width.zip(a.height)) {
            meta_parts.push(format!("{w} × {h}"));
        } else if let Some([w, h]) = pictures.first().and_then(|p| dimensions(p)) {
            meta_parts.push(format!("{w} × {h}"));
        }
        if let Some(size) = first_asset.and_then(|a| a.size) {
            meta_parts.push(format_bytes(size));
        }
        let parent = crate::model::tool_view::dirname(&display_src);
        if !parent.is_empty() && parent != "." && meta_parts.is_empty() {
            meta_parts.push(parent.to_owned());
        }

        let mut card = col()
            .key(format!("img-card-{}", item.id))
            .w_full()
            .gap(6.0)
            .py(2.0)
            .child(gallery);

        if !display_name.is_empty() && !display_name.starts_with("/api/") {
            let mut footer = row()
                .key("img-meta")
                .self_start()
                .gap(8.0)
                .center_y()
                .child(
                    icon(&rune_kit::glyphs::FILE_IMAGE, 13.0)
                        .color(k.c.icon_accent)
                        .a11y_hidden(),
                )
                .child(
                    text(display_name.clone())
                        .font(k.ty.small_medium)
                        .color(k.c.text_base)
                        .single_line()
                        .truncate_middle()
                        .shrink(),
                );
            if !meta_parts.is_empty() {
                footer = footer.child(
                    text(meta_parts.join(" · "))
                        .font(k.ty.small)
                        .color(k.c.text_faint)
                        .single_line()
                        .truncate_head()
                        .shrink(),
                );
            }
            if let Some(open_img) = pictures.first().cloned() {
                footer = footer.child(
                    icon(&glyphs::OPEN, 12.0)
                        .color(k.c.icon_muted)
                        .a11y_hidden(),
                );
                let footer = k
                    .interactive(footer.px(4.0).py(2.0).radius(k.radius.sm))
                    .cursor(Cursor::Pointer)
                    .label(display_name)
                    .help(display_src)
                    .on_press(move |s: &mut UiState| s.open_attachment_image(&open_img));
                card = card.child(footer);
            } else {
                card = card.child(footer);
            }
        }
        stack = stack.child(card);
        any = true;
    }

    for (i, file) in files.into_iter().enumerate() {
        let open_src = file.src.clone();
        let mut meta_parts: Vec<String> = Vec::new();
        if let Some(size) = file.size {
            meta_parts.push(format_bytes(size));
        }
        if !file.parent.is_empty() {
            meta_parts.push(file.parent.clone());
        }
        let meta = meta_parts.join(" · ");
        let file_card = k
            .interactive(
                row()
                    .key(format!("tool-file-{}-{i}", item.id))
                    .w_full()
                    .gap(10.0)
                    .px(10.0)
                    .py(8.0)
                    .center_y()
                    .radius(k.radius.md)
                    .border(1.0, k.c.border_weak)
                    .fill(k.c.surface_base)
                    .child(
                        row()
                            .size(28.0, 28.0)
                            .center()
                            .radius(k.radius.sm)
                            .fill(k.alpha(k.c.icon_accent, 0.12))
                            .child(icon(&glyphs::DOCUMENT, 14.0).color(k.c.icon_accent)),
                    )
                    .child(
                        col()
                            .gap(1.0)
                            .shrink()
                            .grow(1.0)
                            .child(
                                text(file.name.clone())
                                    .font(k.ty.ui_medium)
                                    .color(k.c.text_base)
                                    .single_line()
                                    .truncate_middle(),
                            )
                            .child(
                                text(meta)
                                    .font(k.ty.small)
                                    .color(k.c.text_faint)
                                    .single_line()
                                    .truncate_head(),
                            ),
                    )
                    .child(icon(&glyphs::OPEN, 13.0).color(k.c.icon_muted)),
            )
            .cursor(Cursor::Pointer)
            .role("button")
            .label(format!("{}: {}", cx.t("Open file"), file.name))
            .help(file.src)
            .on_press(move |s: &mut UiState| s.open_timeline_file(&open_src));
        stack = stack.child(file_card);
        any = true;
    }

    any.then_some(stack)
}

#[derive(Debug, PartialEq, Eq)]
struct FileRef {
    src: String,
    name: String,
    parent: String,
    size: Option<u64>,
}

fn file_ref_from_path(raw: &str, directory: Option<&str>, size: Option<u64>) -> FileRef {
    let stripped = raw
        .strip_prefix("file://localhost")
        .or_else(|| raw.strip_prefix("file://"))
        .unwrap_or(raw);
    let rel = directory
        .filter(|d| !d.is_empty())
        .and_then(|d| {
            let prefix = format!("{}/", d.trim_end_matches('/'));
            stripped.strip_prefix(&prefix)
        })
        .unwrap_or(stripped);
    let path = Path::new(rel);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| rel.to_string());
    let parent = path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| !p.is_empty() && p != ".")
        .unwrap_or_default();
    FileRef {
        src: raw.to_owned(),
        name,
        parent,
        size,
    }
}

fn is_api_media_url(src: &str) -> bool {
    src.starts_with("/api/agent-images/") || src.starts_with("/api/assets/")
}

fn item_file_refs(item: &TimelineItem, directory: Option<&str>) -> Vec<FileRef> {
    let mut out: Vec<FileRef> = Vec::new();
    for asset in item.image_assets.iter().flatten() {
        if asset.unavailable_reason.is_some()
            || asset.mime.starts_with("image/")
            || asset.src.trim().is_empty()
            || is_api_media_url(&asset.src)
        {
            continue;
        }
        let file = file_ref_from_path(&asset.src, directory, asset.size);
        if !out.iter().any(|seen| seen.src == file.src) {
            out.push(file);
        }
    }
    out
}

fn tool_file_refs(item: &TimelineItem, directory: Option<&str>, target_path: &str) -> Vec<FileRef> {
    let mut out: Vec<FileRef> = Vec::new();
    let target = target_path.trim();
    for asset in item.image_assets.iter().flatten() {
        if asset.unavailable_reason.is_some()
            || asset.mime.starts_with("image/")
            || asset.src.trim().is_empty()
        {
            continue;
        }
        let resolved_src = if is_api_media_url(&asset.src) {
            if !target.is_empty() {
                target
            } else {
                continue;
            }
        } else {
            asset.src.as_str()
        };
        let file = file_ref_from_path(resolved_src, directory, asset.size);
        if !out.iter().any(|seen| seen.src == file.src) {
            out.push(file);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use muqun_gateway::agents::{AgentPart, TimelineRole};

    #[test]
    fn item_file_refs_collects_non_image_assets_with_relative_parent() {
        let item = TimelineItem {
            id: "1".into(),
            message_id: "m1".into(),
            role: TimelineRole::Assistant,
            part: AgentPart::Text { text: "ok".into() },
            seq: 1,
            updated_ms: 0,
            ordinal: 0,
            attachments: None,
            image_assets: Some(vec![
                MessageImageAsset {
                    src: "/home/ryu/Work/osuki/docs/order-flow-hupun-erp.md".into(),
                    asset_id: "a1".into(),
                    url: "/api/assets/a1/content".into(),
                    mime: "text/markdown; charset=utf-8".into(),
                    width: None,
                    height: None,
                    thumbnail_url: None,
                    preview_url: None,
                    download_url: Some("/api/agent-images/a1/download".into()),
                    version_url: None,
                    size: Some(42),
                    unavailable_reason: None,
                },
                MessageImageAsset {
                    src: "/home/ryu/Work/osuki/out/chart.png".into(),
                    asset_id: "a2".into(),
                    url: "/api/assets/a2/content".into(),
                    mime: "image/png".into(),
                    width: Some(100),
                    height: Some(100),
                    thumbnail_url: None,
                    preview_url: None,
                    download_url: None,
                    version_url: None,
                    size: Some(100),
                    unavailable_reason: None,
                },
            ]),
            generation: None,
            origin: None,
        };
        assert_eq!(
            item_file_refs(&item, Some("/home/ryu/Work/osuki")),
            vec![FileRef {
                src: "/home/ryu/Work/osuki/docs/order-flow-hupun-erp.md".into(),
                name: "order-flow-hupun-erp.md".into(),
                parent: "docs".into(),
                size: Some(42),
            }]
        );
    }

    #[test]
    fn tool_file_refs_never_displays_api_original_url_as_filename() {
        let item = TimelineItem {
            id: "2".into(),
            message_id: "m2".into(),
            role: TimelineRole::Assistant,
            part: AgentPart::Text { text: "ok".into() },
            seq: 2,
            updated_ms: 0,
            ordinal: 0,
            attachments: None,
            image_assets: Some(vec![MessageImageAsset {
                src: "/api/agent-images/ai_deadbeef/original".into(),
                asset_id: "ai_deadbeef".into(),
                url: "/api/agent-images/ai_deadbeef/original".into(),
                mime: "application/pdf".into(),
                width: None,
                height: None,
                thumbnail_url: None,
                preview_url: None,
                download_url: Some("/api/agent-images/ai_deadbeef/download".into()),
                version_url: None,
                size: Some(85_000),
                unavailable_reason: None,
            }]),
            generation: None,
            origin: None,
        };
        assert!(item_file_refs(&item, Some("/home/ryu/Work/osuki")).is_empty());
        assert_eq!(
            tool_file_refs(
                &item,
                Some("/home/ryu/Work/osuki"),
                "/home/ryu/Work/osuki/docs/spec.pdf"
            ),
            vec![FileRef {
                src: "/home/ryu/Work/osuki/docs/spec.pdf".into(),
                name: "spec.pdf".into(),
                parent: "docs".into(),
                size: Some(85_000),
            }]
        );
    }

    #[test]
    fn tool_media_preview_falls_back_to_local_target_when_api_image_is_uncached() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("warehouse-selection.png");
        std::fs::write(
            &img_path,
            include_bytes!("../../../assets/icons/app-icon.png"),
        )
        .unwrap();
        let target = img_path.to_string_lossy().into_owned();

        let (tx, _rx) = crate::model::commands::channel();
        let s = UiState::new(tx);

        let call: ToolCall = serde_json::from_value(serde_json::json!({
            "id": "tc-1",
            "name": "view_image",
            "status": "completed",
            "state": "completed",
            "input": { "path": target },
            "content": [
                {
                    "type": "file",
                    "uri": "/api/agent-images/ai_uncached_test_only/original",
                    "mime": "image/png"
                }
            ]
        }))
        .unwrap();
        let item = TimelineItem {
            id: "1".into(),
            message_id: "m1".into(),
            role: TimelineRole::Assistant,
            part: AgentPart::Tool(call.clone()),
            seq: 1,
            updated_ms: 0,
            ordinal: 0,
            attachments: None,
            image_assets: Some(vec![MessageImageAsset {
                src: "/api/agent-images/ai_uncached_test_only/original".into(),
                asset_id: "ai_uncached_test_only".into(),
                url: "/api/agent-images/ai_uncached_test_only/original".into(),
                mime: "image/png".into(),
                width: Some(1240),
                height: Some(980),
                thumbnail_url: Some("/api/agent-images/ai_uncached_test_only/thumbnail".into()),
                preview_url: Some("/api/agent-images/ai_uncached_test_only/preview".into()),
                download_url: Some("/api/agent-images/ai_uncached_test_only/download".into()),
                version_url: Some("/api/agent-images/ai_uncached_test_only/version".into()),
                size: Some(112_080),
                unavailable_reason: None,
            }]),
            generation: None,
            origin: None,
        };

        let pictures = tool_media_pictures(&s, "local-session", &item, &call, &target);
        assert_eq!(pictures.len(), 1, "should resolve local target image");
        assert_eq!(pictures[0], std::fs::canonicalize(&img_path).unwrap());
        assert_eq!(
            pending_images(&item, pictures.len()),
            0,
            "should not remain stuck on placeholder once local target resolves"
        );
    }
}
