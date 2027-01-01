//! Undo (Ctrl+Z) and redo (Ctrl+Y) for operations done in TimFolders. The shell's own undo
//! stack is not scriptable, so we record what each operation did and run the inverse.

use crate::t;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui_kit::*;
use parking_lot::Mutex;
use rf_linux::fileops::Transfer;

#[derive(Debug, Clone)]
pub enum UndoOp {
    Renamed { from: PathBuf, to: PathBuf },
    Created { path: PathBuf },
    /// Several items made at once ("Folders from a list").
    CreatedAll { paths: Vec<PathBuf> },
    /// Symbolic links made: (target, link).
    Linked { pairs: Vec<(PathBuf, PathBuf)> },
    /// (source, result) pairs reported by the shell.
    Transferred { kind: Transfer, pairs: Vec<(PathBuf, PathBuf)> },
    /// (original path, path inside the Recycle Bin)
    Recycled { pairs: Vec<(PathBuf, PathBuf)> },
    /// "Flatten folder" on `dir`.
    Flattened { dir: PathBuf, rec: crate::ops::Flattened },
}

/// One entry on the undo stack. Its id lets a completed Status Center card undo exactly
/// the operation it shows, even after other operations followed.
#[derive(Debug, Clone)]
struct Entry {
    id: u64,
    op: UndoOp,
}

static STACK: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
static REDO: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
static NEXT: AtomicU64 = AtomicU64::new(1);
const MAX: usize = 50;

/// Records a new user operation (a new operation drops whatever could be redone). Returns the
/// entry's id, for the card's Undo button.
pub fn push(op: UndoOp) -> u64 {
    REDO.lock().clear();
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut s = STACK.lock();
    s.push(Entry { id, op });
    if s.len() > MAX {
        s.remove(0);
    }
    id
}

/// True while the recorded entry `id` is still waiting to be undone (not already undone or
/// dropped from the history).
pub fn is_undoable(id: u64) -> bool {
    STACK.lock().iter().any(|e| e.id == id)
}

/// Moves an undone entry where Redo can pick it up. Creating an item can't be replayed (its
/// contents may have changed), everything else can.
fn remember_for_redo(entry: Entry) {
    if !matches!(entry.op, UndoOp::Created { .. } | UndoOp::CreatedAll { .. }) {
        REDO.lock().push(entry);
    }
}

/// Repaints the Status Center so completed cards update their Undo buttons when the stack changes.
fn refresh_cards(cx: &mut App) {
    let ops = cx.try_global::<crate::status_center::OpsGlobal>().map(|g| g.0.clone());
    if let Some(ops) = ops {
        ops.update(cx, |_, cx| cx.notify());
    }
}

/// Reverses the most recent operation (in the background, through the Status Center).
pub fn undo(cx: &mut App) {
    let Some(entry) = STACK.lock().pop() else { return };
    remember_for_redo(entry.clone());
    refresh_cards(cx);
    undo_op(entry.op, cx);
}

/// Reverses the operation recorded as `id` — a completed Status Center card's Undo button.
/// Other operations that came after it stay on the stack.
pub fn undo_entry(id: u64, cx: &mut App) {
    let entry = {
        let mut s = STACK.lock();
        let Some(pos) = s.iter().rposition(|e| e.id == id) else { return };
        s.remove(pos)
    };
    remember_for_redo(entry.clone());
    refresh_cards(cx);
    undo_op(entry.op, cx);
}

