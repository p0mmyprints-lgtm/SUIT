//! Autodarts page (PULSE "Live board"): board status, the cameras live, and big touch buttons that drive the
//! board through its local API (restart, calibrate, stop/start, Board Manager, update). The official console
//! ('ad') in a VTE terminal and the restart / reinstall / uninstall tools sit under Advanced.
use super::helpers::{alert, ask, icon_button, run_async, set_button_label};
use super::{Page, Win};
use crate::core::autodarts::{
    fetch_autodarts_versions, get_autodarts_cli_binary, install_autodarts, installed_autodarts_version, is_autodarts_installed, is_beta_version,
    uninstall_autodarts,
};
use crate::core::i18n::{tr, trf};
use crate::core::hbvcal::autodarts as board;
use crate::core::systemd::{restart_unit_scoped, Scope};
use crate::core::util::home;
use adw::prelude::*;
use gtk::{gdk, glib, pango};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use vte::prelude::*;

/// Grid the Autodarts TUI needs to show every section without its own scrollbar (measured on v2.1).
const TUI_COLS: i64 = 90;
const TUI_ROWS: i64 = 27;
const FONT_SCALE_MIN: f64 = 0.5;
const FONT_SCALE_MAX: f64 = 1.6;

pub struct AutodartsView {
    nav: adw::NavigationPage,
    win: Win,
    overlay: gtk::Overlay,
    terminal: RefCell<vte::Terminal>,
    banner: gtk::Box,
    lbl_msg: gtk::Label,
    btn_start: gtk::Button,
    btn_restart: gtk::Button,
    row_software: adw::ActionRow,
    btn_reinstall: gtk::Button,
    track_combo: adw::ComboRow,
    ver_combo: adw::ComboRow,
    row_pick: adw::ActionRow,
    /// The version `autodarts --version` reports
    installed: RefCell<Option<String>>,
    /// Versions of (stable, beta) for this machine, newest first, from the official index; None until fetched
    versions: RefCell<[Option<Vec<String>>; 2]>,
    fetching: Cell<bool>,
    /// Set while the dropdowns are filled from code, so their change handlers stay quiet
    syncing: Cell<bool>,
    spinner: adw::Spinner,
    busy: Cell<bool>,
    child: Cell<Option<glib::Pid>>,
    console_active: Cell<bool>,
    spawn_pending: Cell<bool>,
    page_active: Cell<bool>,
    spawn_wait: RefCell<Option<glib::SourceId>>,
    fit_timer: RefCell<Option<glib::SourceId>>,
    last_size: Cell<(i32, i32)>,
    fitting: Cell<bool>,
    generation: Cell<u64>,
    // Live board
    status_card: gtk::Box,
    status_title: gtk::Label,
    status_sub: gtk::Label,
    status_ver: gtk::Label,
    cams_box: gtk::Box,
    pics: RefCell<Vec<gtk::Picture>>,
    btn_restart_board: gtk::Button,
    toggle_title: gtk::Label,
    toggle_sub: gtk::Label,
    toggle_icon: gtk::Image,
    update_sub: gtk::Label,
    advanced: gtk::Revealer,
    adv_label: gtk::Label,
    /// Autodarts' /api/state "running": Some(true) scoring, Some(false) paused, None not answering
    running: Cell<Option<bool>>,
    // Autodarts account
    acct_pic: gtk::Picture,
    acct_title: gtk::Label,
    acct_sub: gtk::Label,
    btn_acct: gtk::Button,
    /// Some(true) signed in, Some(false) signed out, None unknown
    signed_in: Cell<Option<bool>>,
    avatar_id: Cell<i64>,
    login_dialog: RefCell<Option<adw::AlertDialog>>,
    poll_timer: RefCell<Option<glib::SourceId>>,
    polling: Cell<bool>,
    acting: Cell<bool>,
}

/// One poll of the board: its state, camera rates and a fresh picture from each camera.
struct BoardSnapshot {
    user: Option<serde_json::Value>,
    /// (avatar id, picture) when the avatar changed since the last poll
    avatar: Option<(i64, Vec<u8>)>,
    state: Option<serde_json::Value>,
    fps: Vec<f64>,
    images: Vec<Option<Vec<u8>>>,
}

/// Call a board API action, trying each method until one is accepted (the API does not document them).
fn board_call(path: &str, methods: &[&str]) -> bool {
    let url = format!("{}{}", board::AUTODARTS_API, path);
    methods.iter().any(|m| matches!(crate::core::http::request(m, &url, None, None, 6.0), Ok((c, _)) if c < 300))
}

fn label(text: &str, classes: &[&str]) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.set_xalign(0.0);
    l.set_wrap(true);
    l.set_wrap_mode(pango::WrapMode::WordChar);
    for c in classes {
        l.add_css_class(c);
    }
    l
}

fn icon_badge(icon: &str) -> (gtk::Box, gtk::Image) {
    let b = gtk::Box::new(gtk::Orientation::Vertical, 0);
    b.add_css_class("ad-ic");
    b.set_halign(gtk::Align::Start);
    b.set_valign(gtk::Align::Center);
    let i = gtk::Image::from_icon_name(icon);
    i.set_pixel_size(30);
    i.set_hexpand(true);
    i.set_vexpand(true);
    b.append(&i);
    (b, i)
}

/// A big square-ish touch tile: icon, bold title, plain-English line.
fn tile(icon: &str, title: &str, sub: &str) -> (gtk::Button, gtk::Label, gtk::Label, gtk::Image) {
    let btn = gtk::Button::new();
    btn.add_css_class("ad-tile");
    btn.set_hexpand(true);
    let bx = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let (badge, img) = icon_badge(icon);
    bx.append(&badge);
    let t = label(title, &["ad-tile-title"]);
    t.set_margin_top(10);
    let s = label(sub, &["ad-tile-sub"]);
    bx.append(&t);
    bx.append(&s);
    btn.set_child(Some(&bx));
    (btn, t, s, img)
}

