//! The "Add cloud folder" window: the whole connection on one page. The account is set
//! up right here — the service, its name, the provider's own fields (drawn from rclone's
//! option schema, so FTP, SMB, SFTP, WebDAV and the cloud services all get the form they
//! need), the browser sign-in when the provider wants one — and the folder it serves is
//! chosen on the same page too: the desktop's folder picker picks the place the whole
//! account mounts (the default is `~/.cloud/<account name>` and just works), while the
//! cache and auto-mount choices wait in a folded "Options" section. The cloud folder's
//! name is the account's, made unique among the cloud folders there are.
//!
//! One "Create" click runs the whole thing: the account is created in one shot,
//! `rclone config create <name> <backend> key=value…` — every setting in a single call,
//! no conversation back; a cloud provider prints its browser sign-in link and waits for
//! it, and the link is read from the process output and shown right here. Once the
//! login came back the folder's place is made, the record lands in
//! `Settings::cloud_folders` like any other, and the folder mounts in the background —
//! visible in the sidebar, no further click. A modal window (`WindowKind::Dialog`, like
//! the cloud folder edit window): the compositor blocks the window it was opened from
//! while this one is up.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::StreamExt as _;
use gpui_kit::assets::IconName as L;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{Icon, TitleBar, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{InteractiveElement, StatefulInteractiveElement};
use gpui_kit::*;

use crate::cloud::{self, VFS};
use crate::cloud_edit::{auto_choices, capitalize, vfs_help};
use crate::settings::{self, CloudFolder, Settings};
use crate::t;
use crate::theme::{self, Palette};

// ---------------------------------------------------------------- the providers

/// The everyday providers: the ones the provider dropdown lists first, in this order.
/// The rest of rclone's follow in rclone's own order.
const CURATED: &[&str] = &["drive", "onedrive", "dropbox", "webdav", "ftp", "smb", "sftp"];

/// The dropdown's list: the everyday ones first, in the curated order; the rest of
/// rclone's follow in rclone's own order. Pure; unit-tested.
fn ordered_providers(ps: Vec<rf_linux::rclone::Provider>) -> Vec<rf_linux::rclone::Provider> {
    let mut ordered: Vec<rf_linux::rclone::Provider> =
        CURATED.iter().filter_map(|n| ps.iter().find(|p| p.name == *n).cloned()).collect();
    ordered.extend(ps.into_iter().filter(|p| !CURATED.contains(&p.name.as_str())));
    ordered
}

/// The options the form leads with: the three a person can actually provide — where the
/// account lives (Address), who signs in (Login), and the secret (Password). Everything
/// else rclone knows about goes to the expandable section ([`advanced_options`]). Pure;
/// unit-tested.
fn visible_options(options: &[rf_linux::rclone::ProviderOption]) -> Vec<&rf_linux::rclone::ProviderOption> {
    options.iter().filter(|o| !o.hidden && field_label(&o.name).is_some()).collect()
}

/// The options of the expandable "Advanced settings" section: everything rclone offers
/// that isn't hidden and isn't one of the three the form leads with — the tuning knobs
/// (port, tls, chunk sizes, …) and the credentials of the less common services (b2's
/// account and key, say). Folded away by default; a power user opens it and fills what
/// their service needs. Pure; unit-tested.
fn advanced_options(options: &[rf_linux::rclone::ProviderOption]) -> Vec<&rf_linux::rclone::ProviderOption> {
    options.iter().filter(|o| !o.hidden && field_label(&o.name).is_none()).collect()
}

/// What one field contributes to the create call. Empty text, a tick matching rclone's
/// default, and "(default)" all contribute nothing — rclone applies its own default. A
/// required field left empty is an `Err` naming it. Pure; unit-tested.
fn field_param(
    opt: &rf_linux::rclone::ProviderOption,
    text: &str,
    checked: bool,
    choice: usize,
) -> Result<Option<(String, String)>, String> {
    if !opt.choices.is_empty() {
        // "(default)" sends nothing and rclone's default stands in — a required option
        // with a default of its own needs no entry either
        if choice == 0 && opt.required && opt.default.is_empty() {
            return Err(opt.name.clone());
        }
        return Ok(choice.checked_sub(1).map(|i| (opt.name.clone(), opt.choices[i].0.clone())));
    }
    if opt.kind == "bool" {
        let v = if checked { "true" } else { "false" };
        return Ok((v != opt.default).then(|| (opt.name.clone(), v.to_string())));
    }
    let v = text.trim();
    if v.is_empty() {
        // only a required option with no default of its own truly blocks: rclone
        // couldn't fill it in, so the person has to
        if opt.required && opt.default.is_empty() {
            return Err(opt.name.clone());
        }
        return Ok(None);
    }
    Ok(Some((opt.name.clone(), v.to_string())))
}

/// Whether an option keeps Connect down: rclone must have it (and has no default of
/// its own to fall back on) and the form has nothing to send for it — an empty text
/// box, or "(default)" picked where the option is a list. A tick box never blocks:
/// it always has something to send. Pure; unit-tested.
fn opt_blocks(opt: &rf_linux::rclone::ProviderOption, choice: usize, text_empty: bool) -> bool {
    if !opt.required || !opt.default.is_empty() || opt.kind == "bool" {
        return false;
    }
    if !opt.choices.is_empty() {
        return choice == 0;
    }
    text_empty
}

/// The friendlier names a field can wear. The caller turns them into `t!()` literals, so
/// the registry knows them.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Friendly {
    Address,
    Login,
    Password,
}

/// The friendlier name a field wears, if it is one of the three a person can actually
/// provide: where the account lives (Address — rclone calls it `host` or `url`), who
/// signs in (Login), and the secret (Password). The names differ per backend — ftp and
/// smb say `user`, proton drive says `username`, iCloud says `apple_id` — so the map
/// gathers them; rclone's own description of the field still shows under it. Pure;
/// unit-tested. Everything else (port, tls, scope, chunk sizes, …) stays off the form:
/// rclone applies its own defaults.
fn field_label(name: &str) -> Option<Friendly> {
    match name {
        "host" | "url" => Some(Friendly::Address),
        "user" | "client_id" | "username" | "email" | "apple_id" => Some(Friendly::Login),
        "pass" | "client_secret" | "password" => Some(Friendly::Password),
        _ => None,
    }
}

/// The name a field wears on the page: one of the three friendly ones when it is,
/// rclone's own name for the rest. Pure; unit-tested.
fn field_name(opt: &rf_linux::rclone::ProviderOption) -> SharedString {
    match field_label(&opt.name) {
        Some(Friendly::Address) => t!("Address").into(),
        Some(Friendly::Login) => t!("Login").into(),
        Some(Friendly::Password) => t!("Password").into(),
        None => opt.name.clone().into(),
    }
}

/// Whether a provider's form carries credential fields the browser sign-in can replace:
/// the cloud services (Drive, OneDrive, Dropbox…) all have built-in OAuth credentials —
/// left empty, `config create` goes straight to the browser. Pure; unit-tested.
fn browser_login(options: &[rf_linux::rclone::ProviderOption]) -> bool {
    options.iter().any(|o| o.name == "client_id" || o.name == "client_secret")
}

/// The default account name a service suggests: the service's own name (what the
/// dropdown shows — "Google Drive"), with the spaces taken out — "GoogleDrive".
/// Pure; unit-tested.
fn account_base(description: &str) -> String {
    description.replace(' ', "")
}

/// `want` with 2, 3, … behind it until no taken name matches. Account names are
/// rclone's, and rclone's carry no spaces — "drive2", never "drive 2". Pure;
/// unit-tested.
fn unique_account(taken: &[String], want: &str) -> String {
    let mut name = want.to_string();
    let mut n = 2;
    while taken.iter().any(|t| t == &name) {
        name = format!("{want}{n}");
        n += 1;
    }
    name
}

/// How many text boxes the pools hand out: the form leads with at most three (Address,
/// Login, Password), so this is generous headroom — the advanced section's boxes are
/// made on demand instead (see `ensure_advanced_inputs`).
const POOL: usize = 18;

/// One field of the selected provider's form: rclone's option, and the widget state —
/// the text box (empty for the kinds that don't have one), a tick, or a pick.
struct Field {
    opt: rf_linux::rclone::ProviderOption,
    /// The text box — from a pool for the form's lead fields, made on demand for the
    /// advanced section's; `None` for tick and pick fields, and for advanced fields
    /// whose section hasn't been opened yet.
    input: Option<Entity<InputState>>,
    /// A tick box's state ("bool" options), started from rclone's default.
    checked: bool,
    /// A pick-list's selection: 0 is "(default)", 1+ index into the option's choices.
    choice: usize,
}

/// The official logo of a provider timfolders has one baked in for — the services the sidebar
/// and the cloud settings already wear — or `None` for the rest.
fn brand_logo(name: &str, cx: &mut App) -> Option<std::sync::Arc<RenderImage>> {
    let brand = match name {
        "drive" => Some("google-drive"),
        "onedrive" => Some("onedrive"),
        "dropbox" => Some("dropbox"),
        "icloud" => Some("icloud"),
        _ => None,
    }?;
    crate::places::cloud_logo_image(brand, 32, cx)
}

/// A fitting glyph for a provider without a baked-in logo: the protocol's own picture when
/// there is one, a cloud for everything else.
fn provider_glyph(name: &str) -> L {
    match name {
        "ftp" | "local" => L::HardDrive,
        "sftp" => L::Terminal,
        "webdav" | "http" | "sitemap" => L::Globe,
        "smb" => L::Network,
        "s3" | "b2" | "azureblob" | "googlecloudstorage" | "wasabi" | "swift" => L::Database,
        "imap" | "smtp" | "pop3" => L::Mail,
        "crypt" => L::LockKeyhole,
        "union" => L::Merge,
        "tar" => L::Archive,
        _ => L::Cloud,
    }
}

