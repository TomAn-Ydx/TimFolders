//! The "Create archive" dialog: name and format on one line, a compression slider with its
//! four stops, an encryption switch with a password box, and collapsible advanced options
//! (split parts, dictionary size). Drawn by the app over a modal layer, like [`crate::prompt`]
//! and [`crate::conflict_dialog`], with the TimFolders palette.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::assets::IconName as L;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::t;
use crate::theme::{self, Palette};

/// "Split into parts" sizes: e-mail attachments, a CD, FAT32's file limit (4 GB less 1 MB).
pub(crate) const SPLIT_SIZES: &[(&str, u64)] = &[("25 MB", 25 << 20), ("100 MB", 100 << 20), ("700 MB", 700 << 20), ("1 GB", 1 << 30), ("4 GB", (4 << 30) - (1 << 20))];
pub(crate) const DICT_SIZES: &[(&str, u64)] = &[("1 MB", 1 << 20), ("16 MB", 16 << 20), ("64 MB", 64 << 20), ("256 MB", 256 << 20)];

/// One format of the dropdown: the extension the archive gets, the share of the raw size a
/// typical archive of this format ends up at (a guide for the estimate, like 7-Zip's own
/// guesses), and whether it goes through WinRAR (`rar` is offered only when it is installed).
#[derive(Clone, Copy)]
struct Fmt {
    ext: &'static str,
    ratio: f64,
    rar: bool,
}

fn base_formats() -> Vec<Fmt> {
    let mut v = vec![
        Fmt { ext: ".zip", ratio: 0.72, rar: false },
        Fmt { ext: ".7z", ratio: 0.52, rar: false },
        Fmt { ext: ".tar.zst", ratio: 0.56, rar: false },
        Fmt { ext: ".tar.gz", ratio: 0.62, rar: false },
        Fmt { ext: ".tar", ratio: 1.0, rar: false },
    ];
    if crate::archive_view::winrar().is_some() {
        v.push(Fmt { ext: ".rar", ratio: 0.55, rar: true });
    }
    v
}

fn level_name(i: usize) -> &'static str {
    match i {
        0 => t!("None"),
        1 => t!("Fast"),
        2 => t!("Normal"),
        _ => t!("Maximum"),
    }
}

fn level_desc(i: usize) -> &'static str {
    match i {
        0 => t!("Store only · fastest"),
        1 => t!("Quick build · larger"),
        2 => t!("Balanced speed & size"),
        _ => t!("Smallest output · slower"),
    }
}

/// A level's effect on the size guide: Fast stores quicker (bigger), Maximum squeezes harder.
fn level_factor(i: usize) -> f64 {
    [1.0, 1.15, 1.0, 0.85][i.min(3)]
}

