//! The system clipboard: Cut/Copy/Paste key presses, and the drawing clipboard mirrored as DXF
//! text so it can be pasted into another CADCraft window.
//!
//! egui turns Cmd/Ctrl+C, X and V into `Copy`, `Cut` and `Paste(text)` events instead of key
//! presses, so the clipboard shortcuts are read from those. A `Paste` arrives only when the system
//! clipboard holds text; every copy therefore puts its DXF text there.

use std::hash::{DefaultHasher, Hash, Hasher};

use cadcraft_engine::cmd::clipboard;
use cadcraft_engine::{CommandSpec, Session};

use crate::CadApp;

/// egui memory: the clipboard copy last mirrored, and the hash of the text it became.
fn serial_id() -> egui::Id {
    egui::Id::unique("cc_clipboard_serial")
}
fn text_id() -> egui::Id {
    egui::Id::unique("cc_clipboard_text")
}

/// Line endings normalised (pasted text arrives with `\n`), so our own text is recognised.
fn hash(text: &str) -> u64 {
    let mut h = DefaultHasher::new();
    text.replace("\r\n", "\n").hash(&mut h);
    h.finish()
}

/// Put a new copy (COPYCLIP, CUTCLIP, COPYBASE from anywhere) on the system clipboard, once.
pub fn mirror(app: &CadApp, ctx: &egui::Context) {
    let Some(src) = &app.session.clipboard_source else { return };
    if src.uid.is_none() || ctx.data(|d| d.get_temp::<u64>(serial_id())) == Some(src.serial) {
        return;
    }
    ctx.data_mut(|d| d.insert_temp(serial_id(), src.serial));
    if let Some(text) = clipboard::system_text(&app.session) {
        ctx.data_mut(|d| d.insert_temp(text_id(), hash(&text)));
        ctx.copy_text(text);
    }
}

/// What a Cut/Copy/Paste clipboard event on the canvas asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShortcutAction {
    Command(&'static str),
    PasteTable(String),
    /// A picture on the system clipboard (a screenshot), as PNG file contents.
    PasteImage(Vec<u8>),
}