// ---------------------------------------------------------------- the window

/// Starts "Add cloud folder": one window, one page — the account is set up on it, and
/// the folder it will serve is chosen on it.
pub fn open(window: &mut Window, cx: &mut App) {
    if cloud::status(cx).bin.is_none() {
        cloud::edit(cx, |s| s.error = Some(t!("rclone isn't installed — install it on the Cloud Folders page").to_string()));
        cx.refresh_windows();
        return;
    }
    let display = window.display(cx).map(|d| d.id());
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(display, size(px(560.), px(680.)), cx))),
        display_id: display,
        window_background: cx.global::<Settings>().backdrop.appearance(),
        app_id: crate::sys::app_id("timfolders"),
        // a modal window, like the cloud folder edit window: the OS blocks the window it
        // was launched from while this one is up, and lifts the block when it closes
        kind: WindowKind::Dialog,
        // the layout is made for one size; letting it resize only made it worse
        is_resizable: false,
        ..TitleBar::window_options()
    };
    if let Err(e) = gpui_kit::open_window(options, cx, move |window, cx| cx.new(|cx| AddView::new(window, cx))) {
        log::error!("cloud add window: {e:#}");
    }
}

/// Where the connection stands on the one page: the form, the one-shot setup running,
/// or the folder.
#[derive(Clone, PartialEq)]
enum Stage {
    /// Reading rclone's providers and the names it already has.
    Loading,
    /// Something went wrong that ends the flow (the message is shown; Close ends it).
    Failed(String),
    /// The account form: the service, the name, the provider's fields, the folder and
    /// the options — Create sets the account up, mounts it and saves it in one go.
    Form,
    /// The one-shot setup: rclone creates the account, the browser sign-in comes back and
    /// the account is checked. While it runs the form stands still and Create waits.
    Connecting,
    /// The account is set up and checked (the sign-in came back): the form is done, the
    /// credential fields stand down, and Create — now lit — links the account to the
    /// folder: the place is made, the record saved, the folder mounted.
    Ready,
}

/// What the one-shot setup ends with, from the worker to the window.
enum ConnectEvent {
    /// The provider's browser sign-in link, while it waits for it.
    Url(String),
    /// The account is created (the sign-in came back); the check runs now — on Drive
    /// that takes half a minute, and the page must say so instead of keeping the
    /// sign-in link on screen as if nothing had happened.
    Probing,
    /// The account checks out. The window links it to the folder from here: the
    /// folder's place is made, the record lands in the settings, the folder mounts.
    Done,
    Err(String),
}