pub struct ArchiveView {
    items: Vec<PathBuf>,
    dir: PathBuf,
    formats: Vec<Fmt>,
    format: usize,
    format_open: bool,
    level: usize,
    encrypt: bool,
    advanced: bool,
    split: usize,
    dict: usize,
    /// Total raw bytes of the items, measured in the background (None while unknown).
    raw: Option<u64>,
    /// The password box shows what is typed (the eye button).
    pw_shown: bool,
    /// True while the slider thumb is being dragged.
    drag: bool,
    /// Window coords of the slider strip, captured at prepaint: clicks and drags pick the
    /// stop nearest to the pointer.
    strip_rect: Rc<RefCell<Option<Bounds<Pixels>>>>,
    /// Window coords of the format button, captured at prepaint. The dropdown is a popup
    /// drawn over the dialog from these: this gpui paints siblings in order and has no
    /// z-index, so the panel goes last in the tree and positions itself by hand.
    fmt_rect: Rc<RefCell<Option<Bounds<Pixels>>>>,
    /// Window coords of the open dropdown panel, so a click away can close just the dropdown.
    menu_rect: Rc<RefCell<Option<Bounds<Pixels>>>>,
    error: Option<SharedString>,
    name: Entity<InputState>,
    password: Entity<InputState>,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

struct Host(Option<(AnyWindowHandle, Entity<ArchiveView>, Option<FocusHandle>)>);
impl Global for Host {}

/// Shows the dialog for `items` in `window`.
pub fn open(items: Vec<PathBuf>, window: &mut Window, cx: &mut App) {
    let Some((dir, stem)) = crate::ctx_menu::archive_stem(&items) else { return };
    let restore = window.focused(cx);
    let view = cx.new(|cx| {
        let name = cx.new(|cx| {
            let mut s = InputState::new(window, cx);
            s.set_value(stem, window, cx);
            s
        });
        let password = cx.new(|cx| InputState::new(window, cx).placeholder(t!("Enter password...").to_string()).masked(true));
        let subs = vec![
            cx.subscribe_in(&name, window, |this: &mut ArchiveView, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.create(window, cx);
                }
            }),
            cx.subscribe_in(&password, window, |this: &mut ArchiveView, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.create(window, cx);
                }
            }),
        ];
        ArchiveView {
            items,
            dir,
            formats: base_formats(),
            format: 0,
            format_open: false,
            level: 2,
            encrypt: false,
            advanced: false,
            split: 0,
            dict: 0,
            raw: None,
            pw_shown: false,
            drag: false,
            strip_rect: Rc::new(RefCell::new(None)),
            fmt_rect: Rc::new(RefCell::new(None)),
            menu_rect: Rc::new(RefCell::new(None)),
            error: None,
            name,
            password,
            focus: cx.focus_handle(),
            _subs: subs,
        }
    });
    view.update(cx, |v, cx| v.start_estimate(cx));
    let name = view.read(cx).name.clone();
    name.update(cx, |s, cx| s.focus(window, cx));
    cx.set_global(Host(Some((window.window_handle(), view, restore))));
    window.refresh();
}

pub fn current(window: &Window, cx: &App) -> Option<Entity<ArchiveView>> {
    let (handle, view, _) = cx.try_global::<Host>()?.0.as_ref()?;
    (*handle == window.window_handle()).then(|| view.clone())
}

fn close(window: &mut Window, cx: &mut App) {
    let Some(Some((_, _, restore))) = cx.try_global::<Host>().map(|h| h.0.clone()) else { return };
    cx.set_global(Host(None));
    if let Some(f) = restore {
        window.focus(&f, cx);
    }
    window.refresh();
}

impl ArchiveView {
    /// The raw size of the items, measured off the UI thread: files by their metadata, folders
    /// by the shared size cache (the Size column's machinery), refreshed while it walks.
    fn start_estimate(&mut self, cx: &mut Context<Self>) {
        let items = self.items.clone();
        let me = cx.entity().downgrade();
        cx.spawn(async move |_this, cx| {
            let mut file_bytes = 0u64;
            let mut dirs = Vec::new();
            for p in &items {
                match std::fs::symlink_metadata(p) {
                    Ok(m) if m.is_dir() => dirs.push(p.clone()),
                    Ok(m) => file_bytes += m.len(),
                    Err(_) => {}
                }
            }
            let batch = (!dirs.is_empty()).then(|| rf_linux::foldersize::SizeBatch::start(dirs));
            loop {
                cx.background_executor().timer(std::time::Duration::from_millis(100)).await;
                let mut sum = file_bytes;
                let done = match &batch {
                    Some(b) => {
                        for i in 0..b.len() {
                            sum += b.totals(i).bytes;
                        }
                        b.finished()
                    }
                    None => true,
                };
                let _ = me.update(cx, |v, cx| {
                    v.raw = Some(sum);
                    cx.notify();
                });
                if done {
                    break;
                }
            }
        })
        .detach();
    }

    /// The size the archive is expected to end up at, from the raw size and the two guides.
    fn estimated(&self) -> Option<u64> {
        let raw = self.raw?;
        let fmt = self.formats.get(self.format)?;
        if fmt.rar {
            return None;
        }
        if fmt.ratio >= 1.0 {
            return Some(raw);
        }
        Some((raw as f64 * fmt.ratio * level_factor(self.level)).round() as u64)
    }