/// The actions the Cut/Copy/Paste events of this frame ask for. Pasted DXF text that isn't our
/// own last copy (another CADCraft's) becomes the clipboard first; non-DXF tab-separated table text
/// starts `pastetable`.
///
/// `fired` holds the events a floating panel's window ran as framework commands ([`CadApp::queue_fired_edits`]); they
/// come before this window's own.
pub fn shortcut_actions(app: &mut CadApp, ctx: &egui::Context, fired: Vec<egui::Event>) -> Vec<ShortcutAction> {
    // Each event with its Shift: the fired chords have none, whatever is held by the time this window reads them.
    let (events, has_paste_ev, saw_v_press, saw_v_release, saw_shift_insert) = ctx.input(|i| {
        let own = i.events.iter().filter(|e| matches!(e, egui::Event::Copy | egui::Event::Cut | egui::Event::Paste(_) | egui::Event::PasteImage(_)));
        let events: Vec<(egui::Event, bool)> = fired.into_iter().map(|e| (e, false)).chain(own.map(|e| (e.clone(), i.modifiers.shift))).collect();
        let has_paste_ev = events.iter().any(|(e, _)| matches!(e, egui::Event::Paste(_) | egui::Event::PasteImage(_)));
        let mut saw_v_press = false;
        let mut saw_v_release = false;
        let mut saw_shift_insert = false;
        for e in &i.events {
            match e {
                egui::Event::Key { key: egui::Key::V, pressed: true, repeat: false, modifiers, .. }
                    if modifiers.command || modifiers.ctrl || i.modifiers.command || i.modifiers.ctrl =>
                {
                    saw_v_press = true;
                }
                egui::Event::Key { key: egui::Key::V, pressed: false, repeat: false, modifiers, .. }
                    if modifiers.command || modifiers.ctrl || i.modifiers.command || i.modifiers.ctrl =>
                {
                    saw_v_release = true;
                }
                egui::Event::Key { key: egui::Key::Insert, pressed: true, repeat: false, modifiers, .. } if modifiers.shift || i.modifiers.shift => {
                    saw_shift_insert = true;
                }
                _ => {}
            }
        }
        (events, has_paste_ev, saw_v_press, saw_v_release, saw_shift_insert)
    });
    if saw_v_press {
        app.paste.suppress_v_release = false;
    }
    let was_suppressed = if saw_v_release { std::mem::replace(&mut app.paste.suppress_v_release, false) } else { false };
    let from_request_paste = !app.paste.sent.is_empty();
    if has_paste_ev && !saw_v_release && !from_request_paste {
        app.paste.suppress_v_release = true;
    }
    // egui-winit 0.36 swallows Key::V(pressed: true) on Ctrl+V when the OS clipboard holds an
    // image without text, emitting only Key::V(pressed: false) on key release.
    let ctrl_v_key = !has_paste_ev && ((saw_v_release && !was_suppressed) || saw_shift_insert);
    let mut out = Vec::new();
    if ctrl_v_key
        && !crate::framework::widget_has_keyboard(ctx)
        && app.cmd.buffer.is_empty()
        && !app.session.prompting()
        && try_load_os_clipboard_image(app)
    {
        app.paste.cancel();
        out.push(ShortcutAction::Command("pasteclip"));
    }
    for (e, shift) in events {
        let paste_cmd = || if shift { "pasteblock" } else { "pasteclip" };
        match e {
            egui::Event::Copy => out.push(ShortcutAction::Command(if shift { "copybase" } else { "copyclip" })),
            egui::Event::Cut => out.push(ShortcutAction::Command("cutclip")),
            egui::Event::Paste(text) => {
                // The oldest request sent in an earlier frame and still unanswered gets this
                // `Paste`. It completes the held command only if the command asked for that
                // request; otherwise it answers one whose command is gone and pastes nothing. With
                // no such request it is an ordinary Ctrl+V.
                let (answered, held) = take_answer(app);
                let stale = held.is_none() && answered.is_some();
                let h = hash(&text);
                let is_own = ctx.data(|d| d.get_temp::<u64>(text_id())) == Some(h);
                let clean = text.replace("\r\n", " ").replace(['\r', '\n'], " ");
                let t = clean.trim();
                let typing_in_cmd = !app.cmd.buffer.is_empty()
                    || app.session.prompting()
                    || t.starts_with('(')
                    || t.starts_with('!')
                    || cadcraft_engine::is_bare_lisp_prefix(t);
                // Check TSV tables before `load_system_text`, which also parses TSV and would otherwise
                // mark the payload as `is_dxf = true`.
                if !stale
                    && !is_own
                    && !shift
                    && !typing_in_cmd
                    && cadcraft_engine::cmd::table::is_tsv_table(&text)
                    && held.as_ref().is_none_or(|p| p.id == "pasteclip")
                {
                    out.push(ShortcutAction::PasteTable(text));
                    continue;
                }
                // The text is the system clipboard's either way, so a stale answer still counts.
                let is_dxf = if is_own {
                    true
                } else if clipboard::load_system_text(&mut app.session, &text) {
                    ctx.data_mut(|d| d.insert_temp(text_id(), h));
                    true
                } else {
                    false
                };
                if stale {
                    continue;
                }
                // Text that is not ours (cells copied in a spreadsheet come with text and a picture) while there is nothing
                // to paste from the drawing: the picture on the clipboard, when it has one.
                if !is_dxf
                    && !shift
                    && !typing_in_cmd
                    && app.session.clipboard.is_empty()
                    && held.as_ref().is_none_or(|p| p.id == "pasteclip")
                    // Cells copied in a spreadsheet are several lines or columns of text; the clipboard is not read for
                    // a picture beside one word.
                    && text.contains(['\t', '\n'])
                    && let Some(png) = system_picture().and_then(|i| png_of(&i))
                {
                    out.push(ShortcutAction::PasteImage(png));
                    continue;
                }
                // A paste asked for from a menu or the command line is the command that was held.
                match held {
                    Some(p) if p.line.is_some() => run_now(app, p),
                    Some(p) => out.push(ShortcutAction::Command(p.id)),
                    None => {
                        let paste_to_cmd = !is_own && !is_dxf && !t.is_empty() && (app.session.clipboard.is_empty() || typing_in_cmd);
                        if paste_to_cmd {
                            app.cmd.buffer.push_str(&clean);
                            app.cmd.note_typing();
                        } else {
                            out.push(ShortcutAction::Command(paste_cmd()));
                        }
                    }
                }
            }
            egui::Event::PasteImage(image) => {
                // Ctrl+V with a picture on the clipboard: not text, so no `Paste` comes with it. It can also answer a held
                // paste (a menu Paste asked the window for the clipboard): that request is done, so its timeout does not
                // run `pasteclip` over the picture's prompt.
                let (answered, held) = take_answer(app);
                // An answer to a paste that was given up (escaped, or another command started) pastes nothing.
                if held.is_none() && answered.is_some() {
                    continue;
                }
                // A paste other than the plain one asked for (Paste as Block, Paste to Original Coordinates, or one typed)
                // runs as asked, as it does for text; the picture is the plain paste's.
                match held {
                    Some(p) if p.id != "pasteclip" && p.line.is_some() => {
                        run_now(app, p);
                        continue;
                    }
                    Some(p) if p.id != "pasteclip" => {
                        out.push(ShortcutAction::Command(p.id));
                        continue;
                    }
                    _ => {}
                }
                match png_of(&image) {
                    Some(png) => out.push(ShortcutAction::PasteImage(png)),
                    None => app.session.echo("The picture on the clipboard can't be pasted.".to_string()),
                }
            }
            _ => {}
        }
    }
    out
}