pub struct AddView {
    stage: Stage,
    /// The account being set up: its name, the cleanup key — a setup that doesn't finish
    /// deletes it on the way out.
    account: Option<String>,
    /// True once the account is set up and checked: it stays put, and the window's
    /// job is done (Close is the footer's only button).
    connected: bool,
    /// Whether the running setup finishes the job itself once the account checks out
    /// (a service without a browser sign-in — Create runs the whole flow in one click),
    /// or stops at [`Stage::Ready`] and waits for Create to link the folder (a browser
    /// service: the sign-in link ran the setup, Create finishes).
    auto_finish: bool,
    /// The rclone binary the setup ran with, kept so the account can be taken back if
    /// the window goes down at [`Stage::Ready`] with the folder never linked.
    rclone_bin: Option<PathBuf>,
    /// The providers of the new account (the everyday ones first), their logos, the pick.
    providers: Vec<rf_linux::rclone::Provider>,
    logos: Vec<Option<std::sync::Arc<RenderImage>>>,
    provider_ix: usize,
    /// Names rclone already has an account with (the new account's name check).
    taken_names: Vec<String>,
    /// The selected provider's form fields, laid out from rclone's option schema.
    fields: Vec<Field>,
    /// The rest of rclone's schema — the expandable section at the end of the form.
    /// Their text boxes are made when the section first opens.
    advanced: Vec<Field>,
    /// Whether that section is unfolded.
    advanced_open: bool,
    /// Whether the cloud folder's options (cache, auto mount) are unfolded.
    options_open: bool,
    /// The text boxes the fields draw from, created up front (building one needs a
    /// window, which the loader's completion doesn't have): plain and masked pools.
    plain_pool: Vec<Entity<InputState>>,
    masked_pool: Vec<Entity<InputState>>,
    /// The running setup's cancel flag: set by Cancel (or the window going away) — the
    /// worker kills rclone, and the half-written account goes with it.
    cancel: Option<std::sync::Arc<AtomicBool>>,
    /// The provider's browser sign-in link, while one is pending.
    sign_in: Option<String>,
    /// True once the sign-in came back: the page wears a green tick "Authorized"
    /// where the link was.
    authorized: bool,
    /// The sign-in (or the setup) failed: the page wears the red "Auth failed"
    /// and a fresh link to try again.
    auth_err: Option<String>,
    // text boxes
    name_input: Entity<InputState>,
    // the cloud folder's settings
    /// The mount point: `None` until the picker chose one (then the default's turn —
    /// `~/.cloud/<cloud folder name>`).
    mount_point: Option<PathBuf>,
    /// The chosen `--vfs-cache-mode` (an index into [`VFS`]); minimal by default.
    vfs: usize,
    /// 0 = off, 1 = when timfolders starts, 2 = at system start (a systemd user service).
    auto: usize,
    // chrome
    error: Option<String>,
    focus: FocusHandle,
    scroll: ScrollHandle,
    win: AnyWindowHandle,
    /// The window's backdrop follows the setting while the window is open.
    applied_backdrop: Option<crate::settings::BackdropPref>,
    /// The window icon has been handed to the window manager (once; it never changes).
    icon_applied: bool,
}
impl AddView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name_input = cx.new(|cx| InputState::new(window, cx));

        // the fields' text boxes, built up front: the loader's completion has no window
        // to hand `InputState::new`, so the pools wait here for the form to claim them
        let plain_pool: Vec<Entity<InputState>> = (0..POOL).map(|_| cx.new(|cx| InputState::new(window, cx))).collect();
        let masked_pool: Vec<Entity<InputState>> = (0..POOL).map(|_| cx.new(|cx| InputState::new(window, cx).masked(true))).collect();
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let mut this = Self {
            stage: Stage::Loading,
            account: None,
            connected: false,
            auto_finish: false,
            rclone_bin: None,
            providers: Vec::new(),
            logos: Vec::new(),
            provider_ix: 0,
            taken_names: Vec::new(),
            fields: Vec::new(),
            advanced: Vec::new(),
            advanced_open: false,
            options_open: false,
            plain_pool,
            masked_pool,
            cancel: None,
            sign_in: None,
            authorized: false,
            auth_err: None,
            name_input,
            mount_point: None,
            // the cache mode that just works for most folders: minimal
            vfs: VFS.iter().position(|v| *v == "minimal").unwrap_or(VFS.len() - 1),
            auto: 0,
            error: None,
            focus,
            scroll: ScrollHandle::new(),
            win: window.window_handle(),
            applied_backdrop: None,
            icon_applied: false,
        };
        // the name box, watched as it is typed: spaces come out as they go in, and
        // the page redraws so a taken name wears red and Connect stands down
        cx.observe(&this.name_input, |this: &mut Self, _, cx| {
            let v = this.name_input.read(cx).value().to_string();
            let stripped: String = v.chars().filter(|c| !c.is_whitespace()).collect();
            if stripped != v {
                let (win, inp) = (this.win.clone(), this.name_input.clone());
                let _ = win.update(cx, |_, window, cx| {
                    inp.update(cx, |s, cx| {
                        s.set_value(stripped, window, cx);
                    });
                });
            }
            cx.notify();
        })
        .detach();
        // every box the form borrows from, watched as it is typed: the page redraws,
        // so Connect stands or falls with what's in the required fields, live
        for e in this.plain_pool.iter().chain(this.masked_pool.iter()) {
            cx.observe(e, |_, _, cx| {
                cx.notify();
            })
            .detach();
        }
        this.load(cx);
        this
    }

    // ------------------------------------------------------------- the form

    /// Reads rclone's providers and the names it already has, for the form.
    fn load(&mut self, cx: &mut Context<Self>) {
        let Some(bin) = cloud::status(cx).bin.clone() else {
            self.stage = Stage::Failed(t!("rclone isn't installed — install it on the Cloud Folders page").to_string());
            return;
        };
        let names = {
            let bin = bin.clone();
            cx.background_spawn(async move {
                rf_linux::rclone::remotes(&bin).map(|rs| rs.into_iter().map(|r| r.name).collect::<Vec<_>>()).unwrap_or_default()
            })
        };
        let provs = {
            let bin = bin.clone();
            cx.background_spawn(async move { rf_linux::rclone::providers_cli(&bin).map(|r| rf_linux::rclone::provider_list(&r)) })
        };
        cx.spawn(async move |this, cx| {
            let taken = names.await;
            let outcome = provs.await;
            let _ = this.update(cx, |this, cx| {
                let ps = match outcome {
                    Ok(ok) => ok,
                    Err(e) => {
                        this.stage = Stage::Failed(format!("{}: {e:#}", t!("Couldn't read rclone's providers")));
                        cx.notify();
                        return;
                    }
                };
                this.taken_names = taken;
                this.providers = ordered_providers(ps);
                // the official logos, rendered once here: the dropdown asks for its
                // options with a shared borrow of the app, and the rasterizer wants a
                // mutable one
                this.logos = this.providers.iter().map(|p| brand_logo(&p.name, cx)).collect();
                if this.providers.is_empty() {
                    this.stage = Stage::Failed(t!("rclone lists no providers.").to_string());
                    cx.notify();
                    return;
                }
                this.provider_ix = 0;
                // the name defaults to the service's own name, made unique among rclone's
                let dft = unique_account(&this.taken_names, &account_base(&this.providers[0].description));
                let (win, inp) = (this.win.clone(), this.name_input.clone());
                let _ = win.update(cx, |_, window, cx| {
                    inp.update(cx, |s, cx| {
                        s.set_value(dft, window, cx);
                    });
                });
                this.build_fields(None, cx);
                this.stage = Stage::Form;
                cx.notify();
            });
        })
        .detach();
    }

    /// Lays out the selected provider's schema in two halves: the three the form leads
    /// with (Address, Login, Password — their text boxes claimed from the matching pools
    /// and reset, empty, with rclone's default or "required" as the placeholder), and
    /// the rest in the folded "Advanced settings" section, its boxes made when the
    /// section first opens. `window` when there is one (the provider dropdown's pick
    /// has it); the loader's completion resets through the window handle instead.
    fn build_fields(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.fields.clear();
        self.advanced.clear();
        // a new schema means a new section: it starts folded again
        self.advanced_open = false;
        let mut plain = 0usize;
        let mut masked = 0usize;
        let Some(p) = self.providers.get(self.provider_ix).cloned() else { return };
        let mut resets: Vec<(Entity<InputState>, SharedString)> = Vec::new();
        for opt in visible_options(&p.options) {
            let secret = rf_linux::rclone::looks_secret(&opt.name, opt.is_password);
            let pick = !opt.choices.is_empty();
            let input = if pick || opt.kind == "bool" {
                None
            } else if secret {
                let e = self.masked_pool.get(masked).cloned();
                masked += 1;
                e
            } else {
                let e = self.plain_pool.get(plain).cloned();
                plain += 1;
                e
            };
            let choice = if pick { opt.choices.iter().position(|(v, _)| *v == opt.default).map(|i| i + 1).unwrap_or(0) } else { 0 };
            self.fields.push(Field {
                opt: opt.clone(),
                input,
                checked: opt.kind == "bool" && opt.default == "true",
                choice,
            });
            if let Some(inp) = self.fields.last().map(|f| f.input.clone()).flatten() {
                let placeholder = if !opt.default.is_empty() {
                    opt.default.clone()
                } else if opt.required {
                    t!("required").to_string()
                } else {
                    String::new()
                };
                resets.push((inp, placeholder.into()));
            }
        }
        // the rest of rclone's schema: the expandable section, no boxes yet
        for opt in advanced_options(&p.options) {
            let pick = !opt.choices.is_empty();
            let choice = if pick { opt.choices.iter().position(|(v, _)| *v == opt.default).map(|i| i + 1).unwrap_or(0) } else { 0 };
            self.advanced.push(Field {
                opt: opt.clone(),
                input: None,
                checked: opt.kind == "bool" && opt.default == "true",
                choice,
            });
        }
        // a required field hiding in the advanced section: the section unfolds by
        // itself, so the box that must be filled is on the page and Connect isn't
        // left greyed out with nothing to show for it
        if self.advanced.iter().any(|f| f.opt.required && f.opt.default.is_empty() && f.opt.kind != "bool") {
            self.advanced_open = true;
        }
        // the claimed boxes start empty: what isn't typed stays at rclone's default
        if let Some(window) = window {
            for (inp, ph) in resets {
                inp.update(cx, |s, cx| {
                    s.set_value(String::new(), window, cx);
                    s.set_placeholder(ph, window, cx);
                });
            }
        } else {
            let win = self.win.clone();
            let _ = win.update(cx, |_, window, cx| {
                for (inp, ph) in resets {
                    let _ = inp.update(cx, |s, cx| {
                        s.set_value(String::new(), window, cx);
                        s.set_placeholder(ph, window, cx);
                    });
                }
            });
        }
    }

    /// Makes the advanced section's text boxes, the first time the section opens:
    /// making one needs a window, and the schema is read where there isn't one. Each
    /// box starts empty, wearing rclone's default (or "required") as its placeholder —
    /// what isn't typed stays at rclone's default, like the lead fields.
    fn ensure_advanced_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let missing: Vec<usize> = (0..self.advanced.len())
            .filter(|i| {
                let f = &self.advanced[*i];
                f.input.is_none() && f.opt.kind != "bool" && f.opt.choices.is_empty()
            })
            .collect();
        for i in missing {
            let Some(f) = self.advanced.get_mut(i) else { continue };
            let secret = rf_linux::rclone::looks_secret(&f.opt.name, f.opt.is_password);
            let ph: SharedString = if !f.opt.default.is_empty() {
                f.opt.default.clone().into()
            } else if f.opt.required {
                t!("required").into()
            } else {
                String::new().into()
            };
            let e = cx.new(|cx| InputState::new(window, cx).masked(secret));
            // watched as it is typed, like the pool's: Connect follows what's in it, live
            cx.observe(&e, |_, _, cx| {
                cx.notify();
            })
            .detach();
            let _ = e.update(cx, |s, cx| {
                s.set_placeholder(ph, window, cx);
            });
            f.input = Some(e);
        }
    }

    // ------------------------------------------------------------- the setup

    /// The first required field the form is missing: rclone must have it, has no
    /// default of its own, and the form has nothing to send. Connect stands down
    /// until it's filled — the lead fields and the advanced section's alike.
    fn required_missing(&self, cx: &mut Context<Self>) -> Option<SharedString> {
        for f in self.fields.iter().chain(self.advanced.iter()) {
            let text_empty = match &f.input {
                Some(e) => e.read(cx).value().trim().is_empty(),
                None => true,
            };
            if opt_blocks(&f.opt, f.choice, text_empty) {
                return Some(field_name(&f.opt));
            }
        }
        None
    }

    /// "Create": the footer's action (and Enter's). What it does depends on where the flow
    /// stands — a browser service's sign-in link ran the setup and the account is checked
    /// out ([`Stage::Ready`]), so Create links the folder now; a service without a browser
    /// sign-in has nothing to sign into first, so Create runs the whole flow in this one
    /// click.
    fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.stage == Stage::Ready {
            if self.finish(cx) {
                window.remove_window();
            } else {
                // the folder's place wouldn't make: the page wears the reason, Close ends it
                cx.notify();
            }
            return;
        }
        // only from the form, and a browser service signs in through its link first —
        // Create has nothing to run until the account is checked out
        let browser = self.providers.get(self.provider_ix).map(|pr| browser_login(&pr.options)).unwrap_or(false);
        if self.stage == Stage::Form && !browser {
            self.start_setup(window, cx, true);
        }
    }

    /// "Click here to login with {service}": the browser service's sign-in, run first. It
    /// sets the account up and checks it out; when the sign-in comes back the page wears
    /// the green tick and Create lights up to finish the job.
    fn login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.stage == Stage::Form {
            self.start_setup(window, cx, false);
        }
    }

    /// The setup itself: the form validated, then the one-shot `rclone config create` and
    /// the account's check in the background. `auto_finish` says what a checked-out account
    /// leads to — the job done in this same run (a service without a browser sign-in), or
    /// [`Stage::Ready`] waiting for Create (a browser service).
    fn start_setup(&mut self, window: &mut Window, cx: &mut Context<Self>, auto_finish: bool) {
        // the name box's Enter reaches the window handler too (gpui propagates it), so
        // this runs twice per press — the second time the account is already set and
        // the setup must not start again
        if self.stage != Stage::Form || self.account.is_some() {
            return;
        }
        self.auto_finish = auto_finish;
        let Some(p) = self.providers.get(self.provider_ix).cloned() else { return };
        let n = self.name_input.read(cx).value().trim().to_string();
        if n.is_empty() {
            self.error = Some(t!("Enter a name").to_string());
            cx.notify();
            return;
        }
        if !n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            self.error = Some(t!("Letters, numbers, dashes and underscores only").to_string());
            cx.notify();
            return;
        }
        if self.taken_names.iter().any(|t| t == &n) {
            self.error = Some(t!("rclone already has an account with that name").to_string());
            cx.notify();
            return;
        }
        // the form's fields and the advanced section's, into the one call — whatever
        // was typed goes in; what wasn't stays at rclone's default
        let mut params: Vec<(String, String)> = Vec::new();
        let mut missing: Option<String> = None;
        for f in self.fields.iter().chain(self.advanced.iter()) {
            let text = f.input.as_ref().map(|i| i.read(cx).value().to_string()).unwrap_or_default();
            match field_param(&f.opt, &text, f.checked, f.choice) {
                Ok(Some(kv)) => params.push(kv),
                Ok(None) => {}
                Err(name) => {
                    missing = Some(name);
                    break;
                }
            }
        }
        if let Some(name) = missing {
            // the field may sit in the folded section: open it, so the error has
            // somewhere to be seen
            if self.advanced.iter().any(|a| a.opt.name == name) {
                self.advanced_open = true;
                self.ensure_advanced_inputs(window, cx);
            }
            // the error names the field the way the form shows it: "Enter Address",
            // not "Enter host"
            let shown = match field_label(&name) {
                Some(Friendly::Address) => t!("Address"),
                Some(Friendly::Login) => t!("Login"),
                Some(Friendly::Password) => t!("Password"),
                None => name.as_str(),
            };
            self.error = Some(t!("Enter {name}", name = shown));
            cx.notify();
            return;
        }
        // the place the folder will mount — the picker's pick, or the default under
        // ~/.cloud — mustn't be another cloud folder's already
        let (_, point) = self.folder_plan(cx);
        if cloud::mount_point_taken(cx, &point, "") {
            self.error = Some(t!("Another cloud folder mounts there already").to_string());
            cx.notify();
            return;
        }
        let Some(bin) = cloud::status(cx).bin.clone() else { return };
        self.rclone_bin = Some(bin.clone());
        self.account = Some(n.clone());
        self.error = None;
        self.sign_in = None;
        self.authorized = false;
        self.auth_err = None;
        self.stage = Stage::Connecting;
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());
        cx.notify();

        let (tx, mut rx) = futures::channel::mpsc::unbounded::<ConnectEvent>();
        // rclone's log, watched for the sign-in link while the provider waits for the
        // browser: the link only ever appears in what rclone prints
        {
            let stop = cancel.clone();
            let poll_tx = tx.clone();
            let _ = std::thread::Builder::new()
                .name("rclone-auth-poll".into())
                .spawn(move || {
                    let mut last = String::new();
                    loop {
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        if let Some(u) = rf_linux::rclone::auth_url_now() {
                            if u != last {
                                if poll_tx.unbounded_send(ConnectEvent::Url(u.clone())).is_err() {
                                    return;
                                }
                                last = u;
                            }
                        }
                        std::thread::sleep(Duration::from_millis(500));
                    }
                });
        }
        // the one-shot setup: create the account, then check it — both with the log
        // streamed, so the sign-in link shows up while rclone waits for it
        cx.background_spawn(async move {
            let outcome: anyhow::Result<()> = async {
                let mut args = vec!["config".to_string(), "create".to_string(), n.clone(), p.name.clone()];
                args.extend(params.iter().map(|(k, v)| format!("{k}={v}")));
                let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
                // a cloud provider waits here for the browser sign-in: ten minutes is
                // room to finish it (or walk away)
                let out = rf_linux::rclone::run_logged(&bin, &refs, &cancel, Duration::from_secs(600))?;
                if !out.ok {
                    let msg = if out.tail.trim().is_empty() { "rclone wouldn't create the account".to_string() } else { out.tail };
                    anyhow::bail!("{msg}");
                }
                // the sign-in came back: the page drops the link and says it's checking
                let _ = tx.unbounded_send(ConnectEvent::Probing);
                // the account exists: list its root once. A wrong password shows up
                // here; so does a sign-in that never finished
                let remote = format!("{n}:");
                let out = rf_linux::rclone::run_logged(
                    &bin,
                    &["lsf", "--dirs-only", "--max-depth", "1", "--", &remote],
                    &cancel,
                    Duration::from_secs(300),
                )?;
                if !out.ok {
                    let msg = if out.tail.trim().is_empty() { "the account doesn't connect".to_string() } else { out.tail };
                    anyhow::bail!("{msg}");
                }
                Ok(())
            }
            .await;
            // a setup that didn't finish leaves no account behind: rclone's create
            // saves as it goes, so the half-written one is deleted here
            if outcome.is_err() {
                let _ = rf_linux::rclone::config_delete(&bin, &n);
            }
            match outcome {
                Ok(()) => {
                    let _ = tx.unbounded_send(ConnectEvent::Done);
                }
                Err(e) => {
                    let _ = tx.unbounded_send(ConnectEvent::Err(format!("{e:#}")));
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            while let Some(e) = rx.next().await {
                match e {
                    ConnectEvent::Url(u) => {
                        // the click that started the setup deserves its answer right
                        // away: the default browser comes up with the sign-in page —
                        // the link on the page stays as the fallback, should the
                        // browser not come up
                        let url = u.clone();
                        std::thread::spawn(move || {
                            let _ = rf_linux::shell::open(Path::new(&url));
                        });
                        let _ = this.update(cx, |this, cx| {
                            this.sign_in = Some(u);
                            cx.notify();
                        });
                    }
                    ConnectEvent::Probing => {
                        let _ = this.update(cx, |this, cx| {
                            // the sign-in came back: the green tick takes the link's
                            // place, and "checking" follows
                            this.sign_in = None;
                            this.authorized = true;
                            // the credential fields the browser sign-in replaced (Login and
                            // Password — client_id and client_secret on the cloud services)
                            // are done with: greyed out, so no edit invites itself. A service
                            // without a browser sign-in keeps its fields — they are the
                            // account's own, and its setup ends in this same run.
                            let browser = this.providers.get(this.provider_ix).map(|pr| browser_login(&pr.options)).unwrap_or(false);
                            if browser {
                                this.set_credentials_disabled(true, cx);
                            }
                            cx.notify();
                        });
                    }
                    ConnectEvent::Done => {
                        let _ = this.update(cx, |this, cx| {
                            // stop the log watcher: the account is set up, nothing waits
                            if let Some(c) = this.cancel.as_ref() {
                                c.store(true, Ordering::Relaxed);
                            }
                            this.cancel = None;
                            this.sign_in = None;
                            if this.auto_finish {
                                // a service without a browser sign-in: the whole flow runs
                                // in this one click, so the job is done now — the folder's
                                // place is made, the record saved, the folder mounted
                                if this.finish(cx) {
                                    let win = this.win.clone();
                                    let _ = win.update(cx, |_, window, _| window.remove_window());
                                }
                            } else {
                                // a browser service: the sign-in link ran the setup and the
                                // account checked out — the page keeps the green tick and
                                // Create lights up to finish the job
                                this.stage = Stage::Ready;
                            }
                            cx.notify();
                        });
                        return;
                    }
                    ConnectEvent::Err(m) => {
                        let _ = this.update(cx, |this, cx| {
                            // stopped by the user's Cancel, or a real failure
                            let stopped = this.cancel.as_ref().map(|c| c.load(Ordering::Relaxed)).unwrap_or(false);
                            if let Some(c) = this.cancel.as_ref() {
                                c.store(true, Ordering::Relaxed);
                            }
                            this.cancel = None;
                            this.sign_in = None;
                            this.authorized = false;
                            let browser = this.providers.get(this.provider_ix).map(|pr| browser_login(&pr.options)).unwrap_or(false);
                            if stopped {
                                // the user's Cancel: the form comes back clean
                                this.account = None;
                                this.stage = Stage::Form;
                                this.error = None;
                                this.set_credentials_disabled(false, cx);
                            } else if browser {
                                // the browser sign-in didn't come back: the page keeps
                                // the red "Auth failed" and a fresh link — the setup is
                                // tried again right here, the form one Cancel away
                                this.auth_err = Some(m);
                            } else {
                                // a real failure off the browser: the half-written
                                // account was deleted already, so the form comes back
                                // and whatever was wrong can be fixed
                                this.account = None;
                                this.stage = Stage::Form;
                                this.error = Some(format!("{}\n{m}", t!("Account setup failed")));
                                this.set_credentials_disabled(false, cx);
                            }
                            cx.notify();
                        });
                        return;
                    }
                }
            }
        })
        .detach();
    }

    /// The job Create finishes (and a no-browser-sign-in service's setup ends with): the
    /// folder's place is made, the record lands in the settings, the folder mounts in the
    /// background. Returns whether the window can come down — a place that wouldn't make
    /// keeps it up, wearing the reason, with Close the way out.
    fn finish(&mut self, cx: &mut Context<Self>) -> bool {
        let (name, point) = self.folder_plan(cx);
        if let Err(e) = std::fs::create_dir_all(&point) {
            // the place couldn't be made: the account stays (it checked out fine), the
            // page wears the reason, and Close ends it
            self.connected = true;
            self.error = Some(format!("{e:#}"));
            return false;
        }
        let record = CloudFolder {
            name: name.clone(),
            remote: format!("{}:", self.account.clone().unwrap_or_default()),
            mount_point: point,
            // the folder shows in the sidebar and mounts right away; the auto-mount
            // choice only says what happens at the next start
            enabled: true,
            auto_mount: self.auto == 1,
            auto_system: self.auto == 2,
            vfs_cache: VFS[self.vfs].to_string(),
            extra_args: String::new(),
        };
        settings::update(cx, |s| s.cloud_folders.push(record.clone()));
        if record.auto_system {
            // the unit mounts it at login; starting it now brings the mount up (it isn't
            // mounted yet, so there is nothing to disturb)
            cloud::apply_auto_system(&record, cloud::AutoSystem::Enable { start: true }, cx);
        } else {
            cloud::mount(&record.name, None, cx);
        }
        let added = record.name.clone();
        cloud::edit(cx, move |s| s.note = Some(t!("Added {name}.", name = added).to_string()));
        cloud::refresh(cx);
        self.connected = true;
        true
    }

    /// Greys out (or back on) the credential fields the browser sign-in replaced — Login
    /// and Password (client_id and client_secret on the cloud services). Once the sign-in
    /// is back they are done, and a live box invites an edit that would change nothing;
    /// back on the form they are live again.
    fn set_credentials_disabled(&mut self, disabled: bool, cx: &mut Context<Self>) {
        for f in self.fields.iter().chain(self.advanced.iter()) {
            let cred = matches!(field_label(&f.opt.name), Some(Friendly::Login) | Some(Friendly::Password));
            if cred {
                if let Some(inp) = f.input.clone() {
                    inp.update(cx, |s, cx| {
                        s.set_disabled(disabled, cx);
                    });
                }
            }
        }
    }

    /// Takes the account back: the window is going down with the account set up and the
    /// folder never linked (cancelled or closed at [`Stage::Ready`]), so the account
    /// rclone made goes the way a failed setup's goes — no half-connected account left
    /// behind in rclone's config.
    fn discard_account(&self) {
        if let (Some(bin), Some(n)) = (self.rclone_bin.clone(), self.account.clone()) {
            std::thread::spawn(move || {
                let _ = rf_linux::rclone::config_delete(&bin, &n);
            });
        }
    }

    /// The Cancel button (and Escape): stop a running setup — rclone is killed, the
    /// half-written account goes with it, and the form comes back. A setup that already
    /// ended in failure has nothing left to stop: Cancel brings the form back with the
    /// error still on it, so whatever was wrong can be fixed. Else leave: the window the
    /// event arrived on coming down — every other dialog in the app closes that way.
    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // the flow ended (the folder is in, or the making of its place failed): the
        // account stays, nothing is running to stop — leave
        if self.connected {
            window.remove_window();
            return;
        }
        // the account is checked out but the folder was never linked (Create not pressed
        // yet): leaving now would orphan it, so it goes the way a failed setup's goes
        if self.stage == Stage::Ready {
            self.discard_account();
        }
        if self.stage == Stage::Connecting {
            if self.auth_err.is_some() {
                self.stage = Stage::Form;
                self.account = None;
                self.error = self.auth_err.take().map(|m| format!("{}\n{m}", t!("Account setup failed")));
                // the form is editable again: the credential fields come back to life
                self.set_credentials_disabled(false, cx);
                cx.notify();
                return;
            }
            if let Some(c) = &self.cancel {
                c.store(true, Ordering::Relaxed);
            }
            return;
        }
        window.remove_window();
    }

    // ------------------------------------------------------------- the folder

    /// The cloud folder this form will create: its name — the account's, made unique
    /// among the cloud folders there are — and the place it mounts: the picker's pick,
    /// or the default under `~/.cloud`. The account is the setup's once it runs (then
    /// the plan holds still while the sign-in happens), the name box's text before.
    fn folder_plan(&self, cx: &App) -> (String, PathBuf) {
        let account = self.account.clone().unwrap_or_else(|| self.name_input.read(cx).value().trim().to_string());
        let taken: Vec<String> = cx.global::<Settings>().cloud_folders.iter().map(|f| f.name.clone()).collect();
        let name = cloud::unique_name(&taken, &account);
        let point = self.mount_point.clone().unwrap_or_else(|| cloud::default_mount_point(&name));
        (name, point)
    }

    /// "Browse…": the app's own folder picker — the folder is selected there, never
    /// typed, and the pick lands on the page right away. It opens where the mount would
    /// go by default, if that exists yet; the place is made later, when the login
    /// succeeded, so the picker needn't find it already.
    fn pick_mount_point(&mut self, cx: &mut Context<Self>) {
        let (_, want) = self.folder_plan(cx);
        let initial = nearest_existing(&want);
        let title = t!("Choose the folder to mount at").to_string();
        let rx = crate::picker::pick_folder_in_app(title, initial, cx);
        cx.spawn(async move |this, cx| {
            if let Ok(Some(dir)) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.mount_point = Some(dir);
                    this.error = None;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    // ------------------------------------------------------------- window chrome

    /// Enter outside a text box presses what the page is waiting for: the sign-in on a
    /// browser service's form (Create stands down until then), Create otherwise — and in
    /// [`Stage::Ready`] Create finishes.
    fn press_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.stage {
            Stage::Form => {
                let browser = self.providers.get(self.provider_ix).map(|pr| browser_login(&pr.options)).unwrap_or(false);
                if browser {
                    self.login(window, cx);
                } else {
                    self.create(window, cx);
                }
            }
            Stage::Ready => self.create(window, cx),
            _ => {}
        }
    }
}

impl AddView {
    // ------------------------------------------------------------- drawing

    /// The window's body: the whole connection on one page. The account comes first —
    /// the service, its name, the status of the setup — then the provider's fields,
    /// then the folder it will mount and the folded options. Sections appear as they
    /// become relevant; everything stays on the page.
    fn body(&mut self, cx: &mut Context<Self>, p: &Palette) -> AnyElement {
        let mut col = v_flex().id("cloud-add-body").flex_1().min_h_0().p_5().gap_3().overflow_y_scroll().track_scroll(&self.scroll);
        match self.stage.clone() {
            Stage::Loading => col = col.child(self.status_row(t!("Loading…"), p)),
            Stage::Failed(msg) => col = col.child(div().text_sm().text_color(p.danger).child(msg)),
            Stage::Form | Stage::Connecting | Stage::Ready => {
                // the account: which service, what to call it, and the service's own
                // fields. The form stays on the page through the whole setup — the
                // sign-in link, the green tick and the red failure all land here,
                // on this first page, under the form
                col = col
                    .child(self.label(t!("Service"), p))
                    .child(self.provider_select(cx, p))
                    .child(self.label(t!("Account name"), p));
                // a name rclone already has an account with wears red, and Connect
                // stands down until it changes; spaces come out as they are typed,
                // so the box always shows the name rclone will get
                let name_val = self.name_input.read(cx).value().trim().to_string();
                let name_taken = !name_val.is_empty() && self.taken_names.iter().any(|t| *t == name_val);
                col = col.child(self.name_box(name_taken, p));
                // one slot right under the name wears the page's next move: the
                // sign-in link while the form is open — the cloud services sign in
                // with the browser, and their credential fields below are for people
                // with their own API app, which may stay empty — and the setup's
                // status while it runs. The status lands where the eye already is,
                // and the page never jumps
                let browser = self.providers.get(self.provider_ix).map(|pr| browser_login(&pr.options)).unwrap_or(false);
                if self.stage == Stage::Form && browser {
                    // the link names the service it signs into, so it reads right however
                    // the dropdown is set — and for a service without web sign-in it stays
                    // hidden altogether
                    let service = self.providers.get(self.provider_ix).map(|pr| pr.description.to_string()).unwrap_or_default();
                    col = col.child(
                        div()
                            .id("cloud-add-login-link")
                            .cursor_pointer()
                            .text_sm()
                            .text_color(p.accent)
                            .underline()
                            .child(t!("Click here to login with {service}", service = service))
                            .on_click(cx.listener(|this: &mut Self, _, window, cx| this.login(window, cx)))
                            .into_any_element(),
                    );
                }
                if self.stage == Stage::Connecting || self.stage == Stage::Ready {
                    if let Some(err) = self.auth_err.clone() {
                        // the sign-in (or the setup) didn't come back: red "Auth failed",
                        // the reason, and a fresh link — the setup is tried again right here
                        col = col.child(
                            v_flex()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(Icon::new(L::CircleX).size(px(14.)).text_color(p.danger))
                                        .child(div().text_sm().text_color(p.danger).child(t!("Auth failed"))),
                                )
                                .child(div().text_sm().text_color(p.danger).child(err))
                                .child(self.auth_link(cx, p, true)),
                        );
                    } else if self.authorized {
                        // the sign-in came back: the green tick "Authorized" takes the
                        // link's place. While the setup runs (Connecting) the check follows,
                        // and a failure (the folder's place not making, say) wears the
                        // slot's lower line; in Ready the check is done and the tick stands
                        // alone while Create finishes the job
                        let mut slot = v_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(Icon::new(L::CircleCheck).size(px(14.)).text_color(p.success))
                                    .child(div().text_sm().text_color(p.success).child(t!("Authorized"))),
                            );
                        // while the setup runs the check is still going; a failure — the
                        // folder's place not making, say — wears the slot's lower line in
                        // either stage, Ready included
                        if self.stage == Stage::Connecting && self.error.is_none() {
                            slot = slot.child(self.status_row(t!("Checking the account…"), p));
                        }
                        if let Some(err) = self.error.clone() {
                            slot = slot.child(div().text_sm().text_color(p.danger).child(err));
                        }
                        col = col.child(slot);
                    } else {
                        match self.sign_in.clone() {
                            // before the link: rclone is starting up; once it's there,
                            // one click opens the browser
                            None => col = col.child(self.status_row(t!("Setting up the account…"), p)),
                            Some(_) => col = col.child(self.auth_link(cx, p, false)),
                        }
                    }
                }
                // a setup that didn't start says why, right here under the slot —
                // the page never jumps to show it
                if self.stage == Stage::Form {
                    if let Some(err) = self.error.clone() {
                        col = col.child(div().text_xs().text_color(p.danger).child(err));
                    }
                }
                for fi in 0..self.fields.len() {
                    col = col.child(self.field_row(fi, false, cx, p));
                }
                // the rest of rclone's schema: folded away, one click from everything
                // a power user's service needs — nothing is lost, nobody is bothered
                if !self.advanced.is_empty() {
                    col = col.child(self.advanced_header(cx, p));
                    if self.advanced_open {
                        let mut adv = v_flex().id("cloud-add-adv-list").gap_3().max_h(px(240.)).overflow_y_scroll();
                        for fi in 0..self.advanced.len() {
                            adv = adv.child(self.field_row(fi, true, cx, p));
                        }
                        col = col.child(adv);
                    }
                }
                // the folder the account will mount — right here on this page, under
                // the account: the box wears the place it will get (the picker's pick,
                // or the default under ~/.cloud following the account name), and
                // Browse… opens the desktop's folder picker. A folder that isn't there
                // yet is made after the login succeeded.
                col = col
                    .child(self.label(t!("Folder"), p))
                    .child(self.folder_row(cx, p));
                // the cloud folder's options: folded away — the defaults (minimal
                // cache, no auto mount) just work, and whoever wants them otherwise
                // opens the section
                col = col.child(self.options_header(cx, p));
                if self.options_open {
                    // the cache mode and the auto-mount choice: dropdowns, as everywhere
                    // else in the app — the pick on top, and a wrapped line under it saying
                    // what the chosen one does
                    col = col
                        .child(self.label(t!("File cache"), p))
                        .child(self.vfs_select(cx, p))
                        .child(div().text_xs().text_color(p.text_secondary).child(vfs_help(VFS[self.vfs])));
                    col = col
                        .child(self.label(t!("Auto mount"), p))
                        .child(self.auto_select(cx, p))
                        .child(div().text_xs().text_color(p.text_secondary).child(crate::i18n::t(auto_choices()[self.auto].1)));
                }
            }
        }
        col.into_any_element()
    }

    /// The folder row: a box wearing the local place the account will mount — never
    /// typed, the desktop's folder picker chooses it — with the picker's button on its
    /// right. The box wears the picker's pick, or the default under `~/.cloud` following
    /// the account name; while the setup runs the button stands down. A folder that
    /// isn't there yet is made after the login succeeded (see the `Done` handler).
    fn folder_row(&mut self, cx: &mut Context<Self>, p: &Palette) -> AnyElement {
        let account = self.account.clone().unwrap_or_else(|| self.name_input.read(cx).value().trim().to_string());
        let shown = if account.is_empty() {
            String::new()
        } else {
            let (_, point) = self.folder_plan(cx);
            point.to_string_lossy().to_string()
        };
        let live = self.stage == Stage::Form && !self.connected;
        let browse = crate::properties_view::dialog_button(p, "cloud-add-pick", Some(L::FolderOpen), t!("Browse…"), false, !live)
            .when(!live, |d| d.opacity(0.5));
        // a stood-down button hears no click: the listener goes on only while the
        // folder can still be changed
        let browse = if live {
            browse.on_click(cx.listener(|this: &mut Self, _, _, cx| this.pick_mount_point(cx))).into_any_element()
        } else {
            browse.into_any_element()
        };
        h_flex()
            .gap_2()
            .items_center()
            .child(
                // the place: shown, never typed — the picker chooses
                div()
                    .flex_1()
                    .min_w_0()
                    .h(px(34.))
                    .px_3()
                    .flex()
                    .items_center()
                    .rounded(theme::RADIUS_SM)
                    .bg(p.content_bg)
                    .border_1()
                    .border_color(p.border)
                    .text_sm()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_overflow(theme::ellipsis())
                    .child(shown),
            )
            .child(browse)
            .into_any_element()
    }

    /// The window's footer: Cancel with the page's action beside it — Create runs the
    /// whole flow (Cancel to its left). Once the folder is in (or its making failed for
    /// good), Close is the only button.
    fn footer(&mut self, cx: &mut Context<Self>, p: &Palette) -> AnyElement {
        let mut row = h_flex().px_5().py_3().gap_2().items_center().justify_end().border_t_1().border_color(p.divider);
        if matches!(self.stage, Stage::Failed(_)) || self.connected {
            row = row.child(
                crate::properties_view::dialog_button(p, "cloud-add-close", None, t!("Close"), false, false)
                    .on_click(|_, window, _| window.remove_window()),
            );
            return row.into_any_element();
        }
        row = row.child(
            crate::properties_view::dialog_button(p, "cloud-add-cancel", None, t!("Cancel"), false, false)
                .on_click(cx.listener(|this: &mut Self, _, window, cx| this.cancel(window, cx))),
        );
        if self.stage == Stage::Form || self.stage == Stage::Connecting || self.stage == Stage::Ready {
            // Create never leaves the page: it stands down — greyed, hearing no click —
            // while the name is empty or taken, a required field is missing, a browser
            // service's sign-in hasn't come back yet, and while the setup runs. In Ready
            // it is lit and finishes the job. Hiding it made the page look as if it had
            // lost its action; the button stays where the hand expects it
            let name_val = self.name_input.read(cx).value().trim().to_string();
            let name_taken = !name_val.is_empty() && self.taken_names.iter().any(|t| *t == name_val);
            let missing = self.required_missing(cx);
            let browser = self.providers.get(self.provider_ix).map(|pr| browser_login(&pr.options)).unwrap_or(false);
            let off = match self.stage {
                Stage::Ready => false,
                Stage::Connecting => true,
                _ => name_val.is_empty() || name_taken || missing.is_some() || (browser && !self.authorized),
            };
            let create = crate::properties_view::dialog_button(p, "cloud-add-create", None, t!("Create"), true, off)
                .when(off, |d| d.opacity(0.5));
            // a stood-down button hears no click: the listener goes on only while
            // Create has something to do
            row = row.child(if off {
                create.into_any_element()
            } else {
                create.on_click(cx.listener(|this: &mut Self, _, window, cx| this.create(window, cx))).into_any_element()
            });
        }
        row.into_any_element()
    }

    /// The provider dropdown: the everyday services first, each wearing its official logo
    /// when timfolders has one baked in, a fitting glyph for the everyday protocols, a cloud
    /// for the rest. The list searches itself (more than ten options get a search box).
    /// Picking a service lays out its fields on the page.
    fn provider_select(&mut self, cx: &mut Context<Self>, p: &Palette) -> AnyElement {
        let weak = cx.entity().downgrade();
        let providers = self.providers.clone();
        let logos = self.logos.clone();
        let shown: SharedString = self.providers.get(self.provider_ix).map(|pr| pr.description.clone()).unwrap_or_default().into();
        let choices = move |_app: &App| {
            let sel = weak.upgrade().map(|v| v.read(_app).provider_ix).unwrap_or(0);
            providers
                .iter()
                .enumerate()
                .map(|(ix, pr)| {
                    let weak = weak.clone();
                    let mut c = crate::select_box::Choice::new(pr.description.clone(), ix == sel, move |window: &mut Window, cx: &mut App| {
                        if let Some(v) = weak.upgrade() {
                            let _ = v.update(cx, |this, cx| {
                                this.provider_ix = ix;
                                // the account name follows the service: whatever the box
                                // wears, the new service's own name takes its place, made
                                // unique among rclone's accounts
                                if let Some(pr) = this.providers.get(ix) {
                                    let d = unique_account(&this.taken_names, &account_base(&pr.description));
                                    // the window the pick hands us is the one to use: reaching
                                    // for the handle again here would re-borrow the window mid-pick
                                    // (the pick holds it), the set would never land, and the name —
                                    // with the folder that follows it — would stay on the old service
                                    let inp = this.name_input.clone();
                                    inp.update(cx, |s, cx| {
                                        s.set_value(d, window, cx);
                                    });
                                }
                                // the new service's fields, right here on the page
                                this.build_fields(Some(window), cx);
                                cx.notify();
                            });
                        }
                    });
                    let icon = match logos.get(ix).and_then(|l| l.clone()) {
                        Some(im) => Some(crate::select_box::Pic::Logo(im)),
                        None => Some(crate::select_box::Pic::Glyph(provider_glyph(&pr.name))),
                    };
                    if let Some(ic) = icon {
                        c = c.with_icon(ic);
                    }
                    c
                })
                .collect()
        };
        crate::select_box::select_box("cloud-add-provider", p, shown, choices)
    }

    /// One field of the provider's form: rclone's name for the option as its label, and
    /// the widget the option wants — a pick-list, a tick, or a text box.
    /// One field row: its label, its widget, and rclone's own description under it.
    /// `adv` picks the list — the form's lead fields, or the advanced section's.
    fn field_row(&mut self, fi: usize, adv: bool, cx: &mut Context<Self>, p: &Palette) -> AnyElement {
        let Some(f) = (if adv { &self.advanced } else { &self.fields }).get(fi) else { return v_flex().into_any_element() };
        let opt = f.opt.clone();
        let mut col = v_flex().gap_1();
        // the friendlier name where one reads better than rclone's ("Login" over
        // "client_id"), the option's own name for the rest
        let label = field_name(&opt);
        col = col.child(self.label(label.clone(), p));
        // rclone's own help, first line — only under the advanced section's fields:
        // the lead three wear their friendly names and nothing else
        let help: SharedString = if adv {
            opt.help.lines().next().unwrap_or_default().trim().chars().take(160).collect::<String>().into()
        } else {
            String::new().into()
        };
        let help_line = || div().text_xs().text_color(p.text_secondary).child(help.clone());
        if !opt.choices.is_empty() {
            col = col.child(self.field_select(fi, adv, cx, p));
            if !help.is_empty() {
                col = col.child(help_line());
            }
        } else if opt.kind == "bool" {
            col = col.child(self.field_check(fi, adv, label, help, f.checked, p, cx));
        } else {
            if let Some(inp) = f.input.clone() {
                col = col.child(self.input_box(&inp, p));
            }
            if !help.is_empty() {
                col = col.child(help_line());
            }
        }
        col.into_any_element()
    }

    /// The head of the expandable section: the rest of rclone's schema, folded away
    /// until the power user whose service needs it opens it.
    fn advanced_header(&mut self, cx: &mut Context<Self>, p: &Palette) -> AnyElement {
        let open = self.advanced_open;
        h_flex()
            .id("cloud-add-adv-head")
            .gap_2()
            .items_center()
            .cursor_pointer()
            .text_sm()
            .text_color(p.text_secondary)
            .hover(|s| s.text_color(p.text))
            .child(Icon::new(if open { L::ChevronDown } else { L::ChevronRight }).size(px(14.)))
            .child(t!("Advanced settings"))
            .on_click(cx.listener(|this: &mut Self, _, window, cx| {
                this.advanced_open = !this.advanced_open;
                if this.advanced_open {
                    // the section's boxes are made now — making one needs a window
                    this.ensure_advanced_inputs(window, cx);
                }
                cx.notify();
            }))
            .into_any_element()
    }

    /// The head of the cloud folder's options: folded away by default — the defaults
    /// (minimal cache, no auto mount) just work, and whoever wants them otherwise opens
    /// the section.
    fn options_header(&mut self, cx: &mut Context<Self>, p: &Palette) -> AnyElement {
        let open = self.options_open;
        h_flex()
            .id("cloud-add-opts-head")
            .gap_2()
            .items_center()
            .cursor_pointer()
            .text_sm()
            .text_color(p.text_secondary)
            .hover(|s| s.text_color(p.text))
            .child(Icon::new(if open { L::ChevronDown } else { L::ChevronRight }).size(px(14.)))
            .child(t!("Options"))
            .on_click(cx.listener(|this: &mut Self, _, _, cx| {
                this.options_open = !this.options_open;
                cx.notify();
            }))
            .into_any_element()
    }

    /// A pick-list field: rclone's own choices, "(default)" first — picking it sends
    /// nothing, and rclone applies its own default.
    fn field_select(&mut self, fi: usize, adv: bool, cx: &mut Context<Self>, p: &Palette) -> AnyElement {
        let weak = cx.entity().downgrade();
        let opts: Vec<String> = (if adv { &self.advanced } else { &self.fields })
            .get(fi)
            .map(|f| f.opt.choices.iter().map(|(v, _)| v.clone()).collect())
            .unwrap_or_default();
        let cur = (if adv { &self.advanced } else { &self.fields }).get(fi).map(|f| f.choice).unwrap_or(0);
        let shown: SharedString = if cur == 0 {
            t!("(default)").into()
        } else {
            opts.get(cur - 1).cloned().unwrap_or_default().into()
        };
        let choices = move |_app: &App| {
            let cur = weak
                .upgrade()
                .map(|v| v.read(_app).advanced_pick(fi, adv))
                .unwrap_or(0);
            let mut out = Vec::new();
            {
                let weak = weak.clone();
                out.push(crate::select_box::Choice::new(t!("(default)"), cur == 0, move |_window: &mut Window, cx: &mut App| {
                    if let Some(v) = weak.upgrade() {
                        let _ = v.update(cx, |this, cx| {
                            this.set_choice(fi, adv, 0);
                            cx.notify();
                        });
                    }
                }));
            }
            for (ci, v) in opts.iter().enumerate() {
                let weak = weak.clone();
                let label = v.clone();
                out.push(crate::select_box::Choice::new(label, cur == ci + 1, move |_window: &mut Window, cx: &mut App| {
                    if let Some(w) = weak.upgrade() {
                        let _ = w.update(cx, |this, cx| {
                            this.set_choice(fi, adv, ci + 1);
                            cx.notify();
                        });
                    }
                }));
            }
            out
        };
        crate::select_box::select_box(format!("cloud-add-field-{}-{fi}", if adv { "adv" } else { "main" }), p, shown, choices)
    }

    /// A field's pick-list selection, from whichever list `adv` names.
    fn advanced_pick(&self, fi: usize, adv: bool) -> usize {
        (if adv { &self.advanced } else { &self.fields }).get(fi).map(|f| f.choice).unwrap_or(0)
    }

    /// Sets a field's pick-list selection, from whichever list `adv` names.
    fn set_choice(&mut self, fi: usize, adv: bool, choice: usize) {
        if let Some(f) = (if adv { &mut self.advanced } else { &mut self.fields }).get_mut(fi) {
            f.choice = choice;
        }
    }

    /// The File cache dropdown: rclone's `--vfs-cache-mode` values. The pick sets the mode
    /// the folder mounts with; the line under it (in [`body`]) says what the mode does.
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
                })
                .collect()
        };
        crate::select_box::select_box("cloud-add-vfs", p, shown, choices)
    }

    /// The Auto mount dropdown: off, when timfolders starts, at system start. The line under
    /// it (in [`body`]) says what the chosen one does.
    fn auto_select(&mut self, cx: &mut Context<Self>, p: &Palette) -> AnyElement {
        let weak = cx.entity().downgrade();
        let shown: SharedString = crate::i18n::t(auto_choices()[self.auto].0).into();
        let choices = move |_app: &App| {
            let cur = weak.upgrade().map(|v| v.read(_app).auto).unwrap_or(0);
            auto_choices()
                .into_iter()
                .enumerate()
                .map(|(ix, (label, _desc))| {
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
                })
                .collect()
        };
        crate::select_box::select_box("cloud-add-auto", p, shown, choices)
    }

    /// A tick field ("bool" option): the box, the option's name, and the first line of
    /// rclone's help under it.
    fn field_check(&self, fi: usize, adv: bool, label: SharedString, desc: SharedString, on: bool, p: &Palette, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_row()
            .gap_2()
            .items_center()
            .cursor_pointer()
            .child(
                div()
                    .id(format!("cloud-add-fcheck-{}-{fi}", if adv { "adv" } else { "main" }))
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
                        if let Some(f) = (if adv { &mut this.advanced } else { &mut this.fields }).get_mut(fi) {
                            f.checked = !f.checked;
                        }
                        cx.notify();
                    })),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0()
                    .child(div().text_sm().child(label))
                    .child(div().text_xs().text_color(p.text_secondary).child(desc)),
            )
    }

    /// The small label above a field.
    fn label(&self, text: impl Into<SharedString>, p: &Palette) -> Div {
        let text: SharedString = text.into();
        div().text_xs().text_color(p.text_secondary).child(text)
    }

    /// A text box, edged in the accent.
    fn input_box(&self, inp: &Entity<InputState>, p: &Palette) -> Div {
        div()
            .h(px(34.))
            .px_2()
            .flex()
            .items_center()
            .rounded(theme::RADIUS_SM)
            .bg(p.content_bg)
            .border_1()
            .border_color(p.accent)
            .child(Input::new(inp).appearance(false))
    }

    /// The account name's box: the accent edge while the name is free, red while
    /// rclone already has an account with it.
    fn name_box(&self, taken: bool, p: &Palette) -> Div {
        let mut d = div()
            .h(px(34.))
            .px_2()
            .flex()
            .items_center()
            .rounded(theme::RADIUS_SM)
            .bg(p.content_bg)
            .border_1();
        d = if taken { d.border_color(p.danger).text_color(p.danger) } else { d.border_color(p.accent) };
        d.child(Input::new(&self.name_input).appearance(false))
    }

    /// A status line with a turning circle: something is being read or done.
    fn status_row(&self, text: impl Into<SharedString>, p: &Palette) -> Div {
        let text: SharedString = text.into();
        h_flex()
            .gap_2()
            .items_center()
            .child(Icon::new(L::LoaderCircle).size(px(14.)).text_color(p.text_secondary))
            .child(div().text_sm().text_color(p.text_secondary).child(text))
    }

    /// The sign-in link: a browser-style link that opens the sign-in page. The one
    /// that follows a failure (`retry`) doesn't reopen the old URL — it starts the
    /// whole setup anew, and rclone hands out a fresh link.
    fn auth_link(&self, cx: &mut Context<Self>, p: &Palette, retry: bool) -> AnyElement {
        // the same link the form wears, naming the service it signs into
        let service = self.providers.get(self.provider_ix).map(|pr| pr.description.to_string()).unwrap_or_default();
        div()
            .id("cloud-add-auth-link")
            .cursor_pointer()
            .text_sm()
            .text_color(p.accent)
            .underline()
            .child(t!("Click here to login with {service}", service = service))
            .on_click(cx.listener(move |this: &mut Self, _, window, cx| {
                if retry {
                    // the failed attempt's account is gone — rclone's cleanup took it
                    // with the error — so the setup starts anew, from the form's way in
                    this.account = None;
                    this.stage = Stage::Form;
                    this.auth_err = None;
                    // the credential fields come back to life for the fresh try
                    this.set_credentials_disabled(false, cx);
                    this.login(window, cx);
                } else if let Some(u) = this.sign_in.clone() {
                    std::thread::spawn(move || {
                        let _ = rf_linux::shell::open(Path::new(&u));
                    });
                }
            }))
            .into_any_element()
    }
}

