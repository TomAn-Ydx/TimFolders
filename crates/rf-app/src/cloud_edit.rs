//! The cloud folder edit window: how much a folder caches, whether it mounts at startup
//! and shows in the sidebar. The mount point is shown but not typed — a free text box let
//! anyone paste anything, and moving a folder to another place is the cloud page's
//! "Move…" job, which asks with a folder picker. A modal window (`WindowKind::Dialog`,
//! like the icon picker and the Properties window) of a fixed size: the compositor blocks
//! the window it was opened from while this one is up, and lifts the block when it closes.
//! The account behind the folder isn't editable — remove the folder and add it again for
//! that (the Add cloud folder window in [`crate::cloud_add`] walks the whole connection
//! through in one window).

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, TitleBar, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::cloud::{self, VFS};
use crate::settings::{self, CloudFolder};
use crate::t;
use crate::theme::Palette;

/// Opens the edit window for the cloud folder `name`, centred on the display of the window
/// the call came from.
pub fn open(name: &str, window: &mut Window, cx: &mut App) {
    let Some(f) = cloud::folder(cx, name) else { return };
    let display = window.display(cx).map(|d| d.id());
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(display, size(px(520.), px(640.)), cx))),
        display_id: display,
        window_background: cx.global::<crate::settings::Settings>().backdrop.appearance(),
        app_id: crate::sys::app_id("rfiles"),
        // a modal window, like the icon picker and Properties: the OS blocks the window it
        // was launched from while this one is up, and lifts the block when it closes
        kind: WindowKind::Dialog,
        // the layout is made for one size; letting it resize only made it worse
        is_resizable: false,
        ..TitleBar::window_options()
    };
    if let Err(e) = gpui_kit::open_window(options, cx, move |_, cx| cx.new(|cx| EditView::new(f, cx))) {
        log::error!("cloud edit window: {e:#}");
    }
}

pub struct EditView {
    /// The folder being edited; its name, remote and mount point are fixed here (see the
    /// module docs).
    folder: CloudFolder,
    /// The chosen `--vfs-cache-mode` (an index into [`VFS`]).
    vfs: usize,
    /// The chosen auto mount: 0 = off, 1 = when rfiles starts, 2 = at system start
    /// (a systemd user service). The two "on" choices stay exclusive.
    auto: usize,
    /// "Show in the sidebar".
    show_in: bool,
    focus: FocusHandle,
    /// The window's backdrop follows the setting while the window is open.
    applied_backdrop: Option<crate::settings::BackdropPref>,
}

/// The auto-mount choices, in radio order: what each does, in a wrapped line.
pub(crate) fn auto_choices() -> [(&'static str, &'static str); 3] {
    // the strings go through t!() at draw time; these are the keys
    [
        ("Off", "The folder mounts only when you ask — from the cloud page or the sidebar."),
        ("When rfiles starts", "rfiles mounts it in the background each time rfiles starts."),
        ("At system start", "A systemd user service mounts it at login, whether rfiles runs or not."),
    ]
}

impl EditView {
    fn new(f: CloudFolder, cx: &mut Context<Self>) -> Self {
        Self {
            vfs: VFS.iter().position(|v| *v == f.vfs_cache).unwrap_or(VFS.len() - 1),
            auto: if f.auto_system { 2 } else if f.auto_mount { 1 } else { 0 },
            show_in: f.enabled,
            focus: cx.focus_handle(),
            applied_backdrop: None,
            folder: f,
        }
    }

    /// Writes the edited record. The mount point isn't touched here — moving a folder is
    /// the cloud page's "Move…", which picks the new place with a folder picker.
    fn save(&mut self, cx: &mut App) {
        let update = CloudFolder {
            enabled: self.show_in,
            auto_mount: self.auto == 1,
            auto_system: self.auto == 2,
            vfs_cache: VFS[self.vfs].to_string(),
            ..self.folder.clone()
        };
        settings::update(cx, |s| {
            if let Some(slot) = s.cloud_folders.iter_mut().find(|c| c.name == update.name) {
                *slot = update.clone();
            }
        });
        // the system-start unit follows the record: set up when turned on (started now
        // unless the folder is mounted already), taken down when turned off
        let was_sys = self.folder.auto_system;
        if update.auto_system {
            let start = !cloud::path_mounted(cx, &update.mount_point);
            cloud::apply_auto_system(&update, cloud::AutoSystem::Enable { start }, cx);
        } else if was_sys {
            cloud::apply_auto_system(&update, cloud::AutoSystem::Unset, cx);
        }
        let saved = self.folder.name.clone();
        cloud::edit(cx, move |s| s.note = Some(t!("Saved {name}.", name = saved).to_string()));
        cloud::refresh(cx);
    }