/// Synchronize the OS clipboard before executing `pasteclip` / `paste` from menus or the command line.
pub fn sync_os_clipboard_for_paste(app: &mut CadApp) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let has_os_text = arboard::Clipboard::new().ok().and_then(|mut cb| cb.get_text().ok()).is_some_and(|t| !t.trim().is_empty());
        if !has_os_text {
            let _ = try_load_os_clipboard_image(app);
            return;
        }
        if app.session.clipboard.is_empty() && app.session.clipboard_image.is_none() {
            let _ = try_load_os_clipboard_image(app);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn store_rgba_in_session(app: &mut CadApp, mut rgba: image::RgbaImage) -> bool {
    let (width, height) = (rgba.width(), rgba.height());
    if width == 0 || height == 0 {
        return false;
    }
    // Windows GDI 32-bit CF_DIB bitmaps (e.g. FastStone Capture) often have alpha = 0 across all pixels.
    if rgba.pixels().all(|p| p.0[3] == 0) {
        for p in rgba.pixels_mut() {
            p.0[3] = 255;
        }
    }
    let mut png_bytes = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut png_bytes);
    if rgba.write_to(&mut cursor, image::ImageFormat::Png).is_ok() {
        app.session.set_clipboard_image(png_bytes, width, height);
        return true;
    }
    false
}

/// Try to read a raster image from the OS clipboard and load it into `app.session`.
#[cfg(not(target_arch = "wasm32"))]
pub fn try_load_os_clipboard_image(app: &mut CadApp) -> bool {
    if let Ok(mut cb) = arboard::Clipboard::new()
        && let Ok(img) = cb.get_image()
        && fits([img.width, img.height])
        && let (Ok(width), Ok(height)) = (u32::try_from(img.width), u32::try_from(img.height))
        && let Some(rgba) = image::RgbaImage::from_raw(width, height, img.bytes.into_owned())
        && store_rgba_in_session(app, rgba)
    {
        return true;
    }
    #[cfg(target_os = "windows")]
    if try_load_windows_clipboard_image(app) {
        return true;
    }
    false
}

