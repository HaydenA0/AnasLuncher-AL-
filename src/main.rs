use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use gtk4_layer_shell::{KeyboardMode, Layer, LayerShell};

const APP_ID: &str = "dev.anas.anaslauncher";

/// Two presses of `j`/`k` closer together than this type the letter instead of navigating.
const DOUBLE_TAP_US: i64 = 250_000;

const CSS: &str = "
window {
    background-color: #0d0d0d;
    color: #ffffff;
    border: 1px solid #2a2a2a;
    border-radius: 12px;
}
window * {
    color: #ffffff;
}
scrolledwindow, viewport, list, list row, revealer {
    background: transparent;
}
entry {
    background: transparent;
    border: none;
    box-shadow: none;
    outline: none;
    font-size: 18px;
    padding: 12px 16px;
}
separator {
    background-color: #2a2a2a;
}
list {
    padding: 6px 0;
}
list row {
    padding: 6px 10px;
    margin: 0 6px;
    border-radius: 8px;
}
list row:selected {
    background-color: #262626;
}
";

fn main() -> glib::ExitCode {
    let app = gtk::Application::builder().application_id(APP_ID).build();
    app.connect_startup(|_| load_css());
    app.connect_activate(build_window);
    app.run()
}

fn load_css() {
    let provider = gtk::CssProvider::new();
    provider.load_from_string(CSS);
    gtk::style_context_add_provider_for_display(
        &gdk::Display::default().expect("no display"),
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

/// Launch count and last launch time (unix seconds) per desktop file id,
/// stored as `id\tcount\tlast` lines so most-used apps can sort first.
#[derive(Default)]
struct History(HashMap<String, (u32, i64)>);

impl History {
    fn path() -> PathBuf {
        glib::user_data_dir().join("anaslauncher").join("history")
    }

    fn load() -> Self {
        let Ok(text) = fs::read_to_string(Self::path()) else {
            return Self::default();
        };
        let entries = text
            .lines()
            .filter_map(|line| {
                let mut fields = line.split('\t');
                let id = fields.next()?;
                let count = fields.next()?.parse().ok()?;
                let last = fields.next()?.parse().ok()?;
                Some((id.to_owned(), (count, last)))
            })
            .collect();
        Self(entries)
    }

    fn save(&self) -> io::Result<()> {
        let path = Self::path();
        fs::create_dir_all(path.parent().expect("history path has a parent"))?;
        let text: String = self
            .0
            .iter()
            .map(|(id, (count, last))| format!("{id}\t{count}\t{last}\n"))
            .collect();
        // Write then rename so a crash mid-write can't leave a truncated file.
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, text)?;
        fs::rename(tmp, path)
    }

    fn record(&mut self, id: &str) {
        let now = glib::real_time() / 1_000_000;
        let entry = self.0.entry(id.to_owned()).or_default();
        entry.0 += 1;
        entry.1 = now;
    }

    /// Sort key: most launched first, then most recently launched.
    fn rank(&self, app: &gio::AppInfo) -> Reverse<(u32, i64)> {
        let used = app.id().and_then(|id| self.0.get(id.as_str()).copied());
        Reverse(used.unwrap_or_default())
    }
}

struct Launcher {
    window: gtk::ApplicationWindow,
    entry: gtk::Entry,
    /// Holds the search box; hidden until something is typed.
    search_bar: gtk::Revealer,
    list: gtk::ListBox,
    scroller: gtk::ScrolledWindow,
    entries: Vec<(gio::AppInfo, gtk::ListBoxRow)>,
    /// Last `j`/`k` press and when it happened, for double-tap detection.
    last_tap: Cell<Option<(gdk::Key, i64)>>,
    /// Key currently held down; further presses of it are key repeat, not taps.
    held: Cell<Option<gdk::Key>>,
    history: RefCell<History>,
}

impl Launcher {
    fn visible_rows(&self) -> Vec<&gtk::ListBoxRow> {
        self.entries
            .iter()
            .map(|(_, row)| row)
            .filter(|row| row.is_visible())
            .collect()
    }

    fn apply_filter(&self) {
        let query = self.entry.text().to_lowercase();
        for (app, row) in &self.entries {
            row.set_visible(app.display_name().to_lowercase().contains(&query));
        }
        match self.visible_rows().first() {
            Some(row) => self.select(row),
            None => self.list.unselect_all(),
        }
    }

    fn select(&self, row: &gtk::ListBoxRow) {
        self.list.select_row(Some(row));
        // Keep the selection in view without moving focus away from the search box.
        let adj = self.scroller.vadjustment();
        if let Some(bounds) = row.compute_bounds(&self.list) {
            let (top, bottom) = (bounds.y() as f64, (bounds.y() + bounds.height()) as f64);
            if top < adj.value() {
                adj.set_value(top);
            } else if bottom > adj.value() + adj.page_size() {
                adj.set_value(bottom - adj.page_size());
            }
        }
    }

    fn move_selection(&self, delta: isize) {
        let rows = self.visible_rows();
        if rows.is_empty() {
            return;
        }
        let current = self
            .list
            .selected_row()
            .and_then(|sel| rows.iter().position(|row| **row == sel));
        let next = match current {
            Some(i) => (i as isize + delta).clamp(0, rows.len() as isize - 1) as usize,
            None => 0,
        };
        self.select(rows[next]);
    }

    fn search_focused(&self) -> bool {
        gtk::prelude::GtkWindowExt::focus(&self.window)
            .is_some_and(|w| w.is_ancestor(&self.entry))
    }

    /// Types into the search box, revealing it first if it's hidden.
    fn type_char(&self, c: &str) {
        if !self.search_bar.reveals_child() {
            self.search_bar.set_reveal_child(true);
            self.entry.grab_focus();
        }
        self.entry.delete_selection();
        let mut pos = self.entry.position();
        self.entry.insert_text(c, &mut pos);
        self.entry.set_position(pos);
    }

    /// `j`/`k` navigate; a quick double tap types the letter instead.
    fn nav_key(&self, key: gdk::Key, letter: &str, delta: isize) {
        if self.held.get() == Some(key) {
            self.move_selection(delta);
            return;
        }
        self.held.set(Some(key));

        let now = glib::monotonic_time();
        match self.last_tap.get() {
            Some((prev, at)) if prev == key && now - at < DOUBLE_TAP_US => {
                self.last_tap.set(None);
                self.type_char(letter);
            }
            _ => {
                self.last_tap.set(Some((key, now)));
                self.move_selection(delta);
            }
        }
    }

    fn launch_selected(&self) {
        let Some(selected) = self.list.selected_row() else {
            return;
        };
        let Some((app, _)) = self.entries.iter().find(|(_, row)| *row == selected) else {
            return;
        };
        let ctx = WidgetExt::display(&self.window).app_launch_context();
        match with_silenced_stdio(|| app.launch(&[], Some(&ctx))) {
            Ok(()) => {
                if let Some(id) = app.id() {
                    let mut history = self.history.borrow_mut();
                    history.record(&id);
                    if let Err(err) = history.save() {
                        eprintln!("al: failed to save launch history: {err}");
                    }
                }
            }
            Err(err) => eprintln!("al: failed to launch {}: {err}", app.display_name()),
        }
        self.window.close();
    }
}

/// Runs `f` with stdin/stdout/stderr pointed at /dev/null, so apps it spawns
/// inherit those instead of printing into the terminal `al` was started from.
fn with_silenced_stdio<T>(f: impl FnOnce() -> T) -> T {
    let Ok(devnull) = fs::OpenOptions::new().read(true).write(true).open("/dev/null") else {
        return f();
    };
    let fds = [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO];
    // SAFETY: plain fd juggling on fds we own; every saved fd is restored and closed below.
    unsafe {
        let saved = fds.map(|fd| libc::dup(fd));
        for fd in fds {
            libc::dup2(devnull.as_raw_fd(), fd);
        }
        let result = f();
        for (fd, saved) in fds.into_iter().zip(saved) {
            if saved >= 0 {
                libc::dup2(saved, fd);
                libc::close(saved);
            }
        }
        result
    }
}

fn load_apps(history: &History) -> Vec<gio::AppInfo> {
    let mut apps: Vec<_> = gio::AppInfo::all()
        .into_iter()
        .filter(|app| app.should_show())
        .collect();
    apps.sort_by_cached_key(|app| (history.rank(app), app.display_name().to_lowercase()));
    apps
}

fn app_row(app: &gio::AppInfo) -> gtk::ListBoxRow {
    let hbox = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let icon = match app.icon() {
        Some(icon) => gtk::Image::from_gicon(&icon),
        None => gtk::Image::from_icon_name("application-x-executable"),
    };
    icon.set_pixel_size(32);
    hbox.append(&icon);
    hbox.append(&gtk::Label::new(Some(&app.display_name())));
    gtk::ListBoxRow::builder().child(&hbox).build()
}

fn build_window(app: &gtk::Application) {
    // Running `al` while it's already open just focuses the existing box.
    if let Some(window) = app.active_window() {
        window.present();
        return;
    }

    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("anaslauncher")
        .default_width(700)
        .default_height(420)
        .resizable(false)
        .build();

    // Float above other windows, centered, and grab the keyboard while open.
    window.init_layer_shell();
    window.set_layer(Layer::Overlay);
    window.set_keyboard_mode(KeyboardMode::Exclusive);
    window.set_namespace(Some("anaslauncher"));

    let entry = gtk::Entry::builder()
        .placeholder_text("Search apps…")
        .build();
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::Single);
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        // Still scrolls, just without drawing a scrollbar.
        .vscrollbar_policy(gtk::PolicyType::External)
        .vexpand(true)
        .child(&list)
        .build();

    let history = History::load();
    let entries: Vec<_> = load_apps(&history)
        .into_iter()
        .map(|app| {
            let row = app_row(&app);
            list.append(&row);
            (app, row)
        })
        .collect();

    let search_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    search_box.append(&entry);
    search_box.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    let search_bar = gtk::Revealer::builder()
        .transition_type(gtk::RevealerTransitionType::SlideDown)
        .transition_duration(180)
        .child(&search_box)
        .build();

    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 0);
    vbox.append(&search_bar);
    vbox.append(&scroller);
    window.set_child(Some(&vbox));

    let launcher = Rc::new(Launcher {
        window: window.clone(),
        entry: entry.clone(),
        search_bar,
        list: list.clone(),
        scroller,
        entries,
        last_tap: Cell::new(None),
        held: Cell::new(None),
        history: RefCell::new(history),
    });
    launcher.apply_filter();

    let l = launcher.clone();
    entry.connect_changed(move |entry| {
        // Slide the search box back up once the query is cleared.
        if entry.text().is_empty() {
            l.search_bar.set_reveal_child(false);
        }
        l.apply_filter();
    });

    let l = launcher.clone();
    list.connect_row_activated(move |list, row| {
        list.select_row(Some(row));
        l.launch_selected();
    });

    // Capture phase so we see keys before the search entry does; anything we
    // don't handle falls through to the entry and gets typed.
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let l = launcher.clone();
    keys.connect_key_pressed(move |_, key, _, state| {
        let modified = state.intersects(
            gdk::ModifierType::CONTROL_MASK
                | gdk::ModifierType::ALT_MASK
                | gdk::ModifierType::SUPER_MASK,
        );
        match key {
            gdk::Key::Escape => l.window.close(),
            gdk::Key::Return | gdk::Key::KP_Enter => l.launch_selected(),
            gdk::Key::Down => l.move_selection(1),
            gdk::Key::Up => l.move_selection(-1),
            gdk::Key::j if !modified => l.nav_key(key, "j", 1),
            gdk::Key::k if !modified => l.nav_key(key, "k", -1),
            // The hidden search box can't take focus, so the first character
            // is typed by hand; after that the focused entry handles typing.
            _ if !modified && !l.search_focused() => match key.to_unicode() {
                Some(c) if !c.is_control() => l.type_char(c.encode_utf8(&mut [0; 4])),
                _ => return glib::Propagation::Proceed,
            },
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    let l = launcher.clone();
    keys.connect_key_released(move |_, key, _, _| {
        if l.held.get() == Some(key) {
            l.held.set(None);
        }
    });
    window.add_controller(keys);


    window.present();
}
