//! Recycle Bin page: list deleted items, restore, empty. All shell work off the UI thread.
//!
//! The list looks like the folder's: the details view's own column header (the shared
//! component — click to sort, drag the edge to resize, double-click to fit), the columns
//! kept to the left at their saved widths (Settings → `recycle`, kept between sessions),
//! the columns after Name scrolling sideways by wheel or by the bar under them — under the
//! scrollbar settings, as the details view's do — while Name stands still, the scrollbar
//! Settings → "Show scrollbar" asks for, and the desktop's own pictures for the items (the
//! same cache the file list draws from), with the bundled glyph standing in while a picture
//! loads.

use crate::t;
use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as L;
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_core::{format, SortDir};
use rf_core::{Entry, EntryKind};
use rf_linux::recycle::RecycleItem;

use crate::column_header::{self, Cell, ColumnGhost, ColumnHeader, Event as HeaderEvent, Spec};
use crate::image_cache::ImageCache;
use crate::theme::{self, Palette};

/// The Trash's sideways bar thumb in the hand — its own payload type, so a folder pane's
/// sideways drag (a split pane's other half) never reaches it.
struct TrashSidewaysDrag;

/// The Trash's columns, as their headers sort them.
#[derive(Clone, Copy, PartialEq)]
enum SortCol {
    Name,
    Location,
    Deleted,
    Size,
}

pub struct RecycleView {
    /// The file list's picture cache: the rows wear the desktop's own icons.
    images: Entity<ImageCache>,
    /// The list's scroll position, so the scrollbar can follow it.
    scroll: UniformListScrollHandle,
    /// The column header — the details view's own component.
    header: Option<Entity<ColumnHeader>>,
    /// The items in load order (newest deleted first); the rows follow `order`.
    items: Vec<RecycleItem>,
    /// The rows' order: indices into `items`, per the header's sort.
    order: Vec<usize>,
    /// The column the rows are sorted by, and its direction.
    sort: (SortCol, SortDir),
    /// The four columns' widths (px) — [Original location, Date deleted, Size, Name]: the
    /// live ones while a drag runs, the saved ones (Settings → `recycle`) otherwise.
    col_live: Option<[f32; 4]>,
    /// The debounced width save's generation, so a paused drag writes once (see
    /// [`Self::schedule_col_save`]).
    col_save_gen: u64,
    /// How far the columns after Name are scrolled sideways, px: the header's strip and the
    /// rows' shift by it; the Name column stays.
    h_off: f32,
    /// The view's own width, px, probed at paint — the sideways room is worked out from it.
    content_width: Pixels,
    /// The sideways bar's track: (left px, width px), probed at paint.
    hbar_track: std::rc::Rc<std::cell::Cell<(f32, f32)>>,
    /// Where in the track the thumb was grabbed, px.
    hbar_grab: std::rc::Rc<std::cell::Cell<f32>>,
    /// When the last sideways scroll happened: AutoHide shows the bar for a moment after.
    sideways_last: Option<Instant>,
    /// The delayed sideways-hide repaint's generation, so only the latest one acts.
    sideways_hide_gen: u64,
    selected: HashSet<usize>,
    loading: bool,
    busy: bool,
    _task: Option<Task<()>>,
}