impl Render for AddView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::for_window(window);
        let backdrop = cx.global::<Settings>().backdrop;
        if self.applied_backdrop != Some(backdrop) {
            self.applied_backdrop = Some(backdrop);
            window.set_background_appearance(backdrop.appearance());
        }
        // the title never changes: the whole connection is on this one page
        let title = t!("Add cloud folder").to_string();
        window.set_window_title(&title);
        // the window wears a server-plus picture — "a new server is being added": the
        // Lucide glyph itself (no theme picture to borrow), handed over once
        if !self.icon_applied {
            self.icon_applied = true;
            crate::window_icon::apply(window, &[], L::ServerPlus, p.accent);
        }
        // the advanced section's boxes are made while it's open: a required field can
        // unfold it before any click had a window to make them with
        if self.advanced_open {
            self.ensure_advanced_inputs(window, cx);
        }

        let body = self.body(cx, &p);
        let footer = self.footer(cx, &p);

        v_flex()
            .size_full()
            .bg(p.window_bg)
            .text_color(p.text)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this: &mut Self, ev: &KeyDownEvent, window, cx| match ev.keystroke.key.as_str() {
                "escape" => {
                    this.cancel(window, cx);
                    cx.stop_propagation();
                }
                "enter" => this.press_enter(window, cx),
                _ => {}
            }))
            // no header of its own: the window's title bar already says what this is
            .child(body)
            .child(footer)
            // the open dropdown, painted on top: the service list and the fields'
            // pick-lists are select boxes, and their panels are this window's job to
            // paint (as the properties dialog does)
            .children(crate::select_box::current(window, cx))
    }
}

