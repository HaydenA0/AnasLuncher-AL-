use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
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
label.placeholder {
    color: #888888;
    padding: 24px;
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

/// One row in the list: an app in the default view, or a clipboard entry.
#[derive(Clone)]
enum Item {
    App(gio::AppInfo),
    /// `line` is the raw `cliphist list` line, which `cliphist decode` takes back.
    /// `binary` marks images and other non-text data.
    Clip {
        line: String,
        label: String,
        binary: bool,
    },
}

impl Item {
    fn label(&self) -> String {
        match self {
            Item::App(app) => app.display_name().into(),
            Item::Clip { label, .. } => label.clone(),
        }
    }
}

struct Launcher {
    window: gtk::ApplicationWindow,
    entry: gtk::Entry,
    /// Holds the search box; hidden until something is typed.
    search_bar: gtk::Revealer,
    list: gtk::ListBox,
    scroller: gtk::ScrolledWindow,
    /// All apps, kept so Escape can return from the clipboard view.
    apps: Vec<Item>,
    entries: RefCell<Vec<(Item, gtk::ListBoxRow)>>,
    /// Whether the clipboard history is showing instead of apps.
    clipboard: Cell<bool>,
    /// The row j/k move from. Tracked separately from the selection, which
    /// can span several rows in the clipboard view.
    cursor: RefCell<Option<gtk::ListBoxRow>>,
    /// Where a Shift+J/K range selection started.
    anchor: RefCell<Option<gtk::ListBoxRow>>,
    /// Last `j`/`k`/`v` press and when it happened, for double-tap detection.
    last_tap: Cell<Option<(gdk::Key, i64)>>,
    /// Key currently held down; further presses of it are key repeat, not taps.
    held: Cell<Option<gdk::Key>>,
    history: RefCell<History>,
}

impl Launcher {
    fn visible_rows(&self) -> Vec<gtk::ListBoxRow> {
        self.entries
            .borrow()
            .iter()
            .map(|(_, row)| row)
            .filter(|row| row.is_visible())
            .cloned()
            .collect()
    }

    fn apply_filter(&self) {
        let query = self.entry.text().to_lowercase();
        for (item, row) in self.entries.borrow().iter() {
            row.set_visible(item.label().to_lowercase().contains(&query));
        }
        match self.visible_rows().first() {
            Some(row) => self.select(row),
            None => {
                self.list.unselect_all();
                self.cursor.replace(None);
                self.anchor.replace(None);
            }
        }
    }

    /// Replaces everything in the list with `items`.
    fn set_items(&self, items: Vec<Item>) {
        self.list.remove_all();
        let entries = items
            .into_iter()
            .map(|item| {
                let row = item_row(&item);
                self.list.append(&row);
                (item, row)
            })
            .collect();
        *self.entries.borrow_mut() = entries;
        self.scroller.vadjustment().set_value(0.0);
        self.apply_filter();
    }

    fn open_clipboard(&self) {
        self.clipboard.set(true);
        self.last_tap.set(None);
        self.entry.set_text("");
        self.entry.set_placeholder_text(Some("Search clipboard…"));
        self.list.set_selection_mode(gtk::SelectionMode::Multiple);
        let (items, empty_text) = match load_clips() {
            Ok(items) => (items, "Clipboard history is empty"),
            Err(_) => (Vec::new(), "Install cliphist to see clipboard history"),
        };
        let placeholder = gtk::Label::new(Some(empty_text));
        placeholder.add_css_class("placeholder");
        self.list.set_placeholder(Some(&placeholder));
        self.set_items(items);
    }

    fn close_clipboard(&self) {
        self.clipboard.set(false);
        self.last_tap.set(None);
        self.entry.set_text("");
        self.entry.set_placeholder_text(Some("Search apps…"));
        self.list.set_selection_mode(gtk::SelectionMode::Single);
        self.list.set_placeholder(None::<&gtk::Widget>);
        self.set_items(self.apps.clone());
    }

    /// Selects just `row` and makes it the cursor.
    fn select(&self, row: &gtk::ListBoxRow) {
        self.list.unselect_all();
        self.list.select_row(Some(row));
        self.cursor.replace(Some(row.clone()));
        self.anchor.replace(None);
        self.scroll_to(row);
    }

    /// Keeps `row` in view without moving focus away from the search box.
    fn scroll_to(&self, row: &gtk::ListBoxRow) {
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

    /// The visible rows plus the index `delta` steps from the cursor.
    fn step(&self, delta: isize) -> Option<(Vec<gtk::ListBoxRow>, usize)> {
        let rows = self.visible_rows();
        if rows.is_empty() {
            return None;
        }
        let current = self
            .cursor
            .borrow()
            .as_ref()
            .and_then(|cursor| rows.iter().position(|row| row == cursor));
        let next = match current {
            Some(i) => (i as isize + delta).clamp(0, rows.len() as isize - 1) as usize,
            None => 0,
        };
        Some((rows, next))
    }

    fn move_selection(&self, delta: isize) {
        if let Some((rows, next)) = self.step(delta) {
            self.select(&rows[next]);
        }
    }

    /// Shift+J/K: moves the cursor and selects everything back to the anchor.
    fn extend_selection(&self, delta: isize) {
        let Some((rows, next)) = self.step(delta) else {
            return;
        };
        let anchor = self
            .anchor
            .borrow()
            .clone()
            .or_else(|| self.cursor.borrow().clone())
            .unwrap_or_else(|| rows[next].clone());
        let start = rows.iter().position(|row| *row == anchor).unwrap_or(next);
        self.list.unselect_all();
        for row in &rows[start.min(next)..=start.max(next)] {
            self.list.select_row(Some(row));
        }
        self.scroll_to(&rows[next]);
        self.cursor.replace(Some(rows[next].clone()));
        self.anchor.replace(Some(anchor));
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

    /// `v` types normally; a quick double tap opens the clipboard history.
    fn clipboard_key(&self) {
        let key = gdk::Key::v;
        let repeat = self.held.get() == Some(key);
        self.held.set(Some(key));

        let now = glib::monotonic_time();
        match self.last_tap.get() {
            Some((prev, at)) if !repeat && prev == key && now - at < DOUBLE_TAP_US => {
                // Opening the clipboard clears the search, so the first `v` goes too.
                self.open_clipboard();
            }
            _ => {
                if !repeat {
                    self.last_tap.set(Some((key, now)));
                }
                self.type_char("v");
            }
        }
    }

    /// Launches the selected app, or copies the selected clipboard entries.
    fn activate_selected(&self) {
        let selected: Vec<Item> = self
            .entries
            .borrow()
            .iter()
            .filter(|(_, row)| row.is_visible() && row.is_selected())
            .map(|(item, _)| item.clone())
            .collect();
        match selected.as_slice() {
            [] => return,
            [Item::App(app)] => self.launch(app),
            clips => {
                if let Err(err) = copy_clips(clips) {
                    eprintln!("al: failed to copy clipboard entries: {err}");
                }
            }
        }
        self.window.close();
    }

    fn launch(&self, app: &gio::AppInfo) {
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
    }
}

/// How cliphist previews non-text entries, e.g. `[[ binary data 40 KiB png 800x600 ]]`.
const BINARY_PREFIX: &str = "[[ binary data ";

/// Reads the clipboard history from cliphist, newest first.
fn load_clips() -> io::Result<Vec<Item>> {
    let output = Command::new("cliphist")
        .arg("list")
        .stderr(Stdio::null())
        .output()?;
    let items = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let (_, preview) = line.split_once('\t')?;
            Some(Item::Clip {
                line: line.to_owned(),
                label: clip_label(preview),
                binary: preview.starts_with(BINARY_PREFIX),
            })
        })
        .collect();
    Ok(items)
}

/// Turns a cliphist preview into a one-line label. Images (which cliphist shows
/// as `[[ binary data 40 KiB png 800x600 ]]`) get a short description instead.
fn clip_label(preview: &str) -> String {
    if let Some(info) = preview
        .strip_prefix(BINARY_PREFIX)
        .and_then(|rest| rest.strip_suffix(" ]]"))
    {
        return match info.split_whitespace().collect::<Vec<_>>()[..] {
            [size, unit, format, dims] => format!("Image: {format} {dims} ({size} {unit})"),
            _ => format!("Binary data ({info})"),
        };
    }
    preview.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Puts clipboard entries back on the clipboard. A single entry is copied as
/// is (images included); several are joined into one text, oldest first,
/// skipping images since they can't be mixed with text.
fn copy_clips(clips: &[Item]) -> io::Result<()> {
    let lines: Vec<(&str, bool)> = clips
        .iter()
        .filter_map(|item| match item {
            Item::Clip { line, binary, .. } => Some((line.as_str(), *binary)),
            Item::App(_) => None,
        })
        .collect();
    let data = match lines.as_slice() {
        [] => return Ok(()),
        [(line, _)] => decode_clip(line)?,
        many => {
            let texts = many
                .iter()
                .rev()
                .filter(|(_, binary)| !binary)
                .map(|(line, _)| {
                    let text = String::from_utf8_lossy(&decode_clip(line)?).into_owned();
                    Ok(text.trim_end_matches('\n').to_owned())
                })
                .collect::<io::Result<Vec<_>>>()?;
            if texts.is_empty() {
                return Ok(());
            }
            texts.join("\n").into_bytes()
        }
    };
    pipe_to("wl-copy", &[], &data).map(drop)
}

/// The original contents of a `cliphist list` line.
fn decode_clip(line: &str) -> io::Result<Vec<u8>> {
    pipe_to("cliphist", &["decode"], format!("{line}\n").as_bytes())
}

/// Runs `program` with `input` on stdin and returns its stdout.
fn pipe_to(program: &str, args: &[&str], input: &[u8]) -> io::Result<Vec<u8>> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    // Write from another thread so a child filling its stdout pipe can't deadlock us.
    let input = input.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child.wait_with_output()?;
    writer.join().expect("stdin writer panicked")?;
    if !output.status.success() {
        return Err(io::Error::other(format!("{program} exited with {}", output.status)));
    }
    Ok(output.stdout)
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

fn item_row(item: &Item) -> gtk::ListBoxRow {
    match item {
        Item::App(app) => app_row(app),
        Item::Clip { label, .. } => clip_row(label),
    }
}

fn clip_row(label: &str) -> gtk::ListBoxRow {
    let label = gtk::Label::builder()
        .label(label)
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .single_line_mode(true)
        .build();
    gtk::ListBoxRow::builder().child(&label).build()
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
    let apps: Vec<_> = load_apps(&history).into_iter().map(Item::App).collect();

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
        apps: apps.clone(),
        entries: RefCell::new(Vec::new()),
        clipboard: Cell::new(false),
        cursor: RefCell::new(None),
        anchor: RefCell::new(None),
        last_tap: Cell::new(None),
        held: Cell::new(None),
        history: RefCell::new(history),
    });
    launcher.set_items(apps);

    let l = launcher.clone();
    entry.connect_changed(move |entry| {
        // Slide the search box back up once the query is cleared.
        if entry.text().is_empty() {
            l.search_bar.set_reveal_child(false);
        }
        l.apply_filter();
    });

    let l = launcher.clone();
    list.connect_row_activated(move |_, row| {
        l.select(row);
        l.activate_selected();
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
            gdk::Key::Escape if l.clipboard.get() => l.close_clipboard(),
            gdk::Key::Escape => l.window.close(),
            gdk::Key::Return | gdk::Key::KP_Enter => l.activate_selected(),
            gdk::Key::Down => l.move_selection(1),
            gdk::Key::Up => l.move_selection(-1),
            gdk::Key::j if !modified => l.nav_key(key, "j", 1),
            gdk::Key::k if !modified => l.nav_key(key, "k", -1),
            gdk::Key::J if !modified && l.clipboard.get() => l.extend_selection(1),
            gdk::Key::K if !modified && l.clipboard.get() => l.extend_selection(-1),
            gdk::Key::v if !modified && !l.clipboard.get() => l.clipboard_key(),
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