impl RecycleView {
    pub fn new(images: Entity<ImageCache>, cx: &mut Context<Self>) -> Self {
        // pictures are read in the background: repaint when the cache gains one
        cx.observe(&images, |_, _, cx| cx.notify()).detach();
        let mut this = Self {
            images,
            scroll: UniformListScrollHandle::new(),
            header: None,
            items: Vec::new(),
            order: Vec::new(),
            // newest deleted first, as the page has always shown them
            sort: (SortCol::Deleted, SortDir::Desc),
            col_live: None,
            col_save_gen: 0,
            h_off: 0.,
            content_width: px(900.),
            hbar_track: std::rc::Rc::new(std::cell::Cell::new((0., 0.))),
            hbar_grab: std::rc::Rc::new(std::cell::Cell::new(0.)),
            sideways_last: None,
            sideways_hide_gen: 0,
            selected: HashSet::new(),
            loading: true,
            busy: false,
            _task: None,
        };
        this.reload(cx);
        this
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.loading = true;
        let work = cx.background_spawn(async move {
            rf_linux::shell::ensure_com();
            rf_linux::recycle::list().unwrap_or_default()
        });
        self._task = Some(cx.spawn(async move |this, cx| {
            let mut items = work.await;
            items.sort_by(|a, b| b.deleted_ms.cmp(&a.deleted_ms));
            let _ = this.update(cx, |v, cx| {
                v.items = items;
                v.order = (0..v.items.len()).collect();
                v.reorder();
                v.selected.clear();
                v.loading = false;
                v.busy = false;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn run(&mut self, cx: &mut Context<Self>, f: impl FnOnce() -> anyhow::Result<()> + Send + 'static) {
        self.busy = true;
        let work = cx.background_spawn(async move {
            rf_linux::shell::ensure_com();
            if let Err(e) = f() {
                log::warn!("recycle: {e:#}");
            }
        });
        cx.spawn(async move |this, cx| {
            work.await;
            let _ = this.update(cx, |v, cx| v.reload(cx));
        })
        .detach();
        cx.notify();
    }

    fn restore_selected(&mut self, cx: &mut Context<Self>) {
        let items: Vec<RecycleItem> = self.selected.iter().filter_map(|&i| self.items.get(i).cloned()).collect();
        if !items.is_empty() {
            self.run(cx, move || rf_linux::recycle::restore(&items));
        }
    }

    fn empty_bin(&mut self, cx: &mut Context<Self>) {
        // confirm = true → Windows asks the user first
        self.run(cx, || rf_linux::recycle::empty(true));
    }

    /// Puts `order` in the header's sort order; equal items keep the load order.
    fn reorder(&mut self) {
        let (col, dir) = self.sort;
        let items = &self.items;
        self.order.sort_by(|&a, &b| {
            let (a, b) = (&items[a], &items[b]);
            let c = match col {
                SortCol::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                SortCol::Location => a
                    .original_location
                    .to_lowercase()
                    .cmp(&b.original_location.to_lowercase())
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
                SortCol::Deleted => a.deleted_ms.cmp(&b.deleted_ms),
                SortCol::Size => a.size.cmp(&b.size),
            };
            if dir == SortDir::Desc {
                c.reverse()
            } else {
                c
            }
        });
    }

    /// A header was clicked: the same column flips its way, another starts as the details
    /// view starts it (dates and sizes newest/biggest first).
    fn set_sort(&mut self, col: SortCol, cx: &mut Context<Self>) {
        let (key, dir) = self.sort;
        self.sort = if key == col {
            (col, dir.flip())
        } else {
            (col, match col {
                SortCol::Deleted | SortCol::Size => SortDir::Desc,
                _ => SortDir::Asc,
            })
        };
        self.reorder();
        cx.notify();
    }

    /// What the shared column header asks of the Trash.
    fn header_event(&mut self, _source: &Entity<ColumnHeader>, ev: &HeaderEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            HeaderEvent::Sort(ix) => {
                let col = match ix {
                    0 => SortCol::Location,
                    1 => SortCol::Deleted,
                    2 => SortCol::Size,
                    3 => SortCol::Name,
                    _ => return,
                };
                self.set_sort(col, cx);
            }
            // the Trash sorts by a single column: Shift has nothing to add
            HeaderEvent::SortAdded(_) => {}
            HeaderEvent::Resize(ix, w) => {
                let mut widths = self.col_widths(cx);
                widths[*ix] = *w;
                self.col_live = Some(widths);
                self.schedule_col_save(cx);
                cx.notify();
            }
            HeaderEvent::Fit(ix) => {
                let mut widths = self.col_widths(cx);
                widths[*ix] = self.fit_column(*ix, window);
                self.col_live = Some(widths);
                self.schedule_col_save(cx);
                cx.notify();
            }
            // the Trash's columns don't move about
            HeaderEvent::Reorder(..) => {}
            HeaderEvent::MenuRight => {
                // the same menu as the details view: fit every column to its contents; Name
                // keeps its own width, as the details view's does
                let me = cx.entity().downgrade();
                let fit = crate::fluent_menu::Item::action(t!("Size all columns to fit"), crate::fluent_menu::MenuIcon::Lucide(L::MoveHorizontal), move |window, cx| {
                    let _ = me.update(cx, |v, cx| {
                        let mut widths = v.col_widths(cx);
                        for ix in 0..3 {
                            widths[ix] = v.fit_column(ix, window);
                        }
                        v.col_live = Some(widths);
                        v.schedule_col_save(cx);
                        cx.notify();
                    });
                });
                crate::fluent_menu::show(crate::fluent_menu::Menu { quick: Vec::new(), items: vec![fit] }, window.mouse_position(), window, cx);
            }
        }
    }

    /// The four columns' widths (px) — [Original location, Date deleted, Size, Name]: the
    /// live ones while a drag runs, the saved ones otherwise.
    fn col_widths(&self, cx: &App) -> [f32; 4] {
        self.col_live.unwrap_or_else(|| {
            let c = &cx.global::<crate::settings::Settings>().recycle;
            [c.widths[0], c.widths[1], c.widths[2], c.name_width].map(f32::from)
        })
    }

    /// Writes dragged column widths to Settings once the drag pauses (a save per move would
    /// rewrite settings.toml dozens of times a second), as the details view's does.
    fn schedule_col_save(&mut self, cx: &mut Context<Self>) {
        self.col_save_gen += 1;
        let generation = self.col_save_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(400)).await;
            let _ = this.update(cx, |v, cx| {
                if v.col_save_gen != generation {
                    return;
                }
                if let Some(w) = v.col_live.take() {
                    crate::settings::update(cx, |s| {
                        s.recycle.name_width = w[3] as u16;
                        s.recycle.widths = [w[0], w[1], w[2]].map(|x| x as u16);
                    });
                }
            });
        })
        .detach();
    }

    /// The columns after Name, sideways: how wide they are together, and how much of that the
    /// pane shows beside the Name column (which keeps its saved width). More than it shows is
    /// scrolled to (`h_off`).
    fn sideways_room(&self, cx: &App) -> (f32, f32) {
        let cw = self.col_widths(cx);
        let used = cw[0] + cw[1] + cw[2];
        let avail = f32::from(self.content_width) - 20.;
        (used, (avail - cw[3]).max(0.).min(used))
    }

    /// How far the columns after Name can be scrolled sideways (0: they all fit).
    fn sideways_most(&self, cx: &App) -> f32 {
        let (used, shown) = self.sideways_room(cx);
        (used - shown).max(0.)
    }

    /// Scrolls the columns after Name sideways to `x` (a wheel, the bar).
    fn scroll_sideways_to(&mut self, x: f32, cx: &mut Context<Self>) {
        let x = x.clamp(0., self.sideways_most(cx)).round();
        if (x - self.h_off).abs() >= 0.5 {
            self.h_off = x;
            self.sideways_last = Some(Instant::now());
            self.schedule_sideways_hide(cx);
            cx.notify();
        }
    }

    /// Whether the sideways bar shows, per Settings → Layout: "Show scrollbar" off keeps it
    /// away, "Scrollbar behavior" Always shows it while the columns don't all fit, and
    /// AutoHide for a moment after the last sideways scroll (as a scrollbar that fades).
    fn sideways_bar_visible(&self, cx: &App) -> bool {
        let s = cx.global::<crate::settings::Settings>();
        if !s.show_scrollbar {
            return false;
        }
        match s.scrollbar_behavior {
            crate::settings::ScrollbarBehavior::Always => true,
            crate::settings::ScrollbarBehavior::AutoHide => {
                self.sideways_last.is_some_and(|t| t.elapsed() < Duration::from_secs(2))
            }
        }
    }

    /// The AutoHide bar steps aside a moment after the last sideways scroll; the repaint
    /// comes a beat later, so a drag or a wheel still in progress keeps it.
    fn schedule_sideways_hide(&mut self, cx: &mut Context<Self>) {
        self.sideways_hide_gen += 1;
        let generation = self.sideways_hide_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(2200)).await;
            let _ = this.update(cx, |v, cx| {
                if v.sideways_hide_gen == generation {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The sideways scrollbar, under the columns after Name, while they don't all fit and the
    /// scrollbar settings ask for it. Its thumb is dragged; a click on the track puts the
    /// thumb's middle there.
    fn sideways_bar(&self, p: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        use crate::sidebar_tree::{BAR_H, bar_thumb};
        let (used, shown) = self.sideways_room(cx);
        let most = (used - shown).max(0.);
        if most < 1. || !self.sideways_bar_visible(cx) {
            return None;
        }
        let (start, share) = bar_thumb(self.h_off.clamp(0., most), most, shown);
        let (track, grab) = (self.hbar_track.clone(), self.hbar_grab.clone());
        let probe = canvas(
            {
                let track = track.clone();
                move |b, _, _| track.set((f32::from(b.origin.x), f32::from(b.size.width)))
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let (thumb, thumb_hover) = (p.text_tertiary.opacity(0.55), p.text_secondary.opacity(0.8));
        let thumb_el = div()
            .id("recycle-sideways-thumb")
            .group("recycle-sideways-thumb")
            .absolute()
            .top_0()
            .h_full()
            .left(relative(start))
            .w(relative(share))
            .flex()
            .items_center()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_drag(TrashSidewaysDrag, move |_, at: gpui_kit::Point<Pixels>, _, cx| {
                grab.set(f32::from(at.x));
                cx.new(|_| ColumnGhost)
            })
            .child(div().w_full().h(px(4.)).rounded_full().bg(thumb).group_hover("recycle-sideways-thumb", move |s| s.h(px(6.)).bg(thumb_hover)));
        Some(
            div()
                .id("recycle-sideways-bar")
                .absolute()
                .left(px(10. + self.col_widths(cx)[3]))
                .right(px(10.))
                .bottom_0()
                .h(px(BAR_H))
                .occlude()
                .child(probe)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        let (left, wide) = track.get();
                        if wide > 1. {
                            let at = f32::from(ev.position.x) - left - wide * share / 2.;
                            this.slide_sideways_bar(at, wide, cx);
                        }
                    }),
                )
                .on_drag_move(cx.listener(|this, ev: &DragMoveEvent<TrashSidewaysDrag>, _, cx| {
                    let (left, wide) = (f32::from(ev.bounds.origin.x), f32::from(ev.bounds.size.width));
                    let at = f32::from(ev.event.position.x) - left - this.hbar_grab.get();
                    this.slide_sideways_bar(at, wide, cx);
                }))
                .child(thumb_el)
                .into_any_element(),
        )
    }

    /// The bar's thumb was put `left` pixels into its track `track` wide: the columns go there.
    fn slide_sideways_bar(&mut self, left: f32, track: f32, cx: &mut Context<Self>) {
        // the bar is in hand: AutoHide keeps it, however small the move (a still thumb keeps
        // the drag alive)
        self.sideways_last = Some(Instant::now());
        self.schedule_sideways_hide(cx);
        let (used, shown) = self.sideways_room(cx);
        let most = (used - shown).max(0.);
        let to = crate::sidebar_tree::bar_slide(left, track, most, shown);
        self.scroll_sideways_to(to, cx);
    }

    /// The width column `ix` needs for its title and its widest entry, px — [Original location,
    /// Date deleted, Size, Name], measured as the details view measures its columns.
    fn fit_column(&self, ix: usize, window: &mut Window) -> f32 {
        let rem = f32::from(window.rem_size());
        let header = match ix {
            0 => t!("Original location"),
            1 => t!("Date deleted"),
            2 => t!("Size"),
            _ => t!("Name"),
        };
        // the label, and the sort arrow it may carry
        let mut widest = column_header::text_px(window, header, rem * 0.75, false) + 16.;
        for &i in &self.order {
            let it = &self.items[i];
            let (date, size) = (format::datetime(it.deleted_ms), format::size(it.size));
            let text = match ix {
                0 => it.original_location.as_str(),
                1 => date.as_str(),
                2 => size.as_str(),
                _ => it.name.as_str(),
            };
            // the Name column wears the item's picture beside the name, inside its width
            let icon = if ix == 3 { 16. } else { 0. };
            widest = widest.max(icon + column_header::text_px(window, text, rem * 0.875, false));
        }
        column_header::fit_px(widest)
    }
}

fn button(id: &'static str, icon: L, label: &'static str, enabled: bool, p: &Palette) -> Stateful<Div> {
    h_flex()
        .id(id)
        .h(px(30.))
        .px_3()
        .gap_2()
        .items_center()
        .rounded(theme::RADIUS_SM)
        .text_sm()
        .bg(p.hover)
        .when(enabled, |d| d.hover(|s| s.bg(p.pressed)).cursor_pointer())
        .when(!enabled, |d| d.opacity(0.5))
        .child(Icon::new(icon).size(px(14.)))
        .child(label)
}

impl Render for RecycleView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        // (the pane got wider, a column narrower: the sideways offset stays within what there
        // is to scroll to)
        self.h_off = self.h_off.clamp(0., self.sideways_most(cx));
        let total: u64 = self.items.iter().map(|i| i.size).sum();
        let has_sel = !self.selected.is_empty();
        // Settings → Appearance → "Desktop icons": the desktop's own trash picture, as the
        // tab's and the sidebar's row wear; TimFolders' glyph stands in while it loads, and
        // whenever the setting is off. Drawn at twice the icon's size, so it stays sharp on
        // a scaled display.
        let mut title_icon: AnyElement = Icon::new(L::Trash).size(px(36.)).text_color(p.text_secondary).into_any_element();
        if cx.global::<crate::settings::Settings>().desktop_icons {
            if let Some(im) = self.images.update(cx, |c, cx| c.theme_icon(&["user-trash", "user-trash-full"], crate::image_cache::ICON_PX * 2, cx)) {
                title_icon = img(im).size(px(36.)).flex_shrink_0().into_any_element();
            }
        }
        let top = h_flex()
            .px_4()
            .py_3()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(p.divider)
            .child(title_icon)
            .child(
                v_flex()
                    .flex_1()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(t!("Trash")))
                    .child(div().text_xs().text_color(p.text_secondary).child(format!(
                        "{} · {}",
                        crate::i18n::items(self.items.len()),
                        format::size(total)
                    ))),
            )
            .child(
                button("rb-restore", L::Undo2, t!("Restore"), has_sel && !self.busy, &p)
                    .on_click(cx.listener(|this, _, _, cx| this.restore_selected(cx))),
            )
            .child(
                button("rb-empty", L::Trash, t!("Empty Trash"), !self.items.is_empty() && !self.busy, &p)
                    .on_click(cx.listener(|this, _, _, cx| this.empty_bin(cx))),
            );

        // the columns' header — the details view's own component: click sorts, the edge
        // resizes, a double click fits, right-click fits all
        let cw = self.col_widths(cx);
        let spec = Spec {
            name: Cell { id: "rb-h-name", label: t!("Name"), sortable: true, place: (self.sort.0 == SortCol::Name).then(|| (0, self.sort.1)), width: cw[3], right: false, resize: true, reorderable: false, ix: 3 },
            // every column stands at its saved width: they keep to the left and the leftover
            // space stays empty on the right — the details view's arrangement
            name_flex: false,
            cells: vec![
                Cell { id: "rb-h-loc", label: t!("Original location"), sortable: true, place: (self.sort.0 == SortCol::Location).then(|| (0, self.sort.1)), width: cw[0], right: false, resize: true, reorderable: false, ix: 0 },
                Cell { id: "rb-h-deleted", label: t!("Date deleted"), sortable: true, place: (self.sort.0 == SortCol::Deleted).then(|| (0, self.sort.1)), width: cw[1], right: false, resize: true, reorderable: false, ix: 1 },
                Cell { id: "rb-h-size", label: t!("Size"), sortable: true, place: (self.sort.0 == SortCol::Size).then(|| (0, self.sort.1)), width: cw[2], right: true, resize: true, reorderable: false, ix: 2 },
            ],
            // the columns after Name, scrolled sideways as the rows are (Name stands still)
            h_off: self.h_off,
            // the Trash sorts by a single column: no numbered marks
            multi: false,
            menu: true,
        };
        let header = match self.header.clone() {
            Some(h) => {
                h.update(cx, |h, cx| h.set_spec(spec, cx));
                h
            }
            None => {
                let h = cx.new(|_| ColumnHeader::new(spec));
                cx.subscribe_in(&h, window, Self::header_event).detach();
                self.header = Some(h.clone());
                h
            }
        };

        let body: AnyElement = if self.loading && self.items.is_empty() {
            div().p_6().text_sm().text_color(p.text_secondary).child(t!("Loading…")).into_any_element()
        } else if self.items.is_empty() {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Icon::new(L::Trash).size(px(40.)).text_color(p.text_tertiary))
                .child(div().text_color(p.text_secondary).child(t!("The Trash is empty")))
                .into_any_element()
        } else {
            // the list in a relative box, the scrollbar painted over its right edge — the
            // folder view's arrangement, shown as Settings → "Show scrollbar" asks
            let bars = cx.global::<crate::settings::Settings>().show_scrollbar;
            let n = self.items.len();
            v_flex()
                .flex_1()
                .min_h_0()
                .relative()
                .child(
                    uniform_list(
                        "recycle-rows",
                        n,
                        cx.processor(move |this, range: std::ops::Range<usize>, window, cx| {
                            let p = Palette::for_window(window);
                            let cw = this.col_widths(cx);
                            let h_off = this.h_off;
                            range
                                .map(|vi| {
                                    // the row's place in the header's sort order
                                    let i = this.order[vi];
                                    let it = &this.items[i];
                                    let sel = this.selected.contains(&i);
                                    // the item's own picture, as the file list draws it: the trash
                                    // copy on disk answers for its type, like any listed file
                                    let ppath = Path::new(&it.parsing_path);
                                    let entry = Entry::new(
                                        ppath.file_name().and_then(|n| n.to_str()).unwrap_or(&it.name),
                                        if it.is_dir { EntryKind::Dir } else { EntryKind::File },
                                        it.size,
                                        it.deleted_ms,
                                        0,
                                        0,
                                    );
                                    let icon = ppath.parent().and_then(|d| this.images.update(cx, |c, cx| c.icon(d, &entry, cx)));
                                    let cat = crate::icons::category(&entry);
                                    let visual: AnyElement = match icon {
                                        Some(im) => img(im).size(px(16.)).flex_shrink_0().into_any_element(),
                                        None => Icon::new(crate::icons::icon_for(cat))
                                            .size(px(16.))
                                            .text_color(theme::kind_color(cat, p.dark))
                                            .into_any_element(),
                                    };
                                    h_flex()
                                        .id(("rb", i))
                                        .w_full()
                                        .h(theme::ROW_H)
                                        // the details view's row shape: no gaps, the cells pad
                                        // themselves, so the header's cells line up with these
                                        .px(px(4.))
                                        .items_center()
                                        .rounded(theme::RADIUS_SM)
                                        .text_sm()
                                        .when(sel, |d| d.bg(p.selection))
                                        .when(!sel, |d| d.hover(|s| s.bg(p.hover)))
                                        .child(
                                            // the saved Name width, like the header's: the icon and
                                            // the name stand inside it, and the row's columns
                                            // keep to the left, the leftover space staying
                                            // empty on the right
                                            h_flex()
                                                .w(px(cw[3]))
                                                .flex_shrink_0()
                                                .px_2()
                                                .items_center()
                                                .overflow_hidden()
                                                .child(visual)
                                                .child(div().min_w_0().flex_shrink(1.).overflow_hidden().text_overflow(crate::theme::ellipsis()).whitespace_nowrap().child(it.name.clone())),
                                        )
                                        // the columns after Name, clipped to what the pane shows
                                        // beside Name and scrolled sideways with the header
                                        .child(div().h_full().flex().items_center().flex_shrink(1.).min_w_0().overflow_hidden().child(h_flex().h_full().items_center().flex_shrink_0().relative().left(px(-h_off)).children(vec![
                                            div()
                                                .w(px(cw[0]))
                                                .flex_shrink_0()
                                                .px_2()
                                                .overflow_hidden()
                                                .text_overflow(crate::theme::ellipsis())
                                                .whitespace_nowrap()
                                                .text_color(p.text_secondary)
                                                .child(it.original_location.clone())
                                                .into_any_element(),
                                            div().w(px(cw[1])).flex_shrink_0().px_2().text_color(p.text_secondary).child(format::datetime(it.deleted_ms)).into_any_element(),
                                            div()
                                                .w(px(cw[2]))
                                                .flex_shrink_0()
                                                .px_2()
                                                .flex()
                                                .justify_end()
                                                .whitespace_nowrap()
                                                .overflow_hidden()
                                                .text_color(p.text_secondary)
                                                .child(format::size(it.size))
                                                .into_any_element(),
                                        ])))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                                if ev.modifiers.control {
                                                    if !this.selected.remove(&i) {
                                                        this.selected.insert(i);
                                                    }
                                                } else {
                                                    this.selected.clear();
                                                    this.selected.insert(i);
                                                }
                                                cx.notify();
                                            }),
                                        )
                                        .into_any_element()
                                })
                                .collect::<Vec<_>>()
                        }),
                    )
                    .track_scroll(&self.scroll)
                    .flex_1()
                    .p_1p5(),
                )
                .when(bars, |d| d.child(Scrollbar::vertical(&self.scroll).id("recycle-scrollbar").mode(crate::settings::vertical_scrollbar_mode(cx))))
                .into_any_element()
        };
        let this = cx.entity();
        let width_probe = canvas(
            move |bounds, window, cx| {
                let changed = this.update(cx, |v, cx| {
                    let changed = v.content_width != bounds.size.width;
                    if changed {
                        v.content_width = bounds.size.width;
                        cx.notify();
                    }
                    changed
                });
                // Width-dependent layout (the sideways room) was built with the old width: redraw.
                if changed {
                    window.request_animation_frame();
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let sideways = (!self.items.is_empty()).then(|| self.sideways_bar(&p, cx)).flatten();
        // Over the view, wheel events: Shift and the wheel, or a sideways wheel (a touchpad)
        // scroll the columns after Name sideways, when there's somewhere to go
        let me = cx.entity().downgrade();
        let wheel = canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let side = me.clone();
                window.on_mouse_event(move |ev: &ScrollEvent, phase, _, cx| {
                    if phase != DispatchPhase::Capture || ev.modifiers.control || !bounds.contains(&ev.position) {
                        return;
                    }
                    let (x, y) = match ev.delta {
                        ScrollDelta::Lines(p) => (p.x * 40., p.y * 40.),
                        ScrollDelta::Pixels(p) => (f32::from(p.x), f32::from(p.y)),
                    };
                    let dx = if x != 0. { x } else if ev.modifiers.shift { y } else { 0. };
                    if dx == 0. {
                        return;
                    }
                    let used = side
                        .update(cx, |v, cx| {
                            if v.sideways_most(cx) < 1. {
                                return false;
                            }
                            let to = v.h_off - dx;
                            v.scroll_sideways_to(to, cx);
                            true
                        })
                        .unwrap_or(false);
                    if used {
                        cx.stop_propagation();
                    }
                });
            },
        )
        .absolute()
        .size_full();
        v_flex()
            .size_full()
            .relative()
            .child(width_probe)
            .child(wheel)
            .child(top)
            // no column header over a loading or empty page
            .when(!self.items.is_empty(), |d| d.child(header))
            .child(body)
            // the sideways bar, painted over the list's bottom edge (last: its clicks come first)
            .children(sideways)
    }
}