impl Drop for AddView {
    fn drop(&mut self) {
        // however the window ended — Cancel, the close button, the app quitting — a
        // setup still running is stopped: the worker kills rclone, and the half-written
        // account goes with it (taking the cancel flag out of its slot makes a Cancel
        // that got there first safe together)
        if self.stage == Stage::Connecting {
            if let Some(c) = &self.cancel {
                c.store(true, Ordering::Relaxed);
            }
        } else if self.stage == Stage::Ready && !self.connected {
            // the window went down with the account checked out and the folder never
            // linked (the close button, the app quitting): the account goes with it,
            // as a failed setup's does
            self.discard_account();
        }
    }
}

/// Where the picker opens: `want` if it's a folder, else the nearest folder above it (a
/// chooser handed a folder that isn't there falls back to its own whim).
fn nearest_existing(want: &Path) -> Option<PathBuf> {
    let mut cur = Some(want);
    while let Some(c) = cur {
        if c.is_dir() {
            return Some(c.to_path_buf());
        }
        cur = c.parent();
    }
    None
}

#[cfg(test)]
mod tests {
    // explicit imports: a `use super::*` here would pull GPUI's own `test` macro in
    // through the module glob and shadow the std one
    use super::{advanced_options, field_param, ordered_providers, visible_options};
    use std::path::Path;