#[cfg(target_os = "windows")]
fn decode_bounded_clipboard_image(bytes: &[u8]) -> Option<image::RgbaImage> {
    const MAX_CLIPBOARD_IMAGE_BYTES: usize = 64 * 1024 * 1024;
    if bytes.is_empty() || bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return None;
    }
    let (w, h) = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?.into_dimensions().ok()?;
    if !fits([w as usize, h as usize]) {
        return None;
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_PICTURE_BYTES as u64);
    reader.limits(limits);
    let dyn_img = reader.decode().ok()?;
    if !fits([dyn_img.width() as usize, dyn_img.height() as usize]) {
        return None;
    }
    Some(dyn_img.to_rgba8())
}

#[cfg(target_os = "windows")]
fn try_load_windows_clipboard_image(app: &mut CadApp) -> bool {
    use clipboard_win::{Clipboard, Getter, raw};
    let Ok(_clip) = Clipboard::new_attempts(10) else { return false };

    for fmt_name in ["PNG", "image/png", "JFIF", "image/jpeg", "GIF"] {
        if let Some(fmt) = clipboard_win::register_format(fmt_name) {
            let mut buf = Vec::new();
            if raw::get_vec(fmt.get(), &mut buf).is_ok()
                && let Some(rgba) = decode_bounded_clipboard_image(&buf)
                && store_rgba_in_session(app, rgba)
            {
                return true;
            }
        }
    }

    let mut bmp_bytes = Vec::new();
    if clipboard_win::formats::Bitmap.read_clipboard(&mut bmp_bytes).is_ok()
        && let Some(rgba) = decode_bounded_clipboard_image(&bmp_bytes)
        && store_rgba_in_session(app, rgba)
    {
        return true;
    }

    const MAX_DIB_BYTES: usize = 64 * 1024 * 1024;
    for cf_dib in [8u32, 17u32] {
        if raw::is_format_avail(cf_dib) {
            let mut dib = Vec::new();
            if raw::get_vec(cf_dib, &mut dib).is_ok() && dib.len() > 40 && dib.len() <= MAX_DIB_BYTES {
                let header_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]);
                if header_size < 40 || (header_size as usize) > dib.len() {
                    continue;
                }
                let bpp = u16::from_le_bytes([dib[14], dib[15]]);
                if bpp > 32 {
                    continue;
                }
                let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);
                let clr_used = u32::from_le_bytes([dib[32], dib[33], dib[34], dib[35]]);
                let palette_bytes = if clr_used > 0 {
                    clr_used.checked_mul(4)
                } else if bpp <= 8 {
                    1u32.checked_shl(u32::from(bpp)).and_then(|n| n.checked_mul(4))
                } else if compression == 3 && header_size == 40 {
                    Some(12)
                } else {
                    Some(0)
                };
                let Some(palette_bytes) = palette_bytes else { continue };
                let Some(offset) = 14u32.checked_add(header_size).and_then(|n| n.checked_add(palette_bytes)) else {
                    continue;
                };
                let Ok(dib_len) = u32::try_from(dib.len()) else { continue };
                let Some(file_size) = 14u32.checked_add(dib_len) else { continue };
                if (offset as usize) > (file_size as usize) {
                    continue;
                }
                let mut bmp = Vec::with_capacity(file_size as usize);
                bmp.extend_from_slice(b"BM");
                bmp.extend_from_slice(&file_size.to_le_bytes());
                bmp.extend_from_slice(&[0u8; 4]);
                bmp.extend_from_slice(&offset.to_le_bytes());
                bmp.extend_from_slice(&dib);
                if let Some(rgba) = decode_bounded_clipboard_image(&bmp)
                    && store_rgba_in_session(app, rgba)
                {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(target_arch = "wasm32")]
pub fn try_load_os_clipboard_image(_app: &mut CadApp) -> bool {
    false
}

/// The request a `Paste` or `PasteImage` event answers: the oldest one sent in an earlier frame and still unanswered, and
/// the held paste command that asked for it, when it did (it is no longer waiting).
fn take_answer(app: &mut CadApp) -> (Option<u64>, Option<Pending>) {
    let answered = app.paste.sent.first().filter(|r| r.frame < app.paste.frame).map(|r| r.id);
    if answered.is_some() {
        app.paste.sent.remove(0);
    }
    let mine = app.paste.wait.as_ref().is_some_and(|(_, id, _)| answered == Some(*id));
    let held = if mine { app.paste.wait.take().map(|(p, _, _)| p) } else { None };
    (answered, held)
}

/// The picture on the system clipboard next to its text, if it has one.
#[cfg(not(target_arch = "wasm32"))]
fn system_picture() -> Option<egui::ColorImage> {
    let image = arboard::Clipboard::new().ok()?.get_image().ok()?;
    // arboard gives no size before the pixels (they are already in memory here); a picture too large is not copied again into
    // a second buffer of ours.
    if !fits([image.width, image.height]) {
        return None;
    }
    Some(egui::ColorImage::from_rgba_unmultiplied([image.width, image.height], &image.bytes))
}

#[cfg(target_arch = "wasm32")]
fn system_picture() -> Option<egui::ColorImage> {
    None
}

/// The most bytes of pixels (four a pixel) of a clipboard picture that is pasted: the size of the largest picture file the
/// engine takes.
const MAX_PICTURE_BYTES: usize = 256 << 20;

/// Whether a picture of `size` pixels has some and is within [`MAX_PICTURE_BYTES`].
fn fits(size: [usize; 2]) -> bool {
    size[0] > 0 && size[1] > 0 && size[0].checked_mul(size[1]).and_then(|n| n.checked_mul(4)).is_some_and(|b| b <= MAX_PICTURE_BYTES)
}

/// The PNG file contents of a clipboard picture, or `None` when it has no pixels or is too large to encode.
fn png_of(image: &egui::ColorImage) -> Option<Vec<u8>> {
    use image::ImageEncoder;
    // Before the pixels are copied and encoded: a picture larger than the command takes is not worth the memory.
    if !fits(image.size) {
        return None;
    }
    let [w, h] = image.size;
    let rgba: Vec<u8> = image.pixels.iter().flat_map(|c| c.to_srgba_unmultiplied()).collect();
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(&rgba, u32::try_from(w).ok()?, u32::try_from(h).ok()?, image::ExtendedColorType::Rgba8)
        .ok()?;
    Some(png)
}

/// How long a menu, context menu or typed paste waits for the window to deliver the system
/// clipboard before it pastes what this window already holds (the clipboard holds no text, or an
/// image, and then no `Paste` ever arrives).
const WAIT_SECS: f64 = 0.5;

/// How long the Wayland backend may take to answer a `RequestPaste`. Its read starts after the
/// frame that queued the request has been painted and is given 3 s from then (`DELIVERY_BUDGET`,
/// egui-winit `clipboard_bridge.rs`, counted from `begin_regular`); an answer later than that
/// never comes. The 2 s of margin over the budget cover that painting and the frame that
/// delivers the answer, which are not bounded.
const ANSWER_SECS: f64 = 5.0;

/// Whether this build can ask the window for the system clipboard on demand. The web build gets
/// a `Paste` only from the browser's own paste gesture, so it keeps pasting what the window holds.
const ON_DEMAND: bool = cfg!(not(target_arch = "wasm32"));

/// A paste command asked for outside the keyboard, held until the system clipboard has been read.
struct Pending {
    id: &'static str,
    /// The command line text it was typed as, when it was.
    line: Option<String>,
    /// The drawing it was asked for in (its `uid`): it pastes there or not at all.
    doc: Option<u64>,
    /// The inputs the session had been given when it was asked for (`Session::inputs`).
    inputs: u64,
}

/// Paste commands waiting for the system clipboard ([`defer`], [`pump`]).
pub struct Paste {
    /// Asked for this frame; the window has not been asked for the clipboard yet.
    request: Option<Pending>,
    /// Asked for the clipboard; its `Paste` event, or the time to give up.
    /// The held command, the request it asked for ([`Sent::id`]), and the time to give up.
    wait: Option<(Pending, u64, f64)>,
    /// A held command is being run now, and must not be held again.
    pub(crate) running: bool,
    /// The `RequestPaste`s that may still be answered, oldest first. A `Paste` answers the oldest,
    /// so one that arrives after its command was escaped or gave up is not taken for a paste of
    /// its own, nor for the answer to a newer request.
    sent: Vec<Sent>,
    next_id: u64,
    /// Frames pumped so far.
    frame: u64,
    /// Whether the window may answer later than the next frame (native Wayland), see
    /// [`Self::set_late_answers`].
    late: bool,
    /// Suppresses the `Key::V(pressed: false)` fallback on the release frame when the press already
    /// produced a `Paste` or `PasteImage` event.
    suppress_v_release: bool,
}

/// A `RequestPaste` that may still be answered.
struct Sent {
    id: u64,
    /// The frame it was sent in; its answer is in a later frame's input.
    frame: u64,
    /// When it stops being answerable on a window that answers late.
    until: f64,
}

impl Default for Paste {
    fn default() -> Self {
        Paste { request: None, wait: None, running: false, sent: Vec::new(), next_id: 0, frame: 0, late: true, suppress_v_release: false }
    }
}

impl Paste {
    /// Say whether the window may answer a request later than the next frame. egui-winit reads
    /// the clipboard when it handles the command, right after the frame that sent it is painted,
    /// and the text is in the next frame's input (`request_paste`, `begin_regular_clipboard_paste`
    /// and `take_egui_input`), or nothing comes when there is no text; only its Wayland backend
    /// reads asynchronously. A request is then answerable for one frame, not for seconds, so a
    /// Ctrl+V after it is never taken for its answer. On Wayland that Ctrl+V within
    /// [`ANSWER_SECS`] of a request that got no answer is, once, taken for it.
    pub fn set_late_answers(&mut self, late: bool) {
        self.late = late;
    }

    /// Drop a held paste (Escape, or another command started). A request already sent to the
    /// window stays in `sent`, so its answer, if it comes, pastes nothing.
    pub fn cancel(&mut self) {
        self.request = None;
        self.wait = None;
    }

    /// Whether a paste is held, waiting for the clipboard: what [`Self::cancel`] drops.
    pub(crate) fn holding(&self) -> bool {
        self.request.is_some() || self.wait.is_some()
    }
}

/// The drawing shown now, as a held paste remembers it.
fn active_doc(app: &CadApp) -> Option<u64> {
    app.session.state().ok().map(|s| s.uid)
}

pub(crate) fn paste_id(id: &str) -> Option<&'static str> {
    ["pasteclip", "pasteblock", "pasteorig"].into_iter().find(|p| *p == id)
}