fn undo_op(op: UndoOp, cx: &mut App) {
    match op {
        UndoOp::Renamed { from, to } => {
            let name = from.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            crate::status_center::start(cx, format!("{} {name}", t!("Undoing rename →")), move |_| {
                rf_linux::fileops::rename(&to, &name)
            });
        }
        UndoOp::Created { path } => crate::status_center::delete_ex(cx, vec![path], false, false),
        UndoOp::CreatedAll { paths } => crate::status_center::delete_ex(cx, paths, false, false),
        UndoOp::Linked { pairs } => crate::status_center::delete_ex(cx, pairs.into_iter().map(|(_, l)| l).collect(), false, false),
        UndoOp::Transferred { kind: Transfer::Copy, pairs } => {
            crate::status_center::delete_ex(cx, pairs.into_iter().map(|(_, dst)| dst).collect(), false, false)
        }
        UndoOp::Transferred { kind: Transfer::Move, pairs } => {
            // Move everything back, grouped by original folder.
            let mut groups: std::collections::BTreeMap<PathBuf, Vec<PathBuf>> = Default::default();
            for (src, dst) in pairs {
                if let Some(parent) = src.parent() {
                    groups.entry(parent.to_path_buf()).or_default().push(dst);
                }
            }
            for (dir, items) in groups {
                crate::status_center::transfer_ex(cx, Transfer::Move, items, dir, false);
            }
        }
        UndoOp::Recycled { pairs } => {
            let n = pairs.len();
            let origins: Vec<PathBuf> = pairs.iter().map(|(orig, _)| orig.clone()).collect();
            let tip = crate::status_center::item_tip(&origins);
            crate::status_center::start_with_tip(cx, format!("{} {}", t!("Restoring from Trash:"), crate::i18n::items(n)), tip, move |_| {
                let wanted: Vec<String> = pairs.iter().map(|(_, bin)| bin.to_string_lossy().to_lowercase()).collect();
                let items: Vec<_> = rf_linux::recycle::list()?
                    .into_iter()
                    .filter(|it| wanted.contains(&it.parsing_path.to_lowercase()))
                    .collect();
                anyhow::ensure!(!items.is_empty(), t!("items were not found in the Trash"));
                rf_linux::recycle::restore(&items)?;
                Ok(true)
            }, None);
        }
        UndoOp::Flattened { dir, rec } => {
            let name = rf_core::history::display_name(&dir);
            crate::status_center::start(cx, format!("{} {name}", t!("Undoing: flatten →")), move |_| crate::ops::unflatten(&rec));
        }
    }
}

/// Repeats the last undone operation.
pub fn redo(cx: &mut App) {
    let Some(entry) = REDO.lock().pop() else { return };
    // it becomes undoable again
    STACK.lock().push(entry.clone());
    refresh_cards(cx);
    redo_op(entry.op, cx);
}

fn redo_op(op: UndoOp, cx: &mut App) {
    match op {
        UndoOp::Renamed { from, to } => {
            let name = to.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            crate::status_center::start(cx, format!("{} {name}", t!("Redoing: rename →")), move |_| {
                rf_linux::fileops::rename(&from, &name)
            });
        }
        UndoOp::Created { .. } | UndoOp::CreatedAll { .. } => {}
        UndoOp::Linked { pairs } => {
            for (target, link) in pairs {
                if let Err(e) = rf_linux::fileops::make_link(&target, &link) {
                    log::warn!("redo link {}: {e}", link.display());
                }
            }
        }
        UndoOp::Transferred { kind, pairs } => {
            let mut groups: std::collections::BTreeMap<PathBuf, Vec<PathBuf>> = Default::default();
            for (src, dst) in pairs {
                if let Some(parent) = dst.parent() {
                    groups.entry(parent.to_path_buf()).or_default().push(src);
                }
            }
            for (dir, items) in groups {
                crate::status_center::transfer_ex(cx, kind, items, dir, false);
            }
        }
        UndoOp::Recycled { pairs } => {
            crate::status_center::delete_ex(cx, pairs.into_iter().map(|(orig, _)| orig).collect(), false, false)
        }
        UndoOp::Flattened { dir, rec } => {
            let name = rf_core::history::display_name(&dir);
            crate::status_center::start(cx, format!("{} {name}", t!("Redoing: flatten →")), move |_| crate::ops::reflatten(&rec));
        }
    }
}
