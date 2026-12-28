//! Cloud folders in the sidebar (`Settings::cloud_folders`): one row per mounted folder,
//! under a section of its own after KDE Connect. Mounted folders open like any other
//! folder; unmounted ones are not listed (the switch on the Cloud Folders settings page
//! mounts and unmounts them). Right-click opens and unmounts, and reaches Edit, Move and
//! Remove too.
//!
//! This is a child module of `workspace` (see the `#[path]` line there), like
//! `kde_connect_view.rs`, so the window file stays small. The state and the actions live
//! in [`crate::cloud`].

use super::*;
use crate::cloud;
use crate::settings::Settings;

impl Workspace {
    /// Adds the cloud folders section to the sidebar, after KDE Connect. The section shows
    /// when it is shown in Settings › Appearance › Sidebar sections and at least one
    /// folder is enabled. Its rows go into `els`, drawn in the user's section order (the
    /// heading is picked up and dropped like the others').
    pub(super) fn append_cloud(
        &mut self,
        els: &mut Vec<AnyElement>,
        cur: &Location,
        rail: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) {
        let st = cloud::status(cx);
        let (folders, hidden, folded_key) = {
            let s = cx.global::<Settings>();
            (
                s.cloud_folders.iter().filter(|f| f.enabled).cloned().collect::<Vec<_>>(),
                s.sidebar_hidden.iter().any(|h| h == "cloudfolders"),
                s.sidebar_folded.iter().any(|k| k == "cloudfolders"),
            )
        };
        if hidden || folders.is_empty() {
            return;
        }
        let header = |t: &'static str| {
            if rail {
                return div().mx_2().my_2().h(px(1.)).bg(p.divider);
            }
            div()
                .px_2()
                .pt_3()
                .pb_1()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text_tertiary)
                .child(t)
        };
        let order = cx.global::<Settings>().sidebar_sections_ordered();
        let mut head = header(t!("Cloud Folders"));
        if !rail {
            // right-click on the heading: the section's own menu (the settings page, the
            // wizard); the propagation stops so the fold toggle and the drag stay left-only
            head = head.on_mouse_down(MouseButton::Right, cx.listener(|this, _: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                this.cloud_section_menu(window, cx);
            }));
        }
        let fold = self.sidebar_fold(head, t!("Cloud Folders"), "cloudfolders", !rail && folded_key, rail, p, cx);
        els.push(self.section_head("cloudfolders", t!("Cloud Folders"), fold, rail, &order, cx));
        if !rail && folded_key {
            return;
        }
        // without rclone the rows lead nowhere: say so, and take the click to the page
        // with the install buttons
        if st.checked && st.bin.is_none() {
            els.push(
                div()
                    .id("sb-cloud-missing")
                    .px_2()
                    .py_1()
                    .rounded(theme::RADIUS_SM)
                    .text_xs()
                    .text_color(p.text_tertiary)
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .child(t!("rclone isn't installed — open Settings"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        crate::settings_view::open_page(crate::settings_view::Page::Cloud, cx);
                        this.open_settings_tab(window, cx);
                    }))
                    .into_any_element(),
            );
        }
        for (i, f) in folders.iter().enumerate() {
            // only the mounted ones are listed: an unmounted folder has nothing to open,
            // and the switch on the settings page is where it gets mounted
            if !st.mounts.iter().any(|m| m.path == f.mount_point) {
                continue;
            }
            let active = matches!(cur, Location::Path(cp) if cp.starts_with(&f.mount_point));
            let loc = Location::Path(f.mount_point.clone());
            els.push(self.sidebar_item(
                ("sb-cloudfold", i).into(),
                L::FolderOpen,
                None,
                p.text_secondary,
                f.name.clone(),
                loc,
                active,
                None,
                p,
                cx,
            )
            .into_any_element());
        }
    }

    /// Opens a cloud folder's row: an ordinary navigation when it's mounted, a mount first
    /// otherwise — the spinner shows on the row and the folder opens when rclone is up.
    pub(super) fn cloud_open(&mut self, name: String, new_tab: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = cloud::folder(cx, &name) else { return };
        let target = Location::Path(f.mount_point.clone());
        if cloud::path_mounted(cx, &f.mount_point) {
            if new_tab {
                self.open_place_tab(target, window, cx);
            } else {
                self.navigate(target, window, cx);
            }
            return;
        }
        // mounting takes a moment (it's the network): report back into this window
        let me = cx.entity().downgrade();
        let win = window.window_handle();
        cloud::mount(
            &name,
            Some(Box::new(move |ok, cx| {
                if !ok {
                    return;
                }
                let _ = win.update(cx, |_, window, cx| {
                    let _ = me.update(cx, |ws, cx| {
                        if new_tab {
                            ws.open_place_tab(target.clone(), window, cx);
                        } else {
                            ws.navigate(target.clone(), window, cx);
                        }
                    });
                });
            })),
            cx,
        );
    }

    /// Right-click on a cloud folder's sidebar row: Open, Mount/Unmount, and the settings
    /// dialogs (Move mount point…, Edit, Remove).
    pub(super) fn cloud_menu(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        use crate::fluent_menu::{Item, MenuIcon};
        let Some(f) = cloud::folder(cx, &name) else { return };
        let mounted = cloud::path_mounted(cx, &f.mount_point);
        let me = cx.entity().downgrade();
        let mut items = vec![Item::action(t!("Open"), MenuIcon::Lucide(L::SquareArrowOutUpRight), {
            let n = name.clone();
            move |window, cx| {
                let me = me.clone();
                let n = n.clone();
                let _ = me.update(cx, |ws, cx| ws.cloud_open(n, false, window, cx));
            }
        })];
        if mounted {
            items.push(Item::action(t!("Unmount"), MenuIcon::Lucide(L::Unplug), {
                let n = name.clone();
                move |_, cx| cloud::unmount(&n, cx)
            }));
        } else {
            items.push(Item::action(t!("Mount"), MenuIcon::Lucide(L::Link), {
                let n = name.clone();
                move |_, cx| cloud::mount(&n, None, cx)
            }));
        }
        items.push(Item::action(t!("Move mount point…"), MenuIcon::Lucide(L::Move), {
            let n = name.clone();
            // the chooser opens where the mount is now
            let initial = f.mount_point.clone();
            move |_, cx| {
                // the desktop's folder dialog, on the shell thread; the mount follows it
                let (tx, rx) = futures::channel::oneshot::channel::<Option<PathBuf>>();
                let title = t!("New place for the mount").to_string();
                let initial = initial.clone();
                rf_linux::sta::run(move |owner| {
                    let _ = tx.send(rf_linux::dialogs::pick(owner, &title, rf_linux::dialogs::Pick::Folder { initial: Some(initial.as_path()) }));
                });
                let n = n.clone();
                cx.spawn(async move |cx| {
                    let Ok(Some(dir)) = rx.await else { return };
                    let _ = cx.update(|cx| cloud::move_mount_point(&n, dir, cx));
                })
                .detach();
            }
        }));
        items.push(Item::action(t!("Edit settings…"), MenuIcon::Lucide(L::Pencil), {
            let n = name.clone();
            move |window, cx| crate::cloud_edit::open(&n, window, cx)
        }));
        items.push(Item::action(t!("Remove"), MenuIcon::Lucide(L::Trash), {
            let n = name.clone();
            move |window, cx| cloud::confirm_remove(&n, window, cx)
        }));
        crate::fluent_menu::show(crate::fluent_menu::Menu { quick: Vec::new(), items }, window.mouse_position(), window, cx);
    }

    /// Right-click on the section's heading: the two commands that belong to the section
    /// itself — the settings page where folders are mounted and switched, and the wizard
    /// for a new folder.
    pub(super) fn cloud_section_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::fluent_menu::{Item, MenuIcon};
        let me = cx.entity().downgrade();
        let items = vec![
            Item::action(t!("Settings"), MenuIcon::Lucide(L::Settings), {
                let me = me.clone();
                move |window, cx| {
                    let _ = me.update(cx, |ws, cx| {
                        crate::settings_view::open_page(crate::settings_view::Page::Cloud, cx);
                        ws.open_settings_tab(window, cx);
                    });
                }
            }),
            Item::action(t!("Add cloud folder"), MenuIcon::Lucide(L::CirclePlus), move |window, cx| {
                crate::cloud_add::open(window, cx);
            }),
        ];
        crate::fluent_menu::show(crate::fluent_menu::Menu { quick: Vec::new(), items }, window.mouse_position(), window, cx);
    }
}