/// A full-width touch row: icon, title and line, arrow.
fn wide_row(icon: &str, title: &str, sub: &str) -> (gtk::Button, gtk::Label) {
    let btn = gtk::Button::new();
    btn.add_css_class("ad-tile");
    btn.add_css_class("ad-wide");
    let bx = gtk::Box::new(gtk::Orientation::Horizontal, 22);
    let (badge, _) = icon_badge(icon);
    bx.append(&badge);
    let tx = gtk::Box::new(gtk::Orientation::Vertical, 4);
    tx.set_valign(gtk::Align::Center);
    tx.set_hexpand(true);
    tx.append(&label(title, &["ad-tile-title"]));
    let s = label(sub, &["ad-tile-sub"]);
    tx.append(&s);
    bx.append(&tx);
    let arr = gtk::Image::from_icon_name("go-next-symbolic");
    arr.set_pixel_size(24);
    arr.add_css_class("ad-arrow");
    bx.append(&arr);
    btn.set_child(Some(&bx));
    (btn, s)
}

impl Page for AutodartsView {
    fn nav(&self) -> &adw::NavigationPage {
        &self.nav
    }

    fn refresh(self: Rc<Self>) {
        let m = self.clone();
        run_async(|| (is_autodarts_installed(), installed_autodarts_version()), move |(inst, ver)| {
            if !inst {
                m.banner.set_visible(true);
                m.lbl_msg.set_text(&tr("Autodarts is not installed."));
                m.btn_start.set_visible(false);
            }
            m.btn_restart.set_sensitive(inst);
            let beta = ver.as_deref().is_some_and(is_beta_version);
            *m.installed.borrow_mut() = ver.clone();
            m.row_software.set_subtitle(&match (&ver, inst) {
                (Some(v), _) => trf("Installed version: {version}", &[("version", v)]),
                (None, true) => tr("Installed, version unknown"),
                (None, false) => tr("Not installed"),
            });
            set_button_label(&m.btn_reinstall, &tr(if inst { "Reinstall" } else { "Install" }));
            m.status_ver.set_markup(&match &ver {
                Some(v) => format!("Autodarts\n<b>{}</b>", glib::markup_escape_text(v)),
                None => String::new(),
            });
            m.syncing.set(true);
            m.track_combo.set_selected(beta as u32);
            m.syncing.set(false);
            m.fill_versions();
            m.fetch_versions();
        });
    }

    /// Navigating away: terminate the embedded console so V4L2 handles are released.
    fn on_closed(self: Rc<Self>) {
        if !self.page_active.replace(false) {
            return;
        }
        log::info!("AutodartsView closed: terminating child console process if running");
        if let Some(id) = self.spawn_wait.borrow_mut().take() {
            id.remove();
        }
        if let Some(id) = self.fit_timer.borrow_mut().take() {
            id.remove();
        }
        if let Some(id) = self.poll_timer.borrow_mut().take() {
            id.remove();
        }
        if let Some(p) = self.child.take() {
            unsafe { libc::kill(p.0, libc::SIGTERM) };
            self.console_active.set(false);
        }
    }
}