    fn set_format(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.format = ix;
        self.format_open = false;
        if self.formats.get(ix).map(|f| f.ratio >= 1.0) == Some(true) {
            // plain tar stores; there is no level to pick
            self.level = 0;
        }
        cx.notify();
    }

    /// Pick the stop nearest to `x` (window coords) along the slider strip.
    fn pick_level(&mut self, x: f32, cx: &mut Context<Self>) {
        let Some(b) = *self.strip_rect.borrow() else { return };
        let w = f32::from(b.size.width);
        if w <= 0.0 {
            return;
        }
        let frac = ((x - f32::from(b.origin.x)) / w).clamp(0.0, 1.0);
        let lvl = (frac * 3.0).round() as usize;
        if lvl != self.level {
            self.level = lvl;
            cx.notify();
        }
    }

    fn fail(&mut self, msg: String, cx: &mut Context<Self>) {
        self.error = Some(msg.into());
        cx.notify();
    }

    fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.name.read(cx).value().trim().to_string();
        if name.is_empty() {
            return self.fail(t!("Enter a name").to_string(), cx);
        }
        if crate::ops::invalid_file_name(&name) {
            return self.fail("A file name can't contain \"/\".".into(), cx);
        }
        let Some(fmt) = self.formats.get(self.format).copied() else { return };
        let lvl = [0u32, 1, 5, 9][self.level.min(3)];
        let volume = if self.split == 0 { None } else { SPLIT_SIZES.get(self.split - 1).map(|s| s.1) };
        let dict = if self.dict == 0 { None } else { DICT_SIZES.get(self.dict - 1).map(|s| s.1) };
        let password = if self.encrypt { Some(self.password.read(cx).value().to_string()) } else { None };

        if fmt.rar {
            if volume.is_some() {
                return self.fail(t!("RAR can't be split here; choose ZIP or 7z").to_string(), cx);
            }
            let dest = self.dir.join(format!("{name}.rar"));
            let (items, pw) = (self.items.clone(), password);
            close(window, cx);
            crate::status_center::compress_rar(cx, items, dest, lvl, pw);
            return;
        }
        let fmt7 = match fmt.ext {
            ".zip" => rf_archive::Format::Zip,
            ".7z" => rf_archive::Format::SevenZ,
            ".tar.zst" => rf_archive::Format::TarZst,
            ".tar.gz" => rf_archive::Format::TarGz,
            _ => rf_archive::Format::Tar,
        };
        let dest = self.dir.join(format!("{name}.{}", fmt7.extension()));
        if let Some(pw) = &password {
            if !fmt7.encrypts() {
                return self.fail(t!("tar formats don't support passwords; choose ZIP or 7z").to_string(), cx);
            }
            if pw.is_empty() {
                return self.fail(t!("The password can't be empty").to_string(), cx);
            }
        }
        let opts = rf_archive::CompressOptions { password, dict_size: dict, volume_size: volume };
        let items = self.items.clone();
        close(window, cx);
        crate::status_center::compress_opts(cx, items, dest, fmt7, lvl, opts);
    }

}

/// A small rounded chip, one of the "Split into parts" / "Dictionary size" rows.
fn chip(p: &Palette, label: String, id: SharedString, on: bool, cx: &mut Context<ArchiveView>, pick: impl Fn(&mut ArchiveView, &mut Context<ArchiveView>) + 'static) -> Stateful<Div> {
    div()
        .id(id)
        .px_2p5()
        .py_1()
        .rounded(theme::RADIUS_SM)
        .border_1()
        .text_xs()
        .cursor_pointer()
        .when(on, |d| d.border_color(p.accent).bg(p.accent.alpha(0.1)).text_color(p.accent))
        .when(!on, |d| d.border_color(p.border).text_color(p.text).hover(|s| s.bg(p.hover)))
        .on_click(cx.listener(move |this, _, _, cx| pick(this, cx)))
        .child(label)
}