    fn opt(
        name: &str,
        kind: &str,
        default: &str,
        required: bool,
        advanced: bool,
        hidden: bool,
        choices: Vec<(String, String)>,
    ) -> rf_linux::rclone::ProviderOption {
        rf_linux::rclone::ProviderOption {
            name: name.to_string(),
            help: String::new(),
            default: default.to_string(),
            required,
            is_password: false,
            advanced,
            hidden,
            kind: kind.to_string(),
            choices,
        }
    }

    #[test]
    fn the_provider_list_puts_the_everyday_ones_first() {
        let p = |name: &str| rf_linux::rclone::Provider {
            name: name.to_string(),
            description: name.to_string(),
            options: Vec::new(),
        };
        let ps = vec![p("s3"), p("ftp"), p("smb"), p("webdav"), p("dropbox"), p("onedrive"), p("sftp"), p("drive"), p("zzz")];
        let ordered = ordered_providers(ps);
        let names: Vec<&str> = ordered.iter().map(|x| x.name.as_str()).collect();
        // the everyday ones come first, in the curated order — ftp, smb and sftp among
        // them; the rest keep rclone's own order
        assert_eq!(names, ["drive", "onedrive", "dropbox", "webdav", "ftp", "smb", "sftp", "s3", "zzz"]);
    }