impl AutodartsView {
    pub fn new(win: Win) -> Rc<dyn Page> {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 14);
        page.set_margin_top(18);
        page.set_margin_bottom(24);
        page.set_margin_start(20);
        page.set_margin_end(20);
        let scroller = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).kinetic_scrolling(true).child(&page).build();
        scroller.set_vexpand(true);
        // the window sizes itself to the whole page (every button on screen), up to the screen's height
        scroller.set_propagate_natural_height(true);
        let nav = adw::NavigationPage::builder().title(tr("Autodarts")).tag("autodarts").child(&scroller).build();

        // Status card: one light and one sentence anyone can read
        let status_card = gtk::Box::new(gtk::Orientation::Horizontal, 24);
        status_card.add_css_class("ad-status");
        status_card.add_css_class("ad-wait");
        let dot = gtk::Box::new(gtk::Orientation::Vertical, 0);
        dot.add_css_class("ad-dot");
        dot.set_valign(gtk::Align::Center);
        status_card.append(&dot);
        let st = gtk::Box::new(gtk::Orientation::Vertical, 4);
        st.set_hexpand(true);
        st.set_valign(gtk::Align::Center);
        let status_title = label(&tr("Checking the board..."), &["ad-status-title"]);
        let status_sub = label("", &["ad-tile-sub"]);
        st.append(&status_title);
        st.append(&status_sub);
        status_card.append(&st);
        let status_ver = gtk::Label::new(None);
        status_ver.add_css_class("ad-tile-sub");
        status_ver.set_justify(gtk::Justification::Right);
        status_ver.set_valign(gtk::Align::Center);
        status_card.append(&status_ver);
        page.append(&status_card);

        // Who is signed in to Autodarts, with one button to sign in or out
        let acct = gtk::Box::new(gtk::Orientation::Horizontal, 16);
        acct.add_css_class("ad-status");
        acct.add_css_class("ad-acct");
        let acct_pic = gtk::Picture::new();
        acct_pic.set_content_fit(gtk::ContentFit::Cover);
        acct_pic.set_size_request(52, 52);
        acct_pic.set_valign(gtk::Align::Center);
        acct_pic.add_css_class("ad-avatar");
        let pic_frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
        pic_frame.add_css_class("ad-avatar");
        pic_frame.set_overflow(gtk::Overflow::Hidden);
        pic_frame.set_valign(gtk::Align::Center);
        pic_frame.append(&acct_pic);
        acct.append(&pic_frame);
        let at = gtk::Box::new(gtk::Orientation::Vertical, 2);
        at.set_hexpand(true);
        at.set_valign(gtk::Align::Center);
        let acct_title = label(&tr("Autodarts account"), &["ad-tile-title"]);
        let acct_sub = label(&tr("Checking..."), &["ad-tile-sub"]);
        at.append(&acct_title);
        at.append(&acct_sub);
        acct.append(&at);
        let btn_acct = gtk::Button::with_label(&tr("Sign in"));
        btn_acct.add_css_class("ad-acct-btn");
        btn_acct.set_valign(gtk::Align::Center);
        btn_acct.set_visible(false);
        acct.append(&btn_acct);
        page.append(&acct);

        // The cameras, live
        let cams_box = gtk::Box::new(gtk::Orientation::Horizontal, 14);
        cams_box.set_homogeneous(true);
        page.append(&cams_box);

        // One obvious button for the fix that solves most problems
        let btn_restart_board = gtk::Button::new();
        btn_restart_board.add_css_class("ad-big");
        let rb = gtk::Box::new(gtk::Orientation::Horizontal, 18);
        rb.set_halign(gtk::Align::Center);
        let ri_icon = gtk::Image::from_icon_name("view-refresh-symbolic");
        ri_icon.set_pixel_size(32);
        rb.append(&ri_icon);
        rb.append(&gtk::Label::new(Some(&tr("Restart board"))));
        btn_restart_board.set_child(Some(&rb));
        page.append(&btn_restart_board);

        let grid = gtk::Box::new(gtk::Orientation::Horizontal, 18);
        grid.set_homogeneous(true);
        let (btn_calibrate, _, _, _) = tile("find-location-symbolic", &tr("Calibrate"), &tr("Lines the board up again"));
        let (btn_toggle, toggle_title, toggle_sub, toggle_icon) =
            tile("media-playback-stop-symbolic", &tr("Stop scoring"), &tr("Pause the board"));
        grid.append(&btn_calibrate);
        grid.append(&btn_toggle);
        page.append(&grid);

        let (btn_manager, _) = wide_row("preferences-system-symbolic", &tr("Board Manager"), &tr("Autodarts' own full setup screen"));
        page.append(&btn_manager);
        let (btn_update, update_sub) = wide_row("software-update-available-symbolic", &tr("Update Autodarts"), &tr("Checking for updates..."));
        page.append(&btn_update);

        // Advanced: the console and the version tools, closed until asked for
        let btn_adv = gtk::Button::new();
        btn_adv.add_css_class("flat");
        btn_adv.add_css_class("ad-adv");
        btn_adv.set_halign(gtk::Align::Center);
        let adv_label = gtk::Label::new(Some(&tr("Advanced: console, versions, reinstall")));
        btn_adv.set_child(Some(&adv_label));
        page.append(&btn_adv);
        let main = gtk::Box::new(gtk::Orientation::Vertical, 12);
        let advanced = gtk::Revealer::new();
        advanced.set_transition_type(gtk::RevealerTransitionType::SlideDown);
        advanced.set_child(Some(&main));
        page.append(&advanced);

        let card = gtk::Box::new(gtk::Orientation::Vertical, 0);
        card.add_css_class("terminal-card");
        card.set_size_request(-1, 620);
        let overlay = gtk::Overlay::new();
        overlay.set_vexpand(true);
        overlay.set_hexpand(true);
        card.append(&overlay);
        let banner = gtk::Box::new(gtk::Orientation::Vertical, 8);
        banner.add_css_class("terminal-overlay-banner");
        banner.set_halign(gtk::Align::Center);
        banner.set_valign(gtk::Align::Center);
        let lbl_msg = gtk::Label::new(Some(&tr("Console is not running.")));
        lbl_msg.add_css_class("title-3");
        banner.append(&lbl_msg);
        let btn_start = gtk::Button::with_label(&tr("Start Console"));
        btn_start.add_css_class("suggested-action");
        banner.append(&btn_start);
        overlay.add_overlay(&banner);
        banner.set_visible(false);
        main.append(&card);
        let exp = adw::ExpanderRow::new();
        exp.set_title(&tr("Tools and Maintenance"));
        let rc = super::helpers::action_row(&tr("Terminal Console"), &tr("Restart the embedded Autodarts session"));
        let btn_restart = icon_button("utilities-terminal-symbolic", "Restart", "secondary-btn", 36, true);
        btn_restart.set_tooltip_text(Some(&tr("Restart the embedded Autodarts terminal console")));
        btn_restart.set_valign(gtk::Align::Center);
        rc.add_suffix(&btn_restart);
        exp.add_row(&rc);
        let ri = super::helpers::action_row(&tr("Software Management"), "");
        let row_software = ri.clone();
        let bi = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        bi.set_valign(gtk::Align::Center);
        let spinner = adw::Spinner::new();
        spinner.set_visible(false);
        bi.append(&spinner);
        let btn_reinstall = icon_button("software-update-available-symbolic", "Reinstall", "secondary-btn", 36, true);
        let btn_uninstall = icon_button("user-trash-symbolic", "Uninstall", "secondary-btn-destructive", 36, true);
        bi.append(&btn_reinstall);
        bi.append(&btn_uninstall);
        ri.add_suffix(&bi);
        exp.add_row(&ri);
        let track_combo = adw::ComboRow::new();
        track_combo.set_title(&tr("Release Track"));
        track_combo.set_model(Some(&gtk::StringList::new(&[&tr("Stable"), &tr("Beta")])));
        exp.add_row(&track_combo);
        let ver_combo = adw::ComboRow::new();
        ver_combo.set_title(&tr("Version"));
        exp.add_row(&ver_combo);
        let row_pick = super::helpers::action_row(&tr("Install Selected Version"), "");
        let btn_pick = icon_button("folder-download-symbolic", "Install", "secondary-btn", 36, true);
        btn_pick.set_valign(gtk::Align::Center);
        row_pick.add_suffix(&btn_pick);
        exp.add_row(&row_pick);
        let lb = gtk::ListBox::new();
        lb.add_css_class("boxed-list");
        lb.append(&exp);
        main.append(&lb);
        let footer = gtk::Label::new(Some(&tr("Autodarts Console Wrapper")));
        footer.set_xalign(0.0);
        footer.add_css_class("dim-label");
        footer.set_margin_start(4);
        main.append(&footer);
        let me = Rc::new(AutodartsView {
            nav,
            win,
            overlay,
            terminal: RefCell::new(vte::Terminal::new()),
            banner,
            lbl_msg,
            btn_start,
            btn_restart,
            row_software,
            btn_reinstall: btn_reinstall.clone(),
            track_combo,
            ver_combo,
            row_pick,
            installed: RefCell::new(None),
            versions: RefCell::new([None, None]),
            fetching: Cell::new(false),
            syncing: Cell::new(false),
            spinner,
            busy: Cell::new(false),
            child: Cell::new(None),
            console_active: Cell::new(false),
            spawn_pending: Cell::new(false),
            page_active: Cell::new(false),
            spawn_wait: RefCell::new(None),
            fit_timer: RefCell::new(None),
            last_size: Cell::new((0, 0)),
            fitting: Cell::new(false),
            generation: Cell::new(0),
            status_card,
            status_title,
            status_sub,
            status_ver,
            cams_box,
            pics: RefCell::new(Vec::new()),
            btn_restart_board,
            toggle_title,
            toggle_sub,
            toggle_icon,
            update_sub,
            advanced,
            adv_label,
            running: Cell::new(None),
            acct_pic,
            acct_title,
            acct_sub,
            btn_acct,
            signed_in: Cell::new(None),
            avatar_id: Cell::new(0),
            login_dialog: RefCell::new(None),
            poll_timer: RefCell::new(None),
            polling: Cell::new(false),
            acting: Cell::new(false),
        });
        me.new_terminal();
        let m = me.clone();
        me.btn_start.connect_clicked(move |_| m.spawn_console(true));
        let m = me.clone();
        me.btn_restart.connect_clicked(move |_| m.spawn_console(true));
        let m = me.clone();
        btn_reinstall.connect_clicked(move |_| {
            // the installed version exactly; the latest stable when it is unknown
            let v = m.installed.borrow().clone();
            m.install(Some((v.as_deref().is_some_and(is_beta_version), v)));
        });
        let m = me.clone();
        btn_pick.connect_clicked(move |_| m.install_selected());
        let m = me.clone();
        me.track_combo.connect_selected_notify(move |_| {
            if !m.syncing.get() {
                m.fill_versions();
            }
        });
        let m = me.clone();
        me.ver_combo.connect_selected_notify(move |_| {
            if !m.syncing.get() {
                m.update_pick();
            }
        });
        me.fill_versions();
        let m = me.clone();
        btn_uninstall.connect_clicked(move |_| m.install(None));
        let m = me.clone();
        me.nav.connect_map(move |_| {
            m.page_active.set(true);
            m.clone().refresh();
            m.start_polling();
            if m.advanced.reveals_child() {
                m.open_console();
            }
        });
        let m = me.clone();
        btn_adv.connect_clicked(move |_| {
            let open = !m.advanced.reveals_child();
            m.advanced.set_reveal_child(open);
            m.adv_label.set_text(&tr(if open { "Hide advanced" } else { "Advanced: console, versions, reinstall" }));
            if open {
                m.open_console();
            } else if let Some(p) = m.child.take() {
                // the console holds the API port and cameras open: close it with the section
                unsafe { libc::kill(p.0, libc::SIGTERM) };
                m.console_active.set(false);
            }
        });
        let m = me.clone();
        me.btn_restart_board.connect_clicked(move |_| m.restart_board());
        let m = me.clone();
        btn_calibrate.connect_clicked(move |_| m.calibrate());
        let m = me.clone();
        btn_toggle.connect_clicked(move |_| m.toggle_scoring());
        btn_manager.connect_clicked(move |_| {
            let _ = super::helpers::open_browser_url(&format!("{}/", crate::core::autodarts::base_url()));
        });
        let m = me.clone();
        btn_update.connect_clicked(move |_| m.update_autodarts());
        let m = me.clone();
        me.btn_acct.connect_clicked(move |_| m.account_clicked());
        let m = me.clone();
        me.nav.connect_unmap(move |_| m.clone().on_closed());
        me
    }

    /// Every console session gets a fresh VTE widget: a second child spawned into a reused terminal
    /// intermittently stays blank or aborts.
    fn new_terminal(self: &Rc<Self>) {
        let t = vte::Terminal::new();
        t.set_font(Some(&pango::FontDescription::from_string("Monospace 8.5")));
        t.set_cursor_blink_mode(vte::CursorBlinkMode::Off);
        t.set_scrollback_lines(3000);
        t.set_mouse_autohide(true);
        t.set_vexpand(true);
        t.set_hexpand(true);
        t.set_size_request(360, 200);
        t.set_colors(Some(&gdk::RGBA::parse("#cdd6f4").unwrap()), Some(&gdk::RGBA::parse("#181825").unwrap()), &[]);
        let gen = self.generation.get() + 1;
        self.generation.set(gen);
        let m = Rc::downgrade(self);
        t.connect_child_exited(move |_, status| {
            let Some(m) = m.upgrade() else { return };
            log::info!("Autodarts console exited with status {}", status);
            if m.generation.get() != gen {
                return;
            }
            m.child.set(None);
            m.console_active.set(false);
            m.banner.set_visible(true);
            m.lbl_msg.set_text(&tr("Console exited."));
            m.btn_start.set_visible(true);
        });
        self.overlay.set_child(Some(&t));
        *self.terminal.borrow_mut() = t;
        self.last_size.set((0, 0));
    }

    /// Scale the font so the TUI_COLS x TUI_ROWS grid fits (checked on a timer: GTK4 has no size-allocate signal).
    fn start_fit_timer(self: &Rc<Self>) {
        if self.fit_timer.borrow().is_some() {
            return;
        }
        let m = Rc::downgrade(self);
        let id = super::helpers::every(150, move || {
            let Some(m) = m.upgrade() else { return false };
            m.fit_step();
            true
        });
        *self.fit_timer.borrow_mut() = Some(id);
    }

    fn fit_step(&self) {
        let t = self.terminal.borrow().clone();
        let (w, h) = (t.width(), t.height());
        if w <= 1 || h <= 1 {
            return;
        }
        let scale = t.font_scale();
        if self.fitting.get() {
            // Cells round to whole pixels, so the estimate can land one row/column short
            if (t.column_count() >= TUI_COLS && t.row_count() >= TUI_ROWS) || scale <= FONT_SCALE_MIN {
                self.fitting.set(false);
            } else {
                t.set_font_scale((scale - 0.02).max(FONT_SCALE_MIN));
            }
            return;
        }
        if self.last_size.get() == (w, h) {
            return;
        }
        self.last_size.set((w, h));
        let (cw, ch) = (t.char_width() as f64, t.char_height() as f64);
        if cw <= 0.0 || ch <= 0.0 || scale <= 0.0 {
            return;
        }
        let (cw0, ch0) = (cw / scale, ch / scale);
        let target = ((w as f64 / (TUI_COLS as f64 * cw0)).min(h as f64 / (TUI_ROWS as f64 * ch0)) * 0.97).clamp(FONT_SCALE_MIN, FONT_SCALE_MAX);
        if (target - scale).abs() > 0.02 {
            t.set_font_scale(target);
            self.fitting.set(true);
        }
    }

    fn spawn_console(self: &Rc<Self>, force: bool) {
        let Some(bin) = get_autodarts_cli_binary() else {
            log::warn!("No autodarts binary found to spawn");
            self.banner.set_visible(true);
            self.lbl_msg.set_text(&tr("Autodarts binary not found."));
            self.btn_start.set_visible(false);
            return;
        };
        if force {
            if let Some(p) = self.child.take() {
                unsafe { libc::kill(p.0, libc::SIGKILL) };
                self.console_active.set(false);
            }
        }
        let busy = self.child.get().is_some() || self.spawn_pending.get() || self.spawn_wait.borrow().is_some();
        if busy && !force {
            return;
        }
        if let Some(id) = self.spawn_wait.borrow_mut().take() {
            id.remove();
        }
        self.banner.set_visible(false);
        self.new_terminal();
        self.start_fit_timer();
        // Start the TUI only once the terminal has its real size and font scale
        let tries = Rc::new(Cell::new(0));
        let m = Rc::downgrade(self);
        let id = super::helpers::every(50, move || {
            let Some(m) = m.upgrade() else { return false };
            let t = m.terminal.borrow().clone();
            let sized = t.width() > 1 && !m.fitting.get() && m.last_size.get() != (0, 0);
            tries.set(tries.get() + 1);
            if !sized && tries.get() < 40 {
                return true;
            }
            *m.spawn_wait.borrow_mut() = None;
            if m.page_active.get() && !m.console_active.get() {
                m.start_child(&bin);
            }
            false
        });
        *self.spawn_wait.borrow_mut() = Some(id);
    }

    fn start_child(self: &Rc<Self>, bin: &str) {
        self.spawn_pending.set(true);
        let t = self.terminal.borrow().clone();
        let gen = self.generation.get();
        let m = self.clone();
        let h = home().to_string_lossy().to_string();
        t.spawn_async(
            vte::PtyFlags::DEFAULT,
            Some(&h),
            &[bin],
            &[],
            glib::SpawnFlags::DEFAULT,
            || {},
            -1,
            gtk::gio::Cancellable::NONE,
            move |r| {
                if m.generation.get() != gen {
                    // Superseded by a forced respawn while this one was in flight
                    if let Ok(p) = r {
                        unsafe { libc::kill(p.0, libc::SIGTERM) };
                    }
                    return;
                }
                m.spawn_pending.set(false);
                match r {
                    Ok(p) if !m.page_active.get() => {
                        log::info!("Autodarts console spawned after page closed; terminating PID {}", p.0);
                        unsafe { libc::kill(p.0, libc::SIGTERM) };
                    }
                    Ok(p) => {
                        log::info!("VTE spawned Autodarts console (PID {})", p.0);
                        m.child.set(Some(p));
                        m.console_active.set(true);
                        m.banner.set_visible(false);
                        m.terminal.borrow().grab_focus();
                    }
                    Err(e) => {
                        log::error!("VTE spawn error: {}", e);
                        m.console_active.set(false);
                        m.child.set(None);
                        m.banner.set_visible(true);
                        m.lbl_msg.set_text(&trf("Spawn failed: {e}", &[("e", &e)]));
                        m.btn_start.set_visible(true);
                    }
                }
            },
        );
    }

    fn open_console(self: &Rc<Self>) {
        self.start_fit_timer();
        if !self.console_active.get() && !self.spawn_pending.get() && self.spawn_wait.borrow().is_none() {
            self.spawn_console(false);
        }
    }

    fn start_polling(self: &Rc<Self>) {
        if self.poll_timer.borrow().is_some() {
            return;
        }
        self.poll();
        let m = Rc::downgrade(self);
        let id = super::helpers::every(1500, move || {
            let Some(m) = m.upgrade() else { return false };
            m.poll();
            true
        });
        *self.poll_timer.borrow_mut() = Some(id);
    }

    fn poll(self: &Rc<Self>) {
        if !self.page_active.get() || self.polling.replace(true) {
            return;
        }
        let m = self.clone();
        let last_avatar = self.avatar_id.get();
        run_async(
            move || {
                let user = board::get_json("/api/user", 1.5);
                let aid = user.as_ref().and_then(|u| u["avatar"].as_i64()).unwrap_or(0);
                let avatar = if aid != 0 && aid != last_avatar { board::get_bytes("/api/user/avatar", 2.0).map(|b| (aid, b)) } else { None };
                let state = board::get_json("/api/state", 1.5);
                let fps: Vec<f64> = board::get_json("/api/cams/stats", 1.5)
                    .and_then(|s| s["fps"].as_array().map(|a| a.iter().map(|f| f.as_f64().unwrap_or(0.0)).collect()))
                    .unwrap_or_default();
                let images = if state.is_some() { (0..fps.len()).map(|i| board::get_bytes(&format!("/api/img/cams/{}", i), 2.0)).collect() } else { Vec::new() };
                BoardSnapshot { user, avatar, state, fps, images }
            },
            move |snap| {
                m.polling.set(false);
                m.show_snapshot(snap);
            },
        );
    }

    fn set_status(&self, kind: &str, title: &str, sub: &str) {
        for k in ["ad-ok", "ad-warn", "ad-bad", "ad-wait"] {
            self.status_card.remove_css_class(k);
        }
        self.status_card.add_css_class(kind);
        self.status_title.set_text(title);
        self.status_sub.set_text(sub);
    }

    fn show_snapshot(self: &Rc<Self>, mut snap: BoardSnapshot) {
        self.show_user(snap.user.take(), snap.avatar.take());
        // camera pictures: one tile per camera Autodarts uses
        if self.pics.borrow().len() != snap.images.len() {
            while let Some(c) = self.cams_box.first_child() {
                self.cams_box.remove(&c);
            }
            let mut pics = Vec::new();
            for i in 0..snap.images.len() {
                let ov = gtk::Overlay::new();
                ov.add_css_class("ad-cam");
                let pic = gtk::Picture::new();
                pic.set_content_fit(gtk::ContentFit::Cover);
                pic.set_size_request(-1, 150);
                ov.set_child(Some(&pic));
                let tag = gtk::Label::new(Some(&trf("Cam {n}", &[("n", &(i + 1).to_string())])));
                tag.add_css_class("ad-cam-tag");
                tag.set_halign(gtk::Align::Start);
                tag.set_valign(gtk::Align::Start);
                ov.add_overlay(&tag);
                self.cams_box.append(&ov);
                pics.push(pic);
            }
            *self.pics.borrow_mut() = pics;
        }
        for (pic, img) in self.pics.borrow().iter().zip(&snap.images) {
            if let Some(b) = img {
                if let Ok(t) = gdk::Texture::from_bytes(&glib::Bytes::from(b)) {
                    pic.set_paintable(Some(&t));
                }
            }
        }
        self.cams_box.set_visible(!snap.images.is_empty());

        let Some(state) = snap.state else {
            self.running.set(None);
            self.set_toggle(false);
            self.set_status("ad-bad", &tr("Autodarts isn't running"), &tr("Tap Restart board to start it again."));
            return;
        };
        let running = state["running"].as_bool().unwrap_or(false);
        self.running.set(Some(running));
        self.set_toggle(running);
        let dead: Vec<String> = snap.fps.iter().enumerate().filter(|(_, f)| **f < 5.0).map(|(i, _)| (i + 1).to_string()).collect();
        if !state["connected"].as_bool().unwrap_or(true) {
            self.set_status("ad-warn", &tr("Not connected to Autodarts"), &tr("Check the internet, then tap Restart board."));
        } else if !running {
            self.set_status("ad-warn", &tr("Scoring is paused"), &tr("Tap Start scoring to score darts again."));
        } else if !dead.is_empty() {
            self.set_status(
                "ad-warn",
                &trf("Camera {n} isn't sending pictures", &[("n", &dead.join(", "))]),
                &tr("Check its cable, then tap Restart board."),
            );
        } else {
            let raw: String = state["status"].as_str().unwrap_or("").to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect();
            let what = if raw.contains("takeout") {
                tr("take your darts out")
            } else if raw.contains("throw") || raw.is_empty() {
                tr("ready to throw")
            } else if raw.contains("calibrat") {
                tr("calibrating")
            } else if raw.contains("start") {
                tr("starting up")
            } else {
                tr("ready")
            };
            let n = snap.fps.len();
            self.set_status("ad-ok", &tr("Board is ready"), &trf("{n} cameras seeing the board · {what}", &[("n", &n.to_string()), ("what", &what)]));
        }
    }

    fn show_user(self: &Rc<Self>, user: Option<serde_json::Value>, avatar: Option<(i64, Vec<u8>)>) {
        if let Some((id, b)) = avatar {
            if let Ok(t) = gdk::Texture::from_bytes(&glib::Bytes::from(&b)) {
                self.acct_pic.set_paintable(Some(&t));
                self.avatar_id.set(id);
            }
        }
        let Some(u) = user else {
            self.signed_in.set(None);
            self.acct_title.set_text(&tr("Autodarts account"));
            self.acct_sub.set_text(&tr("Shows once the board is running"));
            self.btn_acct.set_visible(false);
            return;
        };
        let signed = u["signedIn"].as_bool().unwrap_or(false);
        self.signed_in.set(Some(signed));
        self.btn_acct.set_visible(true);
        self.acct_pic.set_visible(signed);
        if signed {
            let name = u["name"].as_str().unwrap_or("");
            self.acct_title.set_text(&trf("Signed in as {name}", &[("name", &name)]));
            self.acct_sub.set_text(&tr(if u["plus"].as_bool().unwrap_or(false) { "Autodarts Plus · this board scores for this account" } else { "This board scores for this account" }));
            self.btn_acct.set_label(&tr("Sign out"));
            self.btn_acct.remove_css_class("ad-acct-signin");
            // take it out first: closing fires the dialog's response, which looks at login_dialog too
            let open_dialog = self.login_dialog.borrow_mut().take();
            if let Some(d) = open_dialog {
                d.force_close();
                self.win.show_toast(&trf("Signed in as {name}", &[("name", &name)]));
            }
        } else {
            self.acct_title.set_text(&tr("Not signed in"));
            self.acct_sub.set_text(&tr("Sign in so your games and stats are saved"));
            self.btn_acct.set_label(&tr("Sign in"));
            self.btn_acct.add_css_class("ad-acct-signin");
            // a sign-in in progress: show its code as soon as Autodarts has one
            let login = &u["login"];
            let code = login["userCode"].as_str().unwrap_or("");
            if login["active"].as_bool().unwrap_or(false) && !code.is_empty() && self.login_dialog.borrow().is_none() {
                let uri = login["verificationUri"].as_str().unwrap_or("");
                let full = login["verificationUriComplete"].as_str().unwrap_or("");
                self.show_login_code(code, uri, full);
            }
        }
    }

    fn show_login_code(self: &Rc<Self>, code: &str, uri: &str, uri_complete: &str) {
        let d = alert(&tr("Sign in to Autodarts"), &tr("Scan this with your phone's camera, then tap Sign in on your phone."), &[("cancel", &tr("Cancel"))], None, None);
        let bx = gtk::Box::new(gtk::Orientation::Vertical, 10);
        bx.set_halign(gtk::Align::Center);
        let link = if uri_complete.is_empty() { uri } else { uri_complete };
        if let Some(t) = super::helpers::generate_qr_texture(link) {
            let pic = gtk::Picture::for_paintable(&t);
            pic.set_size_request(300, 300);
            pic.set_can_shrink(false);
            pic.add_css_class("ad-qr");
            bx.append(&pic);
        }
        let alt = gtk::Label::new(None);
        alt.set_markup(&format!(
            "<span size=\"small\">{}</span>\n<span size=\"x-large\" weight=\"heavy\" letter_spacing=\"3000\">{}</span>",
            glib::markup_escape_text(&trf("No camera? Go to {uri} and type:", &[("uri", &uri)])),
            glib::markup_escape_text(code),
        ));
        alt.set_justify(gtk::Justification::Center);
        alt.add_css_class("dim-label");
        bx.append(&alt);
        d.set_extra_child(Some(&bx));
        *self.login_dialog.borrow_mut() = Some(d.clone());
        let m = self.clone();
        ask(&self.nav, d, move |r| {
            let was_open = m.login_dialog.borrow_mut().take().is_some();
            if r == "cancel" && was_open {
                run_async(|| board_call("/api/user/login/cancel", &["POST", "PUT"]), |_| {});
            }
        });
    }

    fn account_clicked(self: &Rc<Self>) {
        match self.signed_in.get() {
            Some(false) => {
                self.act(tr("Asking Autodarts for a sign-in code..."), tr("Enter the code on your phone"), tr("Could not start sign-in. Is the internet on?"), || {
                    board_call("/api/user/login", &["POST", "PUT", "GET"])
                });
            }
            Some(true) => {
                let d = alert(
                    &tr("Sign out of Autodarts?"),
                    &tr("This board stops scoring for this account until someone signs in again."),
                    &[("cancel", &tr("Cancel")), ("out", &tr("Sign out"))],
                    None,
                    Some("out"),
                );
                let m = self.clone();
                ask(&self.nav, d, move |r| {
                    if r == "out" {
                        m.act(tr("Signing out..."), tr("Signed out"), tr("Could not sign out"), || {
                            board_call("/api/user/logout", &["POST", "DELETE", "PUT"])
                        });
                    }
                });
            }
            None => {}
        }
    }

    fn set_toggle(&self, running: bool) {
        if running {
            self.toggle_title.set_text(&tr("Stop scoring"));
            self.toggle_sub.set_text(&tr("Pause the board"));
            self.toggle_icon.set_icon_name(Some("media-playback-stop-symbolic"));
        } else {
            self.toggle_title.set_text(&tr("Start scoring"));
            self.toggle_sub.set_text(&tr("Turn the board back on"));
            self.toggle_icon.set_icon_name(Some("media-playback-start-symbolic"));
        }
    }

    /// Run one board action off the main thread, one at a time, with a toast before and after.
    fn act<F: FnOnce() -> bool + Send + 'static>(self: &Rc<Self>, start: String, ok: String, fail: String, f: F) {
        if self.acting.replace(true) {
            return;
        }
        self.win.show_toast(&start);
        self.btn_restart_board.set_sensitive(false);
        let m = self.clone();
        run_async(f, move |good| {
            m.acting.set(false);
            m.btn_restart_board.set_sensitive(true);
            m.win.show_toast(if good { &ok } else { &fail });
            m.poll();
        });
    }

    fn restart_board(self: &Rc<Self>) {
        self.act(tr("Restarting the board... about 10 seconds"), tr("Board restarted"), tr("Could not restart the board"), || {
            if restart_unit_scoped("autodarts.service", Scope::Auto) {
                return true;
            }
            // not a service here: ask Autodarts itself
            let url = format!("{}/api/restart", board::AUTODARTS_API);
            matches!(crate::core::http::request("POST", &url, None, None, 4.0), Ok((c, _)) if c < 300)
        });
    }

    fn calibrate(self: &Rc<Self>) {
        self.act(
            tr("Calibrating... keep darts out of the board"),
            tr("Calibration started. It takes about a minute."),
            tr("Could not start calibration. Is the board running?"),
            board::calibrate_board,
        );
    }

    fn toggle_scoring(self: &Rc<Self>) {
        match self.running.get() {
            None => self.restart_board(),
            Some(running) => {
                let path = if running { "/api/stop" } else { "/api/start" };
                let (start, ok) = if running { (tr("Pausing the board..."), tr("Scoring paused")) } else { (tr("Starting the board..."), tr("Scoring is back on")) };
                self.act(start, ok, tr("The board did not answer"), move || {
                    board_call(path, &["PUT", "POST"])
                });
            }
        }
    }

    fn latest_version(&self) -> Option<String> {
        let beta = self.installed.borrow().as_deref().is_some_and(is_beta_version);
        self.versions.borrow()[beta as usize].as_ref().and_then(|l| l.first().cloned())
    }

    fn update_update_row(&self) {
        let installed = self.installed.borrow().clone();
        self.update_sub.set_text(&match (self.latest_version(), installed) {
            (Some(l), Some(i)) if l == i => trf("You have the latest ({version})", &[("version", &i)]),
            (Some(l), _) => trf("{version} is ready to install", &[("version", &l)]),
            (None, Some(i)) => trf("Installed: {version}", &[("version", &i)]),
            (None, None) => tr("Install the latest Autodarts"),
        });
    }

    fn update_autodarts(self: &Rc<Self>) {
        let installed = self.installed.borrow().clone();
        let latest = self.latest_version();
        if latest.is_some() && latest == installed {
            self.win.show_toast(&tr("Autodarts is already up to date."));
            return;
        }
        let beta = installed.as_deref().is_some_and(is_beta_version);
        let what = latest.clone().unwrap_or_else(|| tr("the latest version"));
        let d = alert(
            &tr("Update Autodarts?"),
            &trf("Installs {version}. Sign-in and cameras are kept. Scoring stops for about a minute.", &[("version", &what)]),
            &[("cancel", &tr("Cancel")), ("update", &tr("Update"))],
            Some("update"),
            None,
        );
        let m = self.clone();
        ask(&self.nav, d, move |r| {
            if r == "update" {
                m.install(Some((beta, None)));
            }
        });
    }

    /// Both version lists, once per page: a few KB from the index the official installer reads.
    fn fetch_versions(self: &Rc<Self>) {
        if self.fetching.get() || self.versions.borrow().iter().all(|v| v.is_some()) {
            return;
        }
        self.fetching.set(true);
        let m = self.clone();
        run_async(
            || [fetch_autodarts_versions(false), fetch_autodarts_versions(true)],
            move |lists| {
                m.fetching.set(false);
                let mut got = m.versions.borrow_mut();
                for (slot, l) in got.iter_mut().zip(lists) {
                    if l.is_some() {
                        *slot = l;
                    }
                }
                drop(got);
                m.fill_versions();
                m.update_update_row();
            },
        );
    }

    fn selected_beta(&self) -> bool {
        self.track_combo.selected() == 1
    }

    /// The Version dropdown for the selected track: "Latest" first, then every version, the installed one marked.
    fn fill_versions(&self) {
        let beta = self.selected_beta();
        self.track_combo.set_subtitle(&tr(if beta { "The next release, early. Expect rough edges." } else { "The current release" }));
        let installed = self.installed.borrow().clone();
        let list = self.versions.borrow()[beta as usize].clone();
        let mut items = vec![match list.as_ref().and_then(|l| l.first()) {
            Some(v) => trf("Latest ({version})", &[("version", v)]),
            None => tr("Latest"),
        }];
        for v in list.iter().flatten() {
            items.push(if Some(v) == installed.as_ref() { trf("{version} (installed)", &[("version", v)]) } else { v.clone() });
        }
        let refs: Vec<&str> = items.iter().map(|s| s.as_str()).collect();
        self.syncing.set(true);
        self.ver_combo.set_model(Some(&gtk::StringList::new(&refs)));
        self.ver_combo.set_selected(0);
        self.syncing.set(false);
        self.ver_combo.set_subtitle(&match (&list, self.fetching.get()) {
            (Some(_), _) => String::new(),
            (None, true) => tr("Loading the version list..."),
            (None, false) => tr("Version list unavailable: the latest release is installed"),
        });
        self.update_pick();
    }

    /// (beta, Some(version)) as selected; None as the version means the track's latest.
    fn selected(&self) -> (bool, Option<String>) {
        let beta = self.selected_beta();
        let i = self.ver_combo.selected() as usize;
        let v = if i == 0 { None } else { self.versions.borrow()[beta as usize].as_ref().and_then(|l| l.get(i - 1).cloned()) };
        (beta, v)
    }

    fn update_pick(&self) {
        let (beta, v) = self.selected();
        let what = match &v {
            Some(v) => v.clone(),
            None if beta => tr("the latest Beta"),
            None => tr("the latest Stable release"),
        };
        self.row_pick.set_subtitle(&trf("Installs {version}. Sign-in and cameras are kept.", &[("version", &what)]));
    }

    /// The selected version; moving to the beta track asks first, as the download page warns.
    fn install_selected(self: &Rc<Self>) {
        let target = self.selected();
        let on_beta = self.installed.borrow().as_deref().is_some_and(is_beta_version);
        if !target.0 || on_beta {
            self.install(Some(target));
            return;
        }
        let d = alert(
            &tr("Install Autodarts Beta?"),
            &tr("The beta is the next Autodarts release, early. Expect rough edges. You can switch back to Stable here at any time."),
            &[("cancel", &tr("Cancel")), ("beta", &tr("Install Beta"))],
            Some("beta"),
            None,
        );
        let m = self.clone();
        ask(&self.nav, d, move |r| {
            if r == "beta" {
                m.install(Some(target.clone()));
            }
        });
    }

    /// `Some((beta, version))` installs that version (None: the track's latest), `None` uninstalls.
    fn install(self: &Rc<Self>, target: Option<(bool, Option<String>)>) {
        if self.busy.replace(true) {
            return;
        }
        let install = target.is_some();
        self.spinner.set_visible(true);
        self.win.show_toast(&match &target {
            Some((_, Some(v))) => trf("Installing Autodarts {version}...", &[("version", v)]),
            Some((true, None)) => tr("Installing Autodarts Beta..."),
            Some((false, None)) => tr("Installing Autodarts..."),
            None => tr("Uninstalling Autodarts..."),
        });
        // The console goes first: it can hold the API port the new daemon needs
        if let Some(p) = self.child.take() {
            unsafe { libc::kill(p.0, libc::SIGKILL) };
            self.console_active.set(false);
        }
        let m = self.clone();
        run_async(move || match target { Some((beta, v)) => install_autodarts(beta, v.as_deref()), None => uninstall_autodarts() }, move |(ok, msg)| {
            m.busy.set(false);
            m.spinner.set_visible(false);
            m.win.show_toast(&msg);
            m.clone().refresh();
            if install && ok && m.advanced.reveals_child() {
                let m2 = m.clone();
                super::helpers::once(1500, move || m2.spawn_console(true));
            }
        });
    }
}