/// Whether the menus offer `spec`. The paste commands count as available while a drawing is open
/// and nothing was copied in this window, since the system clipboard may hold DXF text
/// copied in another one; they report an empty clipboard when they run and it does not.
pub fn offered(session: &Session, spec: &CommandSpec) -> bool {
    (spec.enabled)(session).is_ok() || (ON_DEMAND && paste_id(spec.id).is_some() && session.clipboard.is_empty() && session.doc().is_ok())
}

/// Hold the paste command `id` (typed as `line`, if it was) until the system clipboard has been
/// read, so the newest of this window's clipboard and the system's is pasted. `false` when the
/// command runs right away: not a paste, a build that cannot ask, or already read.
pub fn defer(app: &mut CadApp, id: &str, line: Option<&str>) -> bool {
    let Some(id) = paste_id(id).filter(|_| ON_DEMAND && !app.paste.running) else { return false };
    app.paste.cancel();
    app.paste.request = Some(Pending { id, line: line.map(str::to_string), doc: active_doc(app), inputs: app.session.inputs });
    true
}

/// Run a held command, or `id` from a `Paste` event, without holding it again.
fn run_now(app: &mut CadApp, p: Pending) {
    app.paste.running = true;
    match p.line {
        Some(line) => {
            app.cmdline(&line);
        }
        None => {
            app.cmd.buffer.clear();
            app.start(p.id);
        }
    }
    app.paste.running = false;
}