    #[test]
    fn the_form_offers_only_the_three_a_person_can_fill_in() {
        // an ftp-shaped schema: the address, the login, the password — and the tuning
        // knobs rclone knows about, which stay off the page (rclone's defaults cover them)
        let opts = vec![
            opt("host", "string", "", true, false, false, Vec::new()),
            opt("port", "int", "21", false, false, false, Vec::new()),
            opt("tls", "bool", "false", false, false, false, Vec::new()),
            opt("user", "string", "", false, false, false, Vec::new()),
            opt("pass", "string", "", false, false, false, Vec::new()),
            opt(
                "vendor",
                "string",
                "other",
                false,
                false,
                false,
                vec![("other".into(), "Other".into()), ("owncloud".into(), "ownCloud".into())],
            ),
        ];
        let names: Vec<&str> = visible_options(&opts).iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, ["host", "user", "pass"]);
        // a webdav-shaped schema wears `url` for the address
        let opts = vec![opt("url", "string", "", true, false, false, Vec::new()), opt("vendor", "string", "", false, false, false, Vec::new())];
        let names: Vec<&str> = visible_options(&opts).iter().map(|o| o.name.as_str()).collect();
        assert_eq!(names, ["url"]);
    }

    #[test]
    fn the_advanced_section_holds_the_rest_of_the_schema() {
        let opts = vec![
            opt("host", "string", "", true, false, false, Vec::new()),       // leads the form
            opt("pass", "string", "", false, false, false, Vec::new()),      // leads the form
            opt("port", "int", "21", false, false, false, Vec::new()),       // a knob
            opt("api_url", "string", "", true, true, false, Vec::new()),     // a required knob
            opt("tls", "bool", "false", false, false, false, Vec::new()),    // a knob
            opt("team_drive", "string", "", false, false, true, Vec::new()), // hidden: never offered
        ];
        let names: Vec<&str> = advanced_options(&opts).iter().map(|o| o.name.as_str()).collect();
        // the knobs and the required extra; the form's leads and the hidden stay out
        assert_eq!(names, ["port", "api_url", "tls"]);
    }

    #[test]
    fn fields_only_send_what_changes_the_default() {
        let host = opt("host", "string", "", true, false, false, Vec::new());
        assert_eq!(field_param(&host, "  ftp.example.com  ", false, 0).unwrap(), Some(("host".into(), "ftp.example.com".into())));
        // a required field left empty is an error naming it
        assert_eq!(field_param(&host, "", false, 0), Err("host".into()));
        // …unless rclone has a default of its own: the default stands in, nothing to enter
        let service = opt("service", "string", "drive", true, false, false, Vec::new());
        assert_eq!(field_param(&service, "", false, 0).unwrap(), None);
        // empty text stays at rclone's default — nothing is sent
        let user = opt("user", "string", "tim", false, false, false, Vec::new());
        assert_eq!(field_param(&user, "", false, 0).unwrap(), None);
        // a tick matches rclone's default or flips it
        let tls = opt("tls", "bool", "false", false, false, false, Vec::new());
        assert_eq!(field_param(&tls, "", false, 0).unwrap(), None);
        assert_eq!(field_param(&tls, "", true, 0).unwrap(), Some(("tls".into(), "true".into())));
        let modtime = opt("set_modtime", "bool", "true", false, false, false, Vec::new());
        assert_eq!(field_param(&modtime, "", true, 0).unwrap(), None);
        assert_eq!(field_param(&modtime, "", false, 0).unwrap(), Some(("set_modtime".into(), "false".into())));
        // a pick-list: "(default)" sends nothing, a pick sends its value
        let scope = opt(
            "scope",
            "string",
            "",
            false,
            false,
            false,
            vec![("drive".into(), "Full access".into()), ("drive.readonly".into(), "Read-only".into())],
        );
        assert_eq!(field_param(&scope, "", false, 0).unwrap(), None);
        assert_eq!(field_param(&scope, "", false, 2).unwrap(), Some(("scope".into(), "drive.readonly".into())));
    }

    #[test]
    fn the_default_name_follows_the_service_without_spaces() {
        // free: the service's own name; taken: 2, 3, … behind it — account names are
        // rclone's, and rclone's carry no spaces
        assert_eq!(super::unique_account(&[], "drive"), "drive");
        assert_eq!(super::unique_account(&["gdrive".to_string()], "drive"), "drive");
        assert_eq!(super::unique_account(&["drive".to_string()], "drive"), "drive2");
        assert_eq!(super::unique_account(&["drive".to_string(), "drive2".to_string()], "drive"), "drive3");
        assert_eq!(super::unique_account(&["ftp".to_string()], "ftp"), "ftp2");
    }

    #[test]
    fn the_default_name_reflects_the_service_name() {
        // the service's own name — what the dropdown shows — gives the account name,
        // spaces out: "Google Drive" suggests "GoogleDrive", never the backend's "drive"
        assert_eq!(super::account_base("Google Drive"), "GoogleDrive");
        assert_eq!(super::account_base("Amazon S3"), "AmazonS3");
        assert_eq!(super::account_base("OneDrive"), "OneDrive");
        // and when that name is taken already, the suffix comes along
        let taken = vec!["GoogleDrive".to_string()];
        assert_eq!(super::unique_account(&taken, &super::account_base("Google Drive")), "GoogleDrive2");
    }

    #[test]
    fn a_required_field_without_a_default_keeps_connect_down() {
        // required, no default of its own, nothing to send: Connect stands down
        let o = opt("key", "string", "", true, true, false, vec![]);
        assert!(super::opt_blocks(&o, 0, true));
        assert!(!super::opt_blocks(&o, 0, false));
        // rclone's own default stands in — there's nothing to fill in
        let o = opt("service", "string", "drive", true, true, false, vec![]);
        assert!(!super::opt_blocks(&o, 0, true));
        // not required: it may stay empty
        let o = opt("extra", "string", "", false, true, false, vec![]);
        assert!(!super::opt_blocks(&o, 0, true));
        // a tick box always has something to send
        let o = opt("tls", "bool", "true", true, true, false, vec![]);
        assert!(!super::opt_blocks(&o, 0, true));
        // a list: "(default)" with no default of its own blocks; a real pick doesn't
        let o = opt("pick", "string", "", true, true, false, vec![("a".to_string(), "A".to_string())]);
        assert!(super::opt_blocks(&o, 0, false));
        assert!(!super::opt_blocks(&o, 1, false));
    }

    #[test]
    fn the_well_known_fields_wear_friendly_names() {
        use super::Friendly;
        // the address: ftp, smb and sftp say `host`, webdav says `url`
        assert_eq!(super::field_label("host"), Some(Friendly::Address));
        assert_eq!(super::field_label("url"), Some(Friendly::Address));
        // the login: rclone's name differs per backend, the word on the form doesn't
        assert_eq!(super::field_label("user"), Some(Friendly::Login));
        assert_eq!(super::field_label("client_id"), Some(Friendly::Login));
        assert_eq!(super::field_label("username"), Some(Friendly::Login));
        assert_eq!(super::field_label("email"), Some(Friendly::Login));
        assert_eq!(super::field_label("apple_id"), Some(Friendly::Login));
        // and the secret
        assert_eq!(super::field_label("pass"), Some(Friendly::Password));
        assert_eq!(super::field_label("client_secret"), Some(Friendly::Password));
        assert_eq!(super::field_label("password"), Some(Friendly::Password));
        // the tuning knobs stay off the form
        assert_eq!(super::field_label("port"), None);
        assert_eq!(super::field_label("token"), None);
        assert_eq!(super::field_label("scope"), None);
        // the cloud services' forms carry the fields the browser sign-in replaces
        let o = |name: &str| rf_linux::rclone::ProviderOption {
            name: name.to_string(),
            help: String::new(),
            default: String::new(),
            required: false,
            is_password: false,
            advanced: false,
            hidden: false,
            kind: "string".to_string(),
            choices: Vec::new(),
        };
        assert!(super::browser_login(&[o("client_id"), o("client_secret")]));
        assert!(!super::browser_login(&[o("host"), o("user")]));
        assert!(!super::browser_login(&[]));
    }

    #[test]
    fn the_picker_falls_back_to_the_nearest_existing_folder() {
        // the picker's fallback walk
        let here = std::env::current_dir().unwrap();
        assert_eq!(super::nearest_existing(&here), Some(here.clone()));
        assert_eq!(super::nearest_existing(Path::new("/nonexistent-timfolders-folder/a/b")), Some(Path::new("/").to_path_buf()));
        if let Some(home) = dirs::home_dir() {
            let want = home.join("timfolders-does-not-exist-xyz/mount");
            assert_eq!(super::nearest_existing(&want), Some(home));
        }
    }
}