impl Render for ArchiveView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let fmt = self.formats.get(self.format).copied().unwrap_or(Fmt { ext: ".zip", ratio: 0.72, rar: false });
        let is_tar = fmt.ratio >= 1.0;
        let est = self.estimated();
        let est_text = est.map(|b| rf_core::format::size(b));

        // header: icon + title, then the two context pills
        let header = v_flex()
            .gap_2()
            .child(
                h_flex()
                    .items_center()
                    .gap_2p5()
                    .child(Icon::new(L::FileArchive).size(px(26.)).text_color(p.accent))
                    .child(div().text_xl().font_weight(FontWeight::BOLD).text_color(p.text).child(t!("Create archive"))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .px_2()
                            .py_0p5()
                            .rounded(theme::RADIUS_SM)
                            .bg(p.accent.alpha(0.08))
                            .text_xs()
                            .text_color(p.accent)
                            .child(Icon::new(L::File).size(px(12.)))
                            .child(crate::i18n::items(self.items.len())),
                    )
                    .when_some(est.map(|b| rf_core::format::size(b)), |row, s| {
                        row.child(
                            div()
                                .px_2()
                                .py_0p5()
                                .rounded(theme::RADIUS_SM)
                                .bg(p.hover)
                                .text_xs()
                                .text_color(p.text_secondary)
                                .child(t!("~{size} est.", size = s)),
                        )
                    }),
            );

        // name input + format button on one line; the dropdown itself is a popup over the
        // dialog (see `menu` below), so opening it never pushes the content down
        let row = h_flex()
            .items_stretch()
            .rounded(theme::RADIUS)
            .border_1()
            .border_color(if self.error.is_some() { p.danger } else { p.accent })
            .bg(p.content_bg)
            .overflow_hidden()
            // remember where the format button landed: the popup positions itself from it
            .on_children_prepainted({
                let rect = self.fmt_rect.clone();
                move |bounds, _, _| *rect.borrow_mut() = bounds.into_iter().next_back()
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1p5()
                    .child(Icon::new(L::FileArchive).size(px(16.)).text_color(p.text_secondary))
                    .child(div().flex_1().child(Input::new(&self.name).appearance(false).bordered(false))),
            )
            .child(
                h_flex()
                    .id("arch-fmt")
                    .items_center()
                    .gap_1p5()
                    .px_3()
                    .border_l_1()
                    .border_color(p.border)
                    .bg(p.hover)
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.format_open = !this.format_open;
                        cx.notify();
                    }))
                    .child(div().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(p.accent).child(fmt.ext))
                    .child(Icon::new(L::ChevronDown).size(px(14.)).text_color(p.accent)),
            );
        let name_row = v_flex()
            .gap_1()
            .child(row)
            .children(self.error.clone().map(|e| div().text_xs().text_color(p.danger).child(e)));

        // compression: heading, description, slider with its four stops
        let slider = v_flex()
            .gap_1p5()
            .opacity(if is_tar { 0.45 } else { 1.0 })
            // remember where the strip landed: presses and drags pick the stop nearest them
            .on_children_prepainted({
                let rect = self.strip_rect.clone();
                move |bounds, _, _| *rect.borrow_mut() = bounds.into_iter().nth(1)
            })
            // while the thumb is held, it follows the pointer across the whole section
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if this.drag {
                    this.pick_level(f32::from(ev.position.x), cx);
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.drag = false;
                cx.notify();
            }))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.drag = false;
                cx.notify();
            }))
            .child(
                v_flex()
                    .gap(px(2.))
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(p.text).child(t!("Compression · {level}", level = level_name(self.level))))
                    .child(div().text_xs().text_color(p.text_secondary).child(if is_tar {
                        t!("Disabled for .tar").to_string()
                    } else {
                        match &est_text {
                            Some(e) => format!("{} (~{})", level_desc(self.level), e),
                            None => level_desc(self.level).to_string(),
                        }
                    })),
            )
            .child(
                div()
                    .relative()
                    .h(px(24.))
                    .when(!is_tar, |d| d.cursor_pointer())
                    // press anywhere on the strip to grab the thumb at that stop
                    .when(!is_tar, |d| d.on_mouse_down(MouseButton::Left, cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                        this.drag = true;
                        this.pick_level(f32::from(ev.position.x), cx);
                    })))
                    // the track, the filled part and the thumb
                    .child(div().absolute().left_0().right_0().top(px(10.)).h(px(4.)).rounded_full().bg(p.hover))
                    .child(div().absolute().left_0().top(px(10.)).h(px(4.)).rounded_full().bg(p.accent).w(relative((self.level as f32) / 3.0)))
                    .child(
                        div()
                            .absolute()
                            .top(px(5.))
                            .left(relative((self.level as f32) / 3.0))
                            .ml(px(-7.))
                            .size(px(14.))
                            .rounded_full()
                            .bg(p.accent)
                            .shadow_sm(),
                    )
                    // the thumb follows the pointer while held
                    .when(self.drag, |d| d.cursor_grabbing())
            )
            .child(
                // the stop names are clickable too, for a bigger target than the thin strip
                h_flex()
                    .justify_between()
                    .text_xs()
                    .children((0..4).map(|i| {
                        let on = i == self.level;
                        div()
                            .id(("arch-lbl", i))
                            .cursor_pointer()
                            .when(!is_tar, |d| d.on_click(cx.listener(move |this, _, _, cx| {
                                this.level = i;
                                cx.notify();
                            })))
                            .when(on, |d| d.font_weight(FontWeight::MEDIUM).text_color(p.text))
                            .when(!on, |d| d.text_color(p.text_secondary))
                            .child(level_name(i))
                    })),
            );

        // encryption: switch, and the password box while it is on
        let encrypt = v_flex()
            .gap_2()
            .p_3()
            .rounded(theme::RADIUS)
            .border_1()
            .border_color(p.border)
            // no fill: like the advanced card it is border-only, so it never reads as a
            // darker band in the light theme
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(L::Lock).size(px(16.)).text_color(p.text_secondary))
                            .child(div().text_sm().font_weight(FontWeight::MEDIUM).text_color(p.text).child(t!("Encrypt with password"))),
                    )
                    .child(
                        h_flex()
                            .id("arch-enc")
                            .w(px(44.))
                            .h(px(24.))
                            .px(px(3.))
                            .items_center()
                            .rounded_full()
                            .border_1()
                            .cursor_pointer()
                            .when(self.encrypt, |d| d.bg(p.accent).border_color(p.accent).justify_end())
                            .when(!self.encrypt, |d| d.border_color(p.text_secondary).hover(|s| s.bg(p.hover)))
                            .child(
                                div()
                                    .size(px(16.))
                                    .rounded_full()
                                    .bg(if self.encrypt { p.accent_text } else { p.text_secondary }),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.encrypt = !this.encrypt;
                                cx.notify();
                            })),
                    ),
            )
            .when(self.encrypt, |col| {
                col.child(
                    h_flex()
                        .items_center()
                        .h(px(34.))
                        .px_2()
                        .gap_1()
                        .rounded(theme::RADIUS_SM)
                        .bg(p.content_bg)
                        .border_1()
                        .border_color(p.border)
                        .child(div().flex_1().child(Input::new(&self.password).appearance(false).bordered(false)))
                        .child(
                            div()
                                .id("arch-enc-eye")
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(24.))
                                .rounded(theme::RADIUS_SM)
                                .cursor_pointer()
                                .hover(|s| s.bg(p.hover))
                                .child(Icon::new(if self.pw_shown { L::EyeOff } else { L::Eye }).size(px(16.)).text_color(p.text_secondary))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.pw_shown = !this.pw_shown;
                                    this.password.update(cx, |s, cx| s.set_masked(!this.pw_shown, window, cx));
                                    cx.notify();
                                })),
                        ),
                )
            });

        // advanced: split parts and dictionary size, collapsible
        let advanced = v_flex()
            .rounded(theme::RADIUS)
            .border_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .id("arch-adv")
                    .justify_between()
                    .items_center()
                    .px_3()
                    .py_2()
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.advanced = !this.advanced;
                        cx.notify();
                    }))
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(Icon::new(if self.advanced { L::ChevronDown } else { L::ChevronRight }).size(px(14.)).text_color(p.text))
                            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(p.text).child(t!("Advanced options"))),
                    )
                    .child(div().text_xs().text_color(p.text_secondary).child({
                        let split = if self.split == 0 { t!("None") } else { SPLIT_SIZES[self.split - 1].0 };
                        let dict = if self.dict == 0 { t!("Automatic") } else { DICT_SIZES[self.dict - 1].0 };
                        t!("Split: {split} · Dict: {dict}", split = split, dict = dict)
                    })),
            )
            .when(self.advanced, |col| {
                col.child(
                    v_flex()
                        .gap_3()
                        .px_3()
                        .pb_3()
                        .pt_2p5()
                        .border_t_1()
                        .border_color(p.divider)
                        .child(
                            v_flex()
                                .gap_1p5()
                                .child(div().text_sm().text_color(p.text).child(t!("Split into parts")))
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .flex_wrap()
                                        .children(std::iter::once(t!("None").to_string())
                                            .chain(SPLIT_SIZES.iter().map(|(n, _)| n.to_string()))
                                            .enumerate()
                                            .map(|(ix, label)| {
                                                let on = ix == self.split;
                                                chip(&p, label, format!("arch-split-{ix}").into(), on, cx, move |this, cx| {
                                                    this.split = ix;
                                                    cx.notify();
                                                })
                                            })),
                                ),
                        )
                        .child(
                            v_flex()
                                .gap_1p5()
                                .child(div().text_sm().text_color(p.text).child(t!("Dictionary size (7z)")))
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .flex_wrap()
                                        .children(std::iter::once(t!("Automatic").to_string())
                                            .chain(DICT_SIZES.iter().map(|(n, _)| n.to_string()))
                                            .enumerate()
                                            .map(|(ix, label)| {
                                                let on = ix == self.dict;
                                                chip(&p, label, format!("arch-dict-{ix}").into(), on, cx, move |this, cx| {
                                                    this.dict = ix;
                                                    cx.notify();
                                                })
                                            })),
                                ),
                        ),
                )
            });

        let footer_btn = |label: SharedString, primary: bool, id: &'static str| {
            div()
                .id(id)
                .min_w(px(88.))
                .h(px(32.))
                .px_4()
                .flex()
                .items_center()
                .justify_center()
                .rounded(theme::RADIUS_SM)
                .text_sm()
                .cursor_pointer()
                .bg(if primary { p.accent } else { p.card_bg })
                .text_color(if primary { p.accent_text } else { p.text })
                // the quiet fill is what reads as hover on a light button; a mere opacity
                // shift on grey was invisible
                .when(!primary, |d| d.border_1().border_color(p.border).hover(|s| s.bg(p.hover)).active(|s| s.bg(p.pressed)))
                .when(primary, |d| d.hover(|s| s.opacity(0.9)).active(|s| s.opacity(0.8)))
                .child(label)
        };
        let footer = h_flex()
            .px_5()
            .py_3()
            .bg(p.hover)
            .border_t_1()
            .border_color(p.divider)
            .justify_end()
            .items_center()
            .child(
                h_flex()
                    .gap_2()
                    .child(footer_btn(t!("Cancel").into(), false, "arch-cancel").on_click(cx.listener(|_, _, window, cx| close(window, cx))))
                    .child(footer_btn(t!("Create").into(), true, "arch-create").on_click(cx.listener(|this, _, window, cx| this.create(window, cx)))),
            );

        // The format dropdown: a popup floating over the dialog. This gpui paints siblings in
        // tree order and has no z-index, so the panel is the layer's last child (over the
        // card) and positions itself from the format button's captured bounds.
        let menu: Option<AnyElement> = match self.format_open {
            true => self.fmt_rect.borrow().map(|b| {
            let w = px(220.);
            let left = px(f32::from(b.origin.x) + f32::from(b.size.width) - 220.);
            let top = px(f32::from(b.origin.y) + f32::from(b.size.height) + 4.);
            div()
                // remember where the panel landed so a click away can close just the dropdown
                .on_children_prepainted({
                    let rect = self.menu_rect.clone();
                    move |bounds, _, _| {
                        let mut r: Option<Bounds<Pixels>> = None;
                        for bb in bounds {
                            r = Some(match r {
                                Some(a) => a.union(&bb),
                                None => bb,
                            });
                        }
                        // grow it a little so a click on the panel's own padding counts as "on" it
                        *rect.borrow_mut() = r.map(|bb| Bounds {
                            origin: bb.origin - point(px(6.), px(6.)),
                            size: bb.size + size(px(12.), px(12.)),
                        })
                    }
                })
                .id("arch-fmt-menu")
                .occlude()
                .absolute()
                .left(left)
                .top(top)
                .w(w)
                .p_1()
                .rounded(theme::RADIUS)
                .border_1()
                .border_color(p.border)
                .bg(p.card_bg)
                .shadow_md()
                .children(self.formats.iter().enumerate().map(|(ix, f)| {
                    let on = ix == self.format;
                    h_flex()
                        .id(("arch-fmt-opt", ix))
                        .justify_between()
                        .items_center()
                        .px_2p5()
                        .py_1p5()
                        .rounded(theme::RADIUS_SM)
                        .cursor_pointer()
                        .text_xs()
                        .when(on, |d| d.bg(p.accent.alpha(0.1)).text_color(p.accent))
                        .when(!on, |d| d.text_color(p.text).hover(|s| s.bg(p.hover)))
                        .child(f.ext)
                        .child(div().text_color(p.text_secondary).child(crate::i18n::pct(f.ratio as f32 * 100.)))
                        .on_click(cx.listener(move |this, _, _, cx| this.set_format(ix, cx)))
                        .into_any_element()
                }))
                .into_any_element()
            }),
            false => None,
        };

        div()
            .id("archive-layer")
            .absolute()
            .inset_0()
            // modal: nothing behind the dialog gets hover, clicks or scroll
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .bg(hsla(0., 0., 0., 0.35))
            .track_focus(&self.focus)
            .on_mouse_down(MouseButton::Left, cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                // a click away from an open dropdown closes just the dropdown, not the dialog
                if this.format_open {
                    let over = this.fmt_rect.borrow().is_some_and(|r| r.contains(&ev.position))
                        || this.menu_rect.borrow().is_some_and(|r| r.contains(&ev.position));
                    if !over {
                        this.format_open = false;
                        cx.notify();
                    }
                }
            }))
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| match ev.keystroke.key.as_str() {
                "escape" => {
                    if this.format_open {
                        this.format_open = false;
                        cx.notify();
                    } else {
                        close(window, cx);
                    }
                    cx.stop_propagation();
                }
                "enter" if ev.keystroke.modifiers.control => {
                    this.create(window, cx);
                    cx.stop_propagation();
                }
                _ => {}
            }))
            .child(
                v_flex()
                    .w(px(460.))
                    .max_h(relative(0.92))
                    .rounded(theme::RADIUS)
                    .bg(p.card_bg)
                    .border_1()
                    .border_color(p.border)
                    .shadow_lg()
                    .overflow_hidden()
                    .text_color(p.text)
                    .child(v_flex().id("arch-body").gap_4().p_5().overflow_y_scroll().child(header).child(name_row).child(slider).child(encrypt).child(advanced))
                    .child(footer)
                    .with_animation("archive-in", Animation::new(std::time::Duration::from_millis(160)).with_easing(ease_out_quint()), |el, t| {
                        el.opacity(t).mt(px(10. * (1. - t)))
                    }),
            )
            // the dropdown is the layer's last child, so it paints over the card
            .children(menu)
    }
}