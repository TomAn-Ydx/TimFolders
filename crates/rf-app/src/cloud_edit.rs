//! The cloud folder edit window: whether the folder is mounted, where it is mounted (with
//! its Move…), how much it caches and whether it mounts at startup. The mount point is
//! shown but not typed — a free text box let anyone paste anything, and Move… asks with a
//! folder picker.
//! A modal window (`WindowKind::Dialog`, like the icon picker and the Properties window) of
//! a fixed size: the compositor blocks the window it was opened from while this one is up,
//! and lifts the block when it closes. The account behind the folder isn't editable —
//! remove the folder and add it again for that (the Add cloud folder window in
//! [`crate::cloud_add`] walks the whole connection through in one window).

use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, TitleBar, h_flex, v_flex};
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
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(display, size(px(520.), px(430.)), cx))),
        display_id: display,
        window_background: cx.global::<crate::settings::Settings>().backdrop.appearance(),
        app_id: crate::sys::app_id("timfolders"),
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
    /// The chosen auto mount: 0 = off, 1 = when TimFolders starts, 2 = at system start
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
        ("When TimFolders starts", "TimFolders mounts it in the background each time TimFolders starts."),
        ("At system start", "A systemd user service mounts it at login, whether TimFolders runs or not."),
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

    /// Writes the edited record. The mount point isn't touched here — Move… above picks
    /// the new place with a folder picker.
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

    /// The File cache dropdown: rclone's `--vfs-cache-mode` values, each option carrying
    /// its line in a tooltip; the line under the field (in `render`) says what the chosen
    /// mode does.
    fn vfs_select(&mut self, cx: &mut Context<Self>, p: &Palette) -> AnyElement {
        let weak = cx.entity().downgrade();
        let shown: SharedString = capitalize(VFS[self.vfs]);
        let choices = move |_app: &App| {
            let cur = weak.upgrade().map(|v| v.read(_app).vfs).unwrap_or(0);
            VFS
                .iter()
                .enumerate()
                .map(|(ix, o)| {
                    let weak = weak.clone();
                    crate::select_box::Choice::new(capitalize(o), ix == cur, move |_, cx: &mut App| {
                        if let Some(v) = weak.upgrade() {
                            let _ = v.update(cx, |this, cx| {
                                this.vfs = ix;
                                cx.notify();
                            });
                        }
                    })
                    .with_tip(vfs_help(o))
                })
                .collect()
        };
        crate::select_box::select_box("cloud-edit-vfs", p, shown, choices)
    }

    /// The Auto mount dropdown: off, when TimFolders starts, at system start — each option
    /// carrying its line in a tooltip, the chosen one's line under the field.
    fn auto_select(&mut self, cx: &mut Context<Self>, p: &Palette) -> AnyElement {
        let weak = cx.entity().downgrade();
        let shown: SharedString = crate::i18n::t(auto_choices()[self.auto].0).into();
        let choices = move |_app: &App| {
            let cur = weak.upgrade().map(|v| v.read(_app).auto).unwrap_or(0);
            auto_choices()
                .into_iter()
                .enumerate()
                .map(|(ix, (label, desc))| {
                    let weak = weak.clone();
                    let label: SharedString = crate::i18n::t(label).into();
                    crate::select_box::Choice::new(label, ix == cur, move |_, cx: &mut App| {
                        if let Some(v) = weak.upgrade() {
                            let _ = v.update(cx, |this, cx| {
                                this.auto = ix;
                                cx.notify();
                            });
                        }
                    })
                    .with_tip(crate::i18n::t(desc))
                })
                .collect()
        };
        crate::select_box::select_box("cloud-edit-auto", p, shown, choices)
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
        // the window wears its own icon — a cloud, the symbol of the section it belongs to
        crate::window_icon::apply(window, &[], L::Cloud, p.accent);
        let where_ = format!("{} → {}", self.folder.remote, self.folder.mount_point.display());

        // the mount point and its Move… — the cloud page's row job, moved into this
        // window: the app's own folder picker asks for the new place, the mount follows
        // and remounts there
        let weak = cx.entity().downgrade();
        let name = self.folder.name.clone();
        let initial = self.folder.mount_point.clone();
        let move_btn = crate::properties_view::dialog_button(&p, "cloud-edit-move", None, t!("Move…"), false, false)
            .on_click(move |_, _, cx| {
                let n = name.clone();
                let weak = weak.clone();
                let rx = crate::picker::pick_folder_in_app(t!("New place for the mount").to_string(), Some(initial.clone()), cx);
                cx.spawn(async move |cx| {
                    let Ok(Some(dir)) = rx.await else { return };
                    let _ = cx.update(|cx| {
                        cloud::move_mount_point(&n, dir, cx);
                        // the record follows the mount: the window shows the new place
                        if let Some(v) = weak.upgrade() {
                            let _ = v.update(cx, |this, cx| {
                                if let Some(f) = cloud::folder(cx, &this.folder.name) {
                                    this.folder = f;
                                }
                                cx.notify();
                            });
                        }
                    });
                })
                .detach();
            });

        // rclone's live state: the Mount switch reads it, and a running mount or unmount
        // shows a spinner in its place
        let st = cloud::status(cx);
        let mounted = st.mounts.iter().any(|m| m.path == self.folder.mount_point);
        let busy = st.busy.contains(&self.folder.name);

        // Mount — the cloud page row's switch here too, and the window's first control:
        // on means mounted, off means not; flipping it mounts or unmounts at once
        let mount_ctl = if busy {
            Icon::new(L::LoaderCircle).size(px(16.)).text_color(p.text_tertiary).into_any_element()
        } else {
            crate::settings_view::switch(("cloud-edit-mounted", 0usize), &p, mounted, {
                let n = self.folder.name.clone();
                move |_, cx| {
                    if mounted {
                        cloud::unmount(&n, cx)
                    } else {
                        cloud::mount(&n, None, cx)
                    }
                }
            })
        };

        // the cache mode: the dropdown shows the chosen one, the line under it says what
        // the mode does — every option carries its line in a tooltip
        let choice_row = v_flex()
            .gap_1()
            .child(div().text_xs().text_color(p.text_secondary).child(t!("File cache")))
            .child(self.vfs_select(cx, &p))
            .child(div().text_xs().text_color(p.text_secondary).child(vfs_help(VFS[self.vfs])));

        // when the folder mounts by itself: nothing, with TimFolders, or at system start
        // through a systemd user service
        let auto_row = v_flex()
            .gap_1()
            .child(div().text_xs().text_color(p.text_secondary).child(t!("Auto mount")))
            .child(self.auto_select(cx, &p))
            .child(div().text_xs().text_color(p.text_secondary).child(crate::i18n::t(auto_choices()[self.auto].1)));

        let body = v_flex()
            .flex_1()
            .min_h_0()
            .p_5()
            .gap_3()
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(div().flex_1().text_sm().child(t!("Mount")))
                    .child(mount_ctl),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_overflow(crate::theme::ellipsis())
                            .text_sm()
                            .text_color(p.text_secondary)
                            .child(where_),
                    )
                    .child(move_btn),
            )
            .child(choice_row)
            .child(auto_row);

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
            .child(body)
            .child(footer)
            // the open dropdown, painted on top: the cache and auto-mount fields are
            // select boxes, and their panels are this window's job to paint (as the
            // Add cloud folder window's are)
            .children(crate::select_box::current(window, cx))
    }
}