/// Run `id`, a paste command whose `Paste` event has been read.
pub fn run_read(app: &mut CadApp, id: &'static str) {
    run_now(app, Pending { id, line: None, doc: active_doc(app), inputs: app.session.inputs });
}

/// Once per frame: ask the window for the system clipboard for a newly held paste, and give up on
/// one it never delivered. The text arrives as a `Paste` event ([`shortcut_actions`]).
pub fn pump(app: &mut CadApp, ctx: &egui::Context) {
    let (now, pasted) = ctx.input(|i| (i.time, i.events.iter().any(|e| matches!(e, egui::Event::Paste(_) | egui::Event::PasteImage(_)))));
    if ctx.current_pass_index() == 0 {
        app.paste.frame += 1;
    }
    let (frame, late) = (app.paste.frame, app.paste.late);
    app.paste.sent.retain(|r| if late { r.until > now } else { r.frame + 1 >= frame });
    // A held paste belongs to the drawing it was asked for in. If another one is shown by now (a
    // file read in the background finished opening, or the tab was switched), it is dropped
    // rather than run there.
    let held = app.paste.request.as_ref().or(app.paste.wait.as_ref().map(|(p, _, _)| p));
    if held.is_some_and(|p| p.doc != active_doc(app)) {
        app.paste.cancel();
        app.session.echo("Paste cancelled: another drawing became active before the clipboard was read.");
    }
    // Input that reached the session since it was asked for answered the prompt of the command
    // still running (a coordinate for LINE), which the paste would now cancel: that input stands,
    // and the held paste is dropped like one a newly started command replaces.
    let held = app.paste.request.as_ref().or(app.paste.wait.as_ref().map(|(p, _, _)| p));
    if held.is_some_and(|p| p.inputs != app.session.inputs) {
        app.paste.cancel();
    }
    if let Some(p) = app.paste.request.take() {
        // A focused text field would take the `Paste` itself.
        if crate::framework::widget_has_keyboard(ctx) {
            run_now(app, p);
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
            let id = app.paste.next_id;
            app.paste.next_id += 1;
            app.paste.sent.push(Sent { id, frame, until: now + ANSWER_SECS });
            ctx.request_repaint_after_secs(WAIT_SECS as f32);
            app.paste.wait = Some((p, id, now + WAIT_SECS));
        }
    }
    // A request that can no longer be answered, or the time to give up, ends the wait; a `Paste`
    // in this frame completes the held command first ([`shortcut_actions`]).
    if pasted && crate::framework::widget_has_keyboard(ctx) {
        app.paste.wait = None;
    }
    let gone = |app: &CadApp| app.paste.wait.as_ref().is_some_and(|(_, id, _)| !app.paste.sent.iter().any(|r| r.id == *id));
    if (gone(app) || (!pasted && app.paste.wait.as_ref().is_some_and(|(_, _, deadline)| now >= *deadline)))
        && let Some((p, _, _)) = app.paste.wait.take()
    {
        run_now(app, p);
    } else if app.paste.wait.is_some() && !late {
        ctx.request_repaint();
    }
}

#[cfg(test)]
mod picture_size_tests {
    use super::fits;

    #[test]
    fn a_picture_over_the_size_the_command_takes_is_left_before_it_is_copied() {
        assert!(fits([4, 2]));
        assert!(fits([4000, 4000]));
        assert!(!fits([20_000, 20_000]));
        assert!(!fits([usize::MAX, 2]), "the size does not overflow");
        assert!(!fits([0, 5]));
    }
}