    /// One checkbox row, drawn like the prompt dialog's: a small accent box with a tick
    /// when on. It toggles "Show in the sidebar".
    fn check_row(&self, ix: usize, label: SharedString, on: bool, p: &Palette, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_row()
            .gap_2()
            .items_center()
            .cursor_pointer()
            .child(
                div()
                    .id(("cloud-edit-check", ix))
                    .w(px(14.))
                    .h(px(14.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(3.))
                    .border_1()
                    .when(on, |d| d.bg(p.accent).border_color(p.accent))
                    .when(!on, |d| d.border_color(p.text_secondary).hover(|s| s.border_color(p.text)))
                    .when(on, |d| d.child(Icon::new(L::Check).size(px(10.)).text_color(p.accent_text)))
                    .on_click(cx.listener(move |this: &mut Self, _, _, cx| {
                        this.show_in = !this.show_in;
                        cx.notify();
                    })),
            )
            .child(div().text_sm().child(label))
    }

    /// One radio row: the dot, the label, and the wrapped line that explains it — the
    /// prompt dialog's radios, drawn here so the cache and auto-mount groups match.
    /// `group` says which pick the click changes: 0 = the cache mode, 1 = auto mount.
    fn radio_row(&self, ix: usize, group: usize, label: SharedString, desc: SharedString, on: bool, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id(("cloud-edit-radio", group * 1000 + ix))
            .flex()
            .flex_row()
            .gap_2()
            .items_start()
            .cursor_pointer()
            .on_click(cx.listener(move |this: &mut Self, _, _, cx| {
                if group == 0 {
                    this.vfs = ix;
                } else {
                    this.auto = ix;
                }
                cx.notify();
            }))
            .child(
                div()
                    .mt(px(3.))
                    .w(px(14.))
                    .h(px(14.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(7.))
                    .border_1()
                    .border_color(if on { p.accent } else { p.text_secondary })
                    .when(on, |d| d.child(div().w(px(6.)).h(px(6.)).rounded(px(3.)).bg(p.accent))),
            )
            .child(
                // the column gets the leftover width so the lines wrap inside it
                // instead of running past the window's edge
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0()
                    .child(div().text_sm().when(on, |d| d.font_weight(FontWeight::MEDIUM)).child(label))
                    .child(div().text_xs().text_color(p.text_secondary).child(desc)),
            )
    }
}

/// The mode as a label: rclone's lowercase value with a capital first letter ("off" is
/// what goes to the command line; "Off" is what people read).
pub(crate) fn capitalize(mode: &str) -> SharedString {
    let mut c = mode.chars();
    match c.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), c.as_str()).into(),
        None => mode.into(),
    }
}

/// One line per `--vfs-cache-mode` value, after rclone's own docs: what the mode does, so
/// the radio row explains itself.
pub(crate) fn vfs_help(mode: &str) -> SharedString {
    match mode {
        "off" => t!("Nothing is cached: reads and writes go straight to the cloud. Some apps can't open a file for both reading and writing.").into(),
        "minimal" => t!("Like off, but files opened for both reading and writing are buffered on disk. Uses very little extra disk.").into(),
        "writes" => t!("Writes are buffered on disk and uploaded in the background; reads go straight to the cloud. All normal operations work.").into(),
        _ => t!("Everything read or written is cached on disk — only the parts actually downloaded. Most compatible, fastest to revisit, most disk.").into(),
    }
}

impl Render for EditView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let backdrop = cx.global::<crate::settings::Settings>().backdrop;
        if self.applied_backdrop != Some(backdrop) {
            self.applied_backdrop = Some(backdrop);
            window.set_background_appearance(backdrop.appearance());
        }
        let title = format!("{} — {}", t!("Edit"), self.folder.name);
        window.set_window_title(&title);
        let where_ = format!("{} → {}", self.folder.remote, self.folder.mount_point.display());

        // the cache mode: one radio row per rclone `--vfs-cache-mode` value, each saying in
        // a wrapped line what the mode does — a row of four bare words made anyone guess
        let mut radios = v_flex().gap_2();
        for (oi, o) in VFS.iter().enumerate() {
            radios = radios.child(self.radio_row(oi, 0, capitalize(o), vfs_help(o), oi == self.vfs, &p, cx));
        }
        let choice_row = v_flex()
            .gap_1()
            .child(div().text_xs().text_color(p.text_secondary).child(t!("File cache")))
            .child(radios);

        // when the folder mounts by itself: nothing, with rfiles, or at system start
        // through a systemd user service
        let mut auto_radios = v_flex().gap_2();
        for (ai, (label, desc)) in auto_choices().into_iter().enumerate() {
            auto_radios = auto_radios.child(self.radio_row(ai, 1, crate::i18n::t(label).into(), crate::i18n::t(desc).into(), self.auto == ai, &p, cx));
        }
        let auto_row = v_flex()
            .gap_1()
            .child(div().text_xs().text_color(p.text_secondary).child(t!("Auto mount")))
            .child(auto_radios);

        let body = v_flex()
            .flex_1()
            .min_h_0()
            .p_5()
            .gap_3()
            .child(div().text_sm().text_color(p.text_secondary).child(where_))
            .child(choice_row)
            .child(auto_row)
            .child(self.check_row(0, t!("Show in the sidebar").into(), self.show_in, &p, cx));

        let footer = h_flex()
            .px_5()
            .py_3()
            .gap_2()
            .items_center()
            .justify_end()
            .border_t_1()
            .border_color(p.divider)
            .child(
                crate::properties_view::dialog_button(&p, "cloud-edit-cancel", None, t!("Cancel"), false, false)
                    .on_click(|_, window, _| window.remove_window()),
            )
            .child(
                crate::properties_view::dialog_button(&p, "cloud-edit-save", None, t!("Save"), true, false)
                    .on_click(cx.listener(|this: &mut Self, _, window, cx| {
                        this.save(cx);
                        window.remove_window();
                    })),
            );

        v_flex()
            .size_full()
            .bg(p.window_bg)
            .text_color(p.text)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|_, ev: &KeyDownEvent, window, _| {
                if ev.keystroke.key.as_str() == "escape" {
                    window.remove_window();
                }
            }))
            .child(
                TitleBar::new()
                    .h(px(44.))
                    .bg(p.titlebar_bg)
                    .child(
                        div()
                            .px_3()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(L::Cloud).size(px(16.)).text_color(p.text_secondary))
                            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(title)),
                    ),
            )
            .child(body)
            .child(footer)
    }
}