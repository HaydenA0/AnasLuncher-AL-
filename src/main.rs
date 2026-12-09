use std::cell::{Cell, OnceCell, RefCell};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use gtk4_layer_shell::{KeyboardMode, Layer, LayerShell};

const APP_ID: &str = "dev.anas.anaslauncher";
/// D-Bus object path GApplication exports for `APP_ID`.
const APP_PATH: &str = "/dev/anas/anaslauncher";

/// Two presses of `v` closer together than this open the clipboard instead of typing.
const DOUBLE_TAP_US: i64 = 250_000;

/// Frosted glass: a dark translucent tint over what's behind the box. SwayFX
/// does the blur (`layer_effects "anaslauncher" "blur enable; ..."`) and the
/// contrast boost (`blur_contrast`).
const CSS: &str = "
window {
    background-color: rgba(0, 0, 0, 0.38);
    color: #ffffff;
    border: 1px solid rgba(255, 255, 255, 0.12);
    border-radius: 12px;
}
window * {
    color: #ffffff;
    text-shadow: 0 1px 2px rgba(0, 0, 0, 0.35);
}
scrolledwindow, viewport, list, list row, revealer {
    background: transparent;
}
entry {
    background: transparent;
    border: none;
    box-shadow: none;
    outline: none;
    font-size: 1.3em;
    padding: 12px 16px;
}
separator {
    background-color: rgba(255, 255, 255, 0.10);
}
list {
    padding: 6px 0;
}
list row {
    padding: 6px 10px;
    margin: 0 6px;
    border-radius: 8px;
}
label.setting-value {
    color: rgba(255, 255, 255, 0.65);
}
label.placeholder {
    color: rgba(255, 255, 255, 0.65);
    padding: 24px;
}
.preview {
    padding: 16px;
}
label.preview-message {
    color: rgba(255, 255, 255, 0.65);
}
list row:selected {
    background-color: rgba(255, 255, 255, 0.14);
}
";

/// `al` toggles the launcher, `al --daemon` runs the background instance that
/// owns the window, and `al --quit` stops it.
///
/// The daemon keeps GTK and the window alive between uses, so opening only
/// has to show an already-built window instead of starting GTK from scratch.
fn main() -> glib::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--daemon") => run_daemon(args.iter().any(|arg| arg == "--open")),
        Some("--quit") => {
            quit_daemon();
            glib::ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("al: unknown option {other} (expected --daemon or --quit)");
            glib::ExitCode::FAILURE
        }
        None => toggle(),
    }
}

/// Asks the daemon to show or hide the launcher, starting it if it isn't running.
fn toggle() -> glib::ExitCode {
    if call_daemon("Activate", &(platform_data(),).to_variant()).is_ok() {
        return glib::ExitCode::SUCCESS;
    }
    let Ok(exe) = std::env::current_exe() else {
        eprintln!("al: can't find my own executable to start the daemon");
        return glib::ExitCode::FAILURE;
    };
    let mut daemon = Command::new(exe);
    daemon
        .args(["--daemon", "--open"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe; it detaches the daemon from this
    // terminal so closing the terminal doesn't take the launcher with it.
    unsafe {
        daemon.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    match daemon.spawn() {
        Ok(_) => glib::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("al: failed to start the daemon: {err}");
            glib::ExitCode::FAILURE
        }
    }
}

/// Calls a method of the daemon's `org.freedesktop.Application` interface
/// directly over D-Bus, which is much faster than starting GTK to do it.
fn call_daemon(method: &str, args: &glib::Variant) -> Result<glib::Variant, glib::Error> {
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)?;
    bus.call_sync(
        Some(APP_ID),
        APP_PATH,
        "org.freedesktop.Application",
        method,
        Some(args),
        None,
        gio::DBusCallFlags::NO_AUTO_START,
        -1,
        gio::Cancellable::NONE,
    )
}

/// Stops the daemon and waits (up to 2s) for it to exit, so a new one can
/// start right after without finding the old one still there.
fn quit_daemon() {
    let args = ("quit", Vec::<glib::Variant>::new(), platform_data()).to_variant();
    if call_daemon("ActivateAction", &args).is_err() {
        return; // Not running.
    }
    let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) else {
        return;
    };
    for _ in 0..200 {
        let running = bus
            .call_sync(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "NameHasOwner",
                Some(&(APP_ID,).to_variant()),
                Some(glib::VariantTy::new("(b)").expect("valid type")),
                gio::DBusCallFlags::NONE,
                -1,
                gio::Cancellable::NONE,
            )
            .is_ok_and(|reply| reply.get::<(bool,)>() == Some((true,)));
        if !running {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn platform_data() -> HashMap<String, glib::Variant> {
    HashMap::new()
}

/// Runs the instance that owns the window. With `open`, shows it right away.
fn run_daemon(open: bool) -> glib::ExitCode {
    let app = gtk::Application::builder().application_id(APP_ID).build();
    let launcher: Rc<OnceCell<Rc<Launcher>>> = Rc::default();

    let quit = gio::SimpleAction::new("quit", None);
    quit.connect_activate(glib::clone!(
        #[weak]
        app,
        move |_, _| app.quit()
    ));
    app.add_action(&quit);

    let l = launcher.clone();
    app.connect_startup(move |app| {
        load_css();
        // Stay alive with no window showing; that's the point of the daemon.
        std::mem::forget(app.hold());
        let launcher = build_launcher(app);
        // Set up the renderer now so the first open is as fast as the rest.
        WidgetExt::realize(&launcher.window);
        let _ = l.set(launcher);
    });

    // GApplication activates the first instance once on startup; only open
    // then if asked to. Every later activation is a toggle from `al`.
    let first = Cell::new(true);
    app.connect_activate(move |_| {
        let Some(launcher) = launcher.get() else {
            return;
        };
        if first.replace(false) && !open {
            return;
        }
        launcher.toggle();
    });

    // A second daemon just activates the first one, so drop our own flags.
    app.run_with_args(&["al"])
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
        let text: String = self
            .0
            .iter()
            .map(|(id, (count, last))| format!("{id}\t{count}\t{last}\n"))
            .collect();
        write_atomic(&Self::path(), &text)
    }

    fn record(&mut self, id: &str) {
        let now = glib::real_time() / 1_000_000;
        let entry = self.0.entry(id.to_owned()).or_default();
        entry.0 += 1;
        entry.1 = now;
    }

    /// Sort key: most launched first, then most recently launched.
    fn rank(&self, id: Option<&str>) -> Reverse<(u32, i64)> {
        let used = id.and_then(|id| self.0.get(id).copied());
        Reverse(used.unwrap_or_default())
    }
}

/// Writes via a temp file and rename so a crash mid-write can't leave a truncated file.
fn write_atomic(path: &std::path::Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text)?;
    fs::rename(tmp, path)
}

/// User settings, stored as `key = value` lines. `None` means use the system default.
#[derive(Default)]
struct Config {
    font: Option<String>,
    font_size: Option<u32>,
}

impl Config {
    fn path() -> PathBuf {
        glib::user_config_dir().join("anaslauncher").join("config")
    }

    fn load() -> Self {
        let mut config = Self::default();
        let Ok(text) = fs::read_to_string(Self::path()) else {
            return config;
        };
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "font" if !value.is_empty() => config.font = Some(value.to_owned()),
                "font_size" => config.font_size = value.parse().ok(),
                _ => {}
            }
        }
        config
    }

    fn save(&self) -> io::Result<()> {
        let mut text = String::new();
        if let Some(font) = &self.font {
            text += &format!("font = {font}\n");
        }
        if let Some(size) = self.font_size {
            text += &format!("font_size = {size}\n");
        }
        write_atomic(&Self::path(), &text)
    }
}

/// CSS that sets the launcher's font; empty when both are left at the default.
fn font_css(font: Option<&str>, size: Option<u32>) -> String {
    let mut rules = String::new();
    if let Some(font) = font {
        let font = font.replace(['"', '\\'], "");
        rules += &format!("font-family: \"{font}\";");
    }
    if let Some(size) = size {
        rules += &format!("font-size: {size}pt;");
    }
    if rules.is_empty() {
        rules
    } else {
        format!("window {{ {rules} }}")
    }
}

/// The desktop's font size in points, used until a size is chosen.
fn system_font_size() -> u32 {
    gtk::Settings::default()
        .and_then(|settings| settings.gtk_font_name())
        .map(|name| gtk::pango::FontDescription::from_string(&name).size() / gtk::pango::SCALE)
        .filter(|size| *size > 0)
        .map_or(11, |size| size as u32)
}

/// Size of the launcher box; the clipboard view adds a preview pane as wide again.
const WIDTH: i32 = 700;
const HEIGHT: i32 = 420;

/// Preview text is cut off after this many characters, to keep huge pastes snappy.
const PREVIEW_TEXT_LIMIT: usize = 20_000;

/// Smallest and largest font size the arrow keys go to.
const FONT_SIZES: (u32, u32) = (6, 40);

/// Id used to rank the Settings entry by launch history like a real app.
const SETTINGS_ID: &str = "anaslauncher:settings";

/// One row in the list.
#[derive(Clone)]
enum Item {
    App(gio::AppInfo),
    /// The launcher's own Settings entry in the app list.
    OpenSettings,
    /// Rows of the settings view.
    FontSetting,
    FontSizeSetting,
    /// A choice in the font list; `None` is the system default.
    Font(Option<String>),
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
            Item::OpenSettings => "Settings".into(),
            Item::FontSetting => "Font".into(),
            Item::FontSizeSetting => "Font size".into(),
            Item::Font(font) => font.clone().unwrap_or_else(|| "Default".into()),
            Item::Clip { label, .. } => label.clone(),
        }
    }

    /// History id, for sorting the app list.
    fn id(&self) -> Option<String> {
        match self {
            Item::App(app) => app.id().map(Into::into),
            Item::OpenSettings => Some(SETTINGS_ID.into()),
            _ => None,
        }
    }
}

/// What the list is currently showing.
#[derive(Clone, Copy, PartialEq)]
enum View {
    Apps,
    Clipboard,
    Settings,
    Fonts,
}

/// What the clipboard preview pane shows for one entry.
#[derive(Clone)]
enum Preview {
    Image(gdk::Texture),
    Text(String),
    /// Couldn't be shown (e.g. non-image binary data); the message says why.
    Message(String),
}

/// The right-hand pane of the clipboard view: the full image or text of the
/// entry under the cursor. Entries are decoded off the main thread and cached
/// until the launcher hides, so moving through the list stays smooth.
#[derive(Clone)]
struct PreviewPane {
    /// Slides the pane in from the left, widening the launcher as it goes.
    root: gtk::Revealer,
    stack: gtk::Stack,
    picture: gtk::Picture,
    text: gtk::Label,
    message: gtk::Label,
    /// Bumped on every request so a slow decode can't overwrite a newer one.
    generation: Rc<Cell<u64>>,
    cache: Rc<RefCell<HashMap<String, Preview>>>,
}

impl PreviewPane {
    fn new() -> Self {
        // Scrolled windows that don't propagate their child's size keep a big
        // image or long text from stretching the launcher.
        let bounded = |child: &gtk::Widget| {
            gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .vscrollbar_policy(gtk::PolicyType::External)
                .hexpand(true)
                .vexpand(true)
                .child(child)
                .build()
        };
        let picture = gtk::Picture::builder()
            .content_fit(gtk::ContentFit::Contain)
            .can_shrink(true)
            .build();
        let text = gtk::Label::builder()
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .xalign(0.0)
            .yalign(0.0)
            .build();
        let message = gtk::Label::new(None);
        message.add_css_class("preview-message");

        let stack = gtk::Stack::new();
        stack.add_named(&bounded(picture.upcast_ref()), Some("image"));
        stack.add_named(&bounded(text.upcast_ref()), Some("text"));
        stack.add_named(&message, Some("message"));

        let pane = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        pane.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        stack.add_css_class("preview");
        stack.set_size_request(WIDTH, -1);
        pane.append(&stack);
        let root = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideRight)
            .transition_duration(180)
            .child(&pane)
            .build();

        Self {
            root,
            stack,
            picture,
            text,
            message,
            generation: Rc::default(),
            cache: Rc::default(),
        }
    }

    fn set(&self, preview: &Preview) {
        match preview {
            Preview::Image(texture) => {
                self.picture.set_paintable(Some(texture));
                self.stack.set_visible_child_name("image");
            }
            Preview::Text(text) => {
                self.text.set_text(text);
                self.stack.set_visible_child_name("text");
            }
            Preview::Message(message) => {
                self.message.set_text(message);
                self.stack.set_visible_child_name("message");
            }
        }
    }

    fn clear(&self) {
        self.generation.set(self.generation.get() + 1);
        self.picture.set_paintable(None::<&gdk::Paintable>);
        self.text.set_text("");
        self.message.set_text("");
        self.stack.set_visible_child_name("message");
    }

    /// Shows the cliphist entry `line`, decoding it in the background if needed.
    fn show_clip(&self, line: &str, binary: bool) {
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        if let Some(preview) = self.cache.borrow().get(line) {
            self.set(preview);
            return;
        }
        // Blank rather than leaving the previous entry up while this one loads.
        self.set(&Preview::Message(String::new()));

        let pane = self.clone();
        let line = line.to_owned();
        glib::spawn_future_local(async move {
            let decode_line = line.clone();
            let preview = gio::spawn_blocking(move || load_preview(&decode_line, binary))
                .await
                .unwrap_or_else(|_| Preview::Message("Couldn't load this entry".into()));
            pane.cache.borrow_mut().insert(line, preview.clone());
            if pane.generation.get() == generation {
                pane.set(&preview);
            }
        });
    }
}

/// Decodes a clipboard entry for the preview pane. Runs on a worker thread.
fn load_preview(line: &str, binary: bool) -> Preview {
    let bytes = match decode_clip(line) {
        Ok(bytes) => bytes,
        Err(_) => return Preview::Message("Couldn't load this entry".into()),
    };
    if binary {
        return match gdk::Texture::from_bytes(&glib::Bytes::from_owned(bytes)) {
            Ok(texture) => Preview::Image(texture),
            Err(_) => Preview::Message("No preview for this kind of data".into()),
        };
    }
    let text = String::from_utf8_lossy(&bytes);
    match text.char_indices().nth(PREVIEW_TEXT_LIMIT) {
        Some((cut, _)) => Preview::Text(format!("{}…", &text[..cut])),
        None => Preview::Text(text.into_owned()),
    }
}

struct Launcher {
    window: gtk::ApplicationWindow,
    entry: gtk::Entry,
    /// Holds the search box; hidden until something is typed.
    search_bar: gtk::Revealer,
    list: gtk::ListBox,
    scroller: gtk::ScrolledWindow,
    /// All apps, kept so Escape can return to them from the other views.
    /// Reloaded each time the launcher is hidden, to pick up new installs.
    apps: RefCell<Vec<Item>>,
    entries: RefCell<Vec<(Item, gtk::ListBoxRow)>>,
    view: Cell<View>,
    /// The row the arrow keys move from. Tracked separately from the selection, which
    /// can span several rows in the clipboard view.
    cursor: RefCell<Option<gtk::ListBoxRow>>,
    /// Where a Shift+Up/Down range selection started.
    anchor: RefCell<Option<gtk::ListBoxRow>>,
    /// Last `v` press and when it happened, for double-tap detection.
    last_tap: Cell<Option<(gdk::Key, i64)>>,
    /// Key currently held down; further presses of it are key repeat, not taps.
    held: Cell<Option<gdk::Key>>,
    history: RefCell<History>,
    config: RefCell<Config>,
    /// Holds the CSS from `font_css`, reloaded whenever the font changes.
    font_provider: gtk::CssProvider,
    preview: PreviewPane,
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
                self.preview.clear();
            }
        }
    }

    /// Replaces everything in the list with `items`.
    fn set_items(&self, items: Vec<Item>) {
        self.list.remove_all();
        let entries = items
            .into_iter()
            .map(|item| {
                let row = item_row(&item, &self.config.borrow());
                self.list.append(&row);
                (item, row)
            })
            .collect();
        *self.entries.borrow_mut() = entries;
        self.scroller.vadjustment().set_value(0.0);
        self.apply_filter();
    }

    /// Switches the list to `view`, clearing the search.
    fn show(&self, view: View) {
        self.view.set(view);
        self.last_tap.set(None);
        self.entry.set_text("");
        // Only the clipboard lets several entries be picked at once.
        self.list.set_selection_mode(match view {
            View::Clipboard => gtk::SelectionMode::Multiple,
            _ => gtk::SelectionMode::Single,
        });
        self.list.set_placeholder(None::<&gtk::Widget>);
        // The clipboard view is twice as wide, with the preview on the right.
        self.preview.clear();
        self.preview.root.set_reveal_child(view == View::Clipboard);
        let (search_hint, items) = match view {
            View::Apps => ("Search apps…", self.apps.borrow().clone()),
            View::Clipboard => {
                let (items, empty_text) = match load_clips() {
                    Ok(items) => (items, "Clipboard history is empty"),
                    Err(_) => (Vec::new(), "Install cliphist to see clipboard history"),
                };
                let placeholder = gtk::Label::new(Some(empty_text));
                placeholder.add_css_class("placeholder");
                self.list.set_placeholder(Some(&placeholder));
                ("Search clipboard…", items)
            }
            View::Settings => (
                "Search settings…",
                vec![Item::FontSetting, Item::FontSizeSetting],
            ),
            View::Fonts => ("Search fonts…", self.font_items()),
        };
        self.entry.set_placeholder_text(Some(search_hint));
        self.set_items(items);
    }

    /// "Default" followed by every installed font family, A–Z.
    fn font_items(&self) -> Vec<Item> {
        let mut families: Vec<String> = self
            .window
            .pango_context()
            .list_families()
            .iter()
            .map(|family| family.name().into())
            .collect();
        families.sort_by_cached_key(|name| name.to_lowercase());
        families.dedup();
        std::iter::once(Item::Font(None))
            .chain(families.into_iter().map(|name| Item::Font(Some(name))))
            .collect()
    }

    fn show_settings(&self, focus: Item) {
        self.show(View::Settings);
        self.select_item(|item| std::mem::discriminant(item) == std::mem::discriminant(&focus));
    }

    fn show_fonts(&self) {
        self.show(View::Fonts);
        let current = self.config.borrow().font.clone();
        self.select_item(|item| matches!(item, Item::Font(font) if *font == current));
    }

    fn select_item(&self, matches: impl Fn(&Item) -> bool) {
        let row = self
            .entries
            .borrow()
            .iter()
            .find(|(item, row)| row.is_visible() && matches(item))
            .map(|(_, row)| row.clone());
        if let Some(row) = row {
            self.select(&row);
        }
    }

    fn item_at(&self, row: &gtk::ListBoxRow) -> Option<Item> {
        self.entries
            .borrow()
            .iter()
            .find(|(_, r)| r == row)
            .map(|(item, _)| item.clone())
    }

    /// Applies the saved font settings to the launcher.
    fn apply_font(&self) {
        let config = self.config.borrow();
        self.font_provider
            .load_from_string(&font_css(config.font.as_deref(), config.font_size));
    }

    fn save_config(&self) {
        if let Err(err) = self.config.borrow().save() {
            eprintln!("al: failed to save settings: {err}");
        }
        self.apply_font();
    }

    fn set_font(&self, font: Option<String>) {
        self.config.borrow_mut().font = font;
        self.save_config();
        self.show_settings(Item::FontSetting);
    }

    /// Left/Right on the Font size row.
    fn adjust_font_size(&self, delta: i32) {
        {
            let mut config = self.config.borrow_mut();
            let size = config.font_size.unwrap_or_else(system_font_size) as i32;
            let (min, max) = FONT_SIZES;
            config.font_size = Some((size + delta).clamp(min as i32, max as i32) as u32);
        }
        self.save_config();
        self.show_settings(Item::FontSizeSetting);
    }

    /// Selects just `row` and makes it the cursor.
    fn select(&self, row: &gtk::ListBoxRow) {
        self.list.unselect_all();
        self.list.select_row(Some(row));
        self.cursor.replace(Some(row.clone()));
        self.anchor.replace(None);
        self.scroll_to(row);
        match (self.view.get(), self.item_at(row)) {
            // Preview the font under the cursor on the whole launcher.
            (View::Fonts, Some(Item::Font(font))) => {
                let size = self.config.borrow().font_size;
                self.font_provider.load_from_string(&font_css(font.as_deref(), size));
            }
            (View::Clipboard, Some(Item::Clip { line, binary, .. })) => {
                self.preview.show_clip(&line, binary);
            }
            _ => {}
        }
    }

    /// Keeps `row` in view without moving focus away from the search box.
    fn scroll_to(&self, row: &gtk::ListBoxRow) {
        if scroll_into_view(&self.scroller, &self.list, row) {
            return;
        }
        // Rows just added have no size until the next layout; retry each frame until then.
        let (scroller, list) = (self.scroller.clone(), self.list.clone());
        row.add_tick_callback(move |row, _| {
            if scroll_into_view(&scroller, &list, row) {
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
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

    /// Shift+Up/Down: moves the cursor and selects everything back to the anchor.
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
        if let Some(Item::Clip { line, binary, .. }) = self.item_at(&rows[next]) {
            self.preview.show_clip(&line, binary);
        }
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

    /// `v` types normally; a quick double tap opens the clipboard history.
    fn clipboard_key(&self) {
        let key = gdk::Key::v;
        let repeat = self.held.get() == Some(key);
        self.held.set(Some(key));

        let now = glib::monotonic_time();
        match self.last_tap.get() {
            Some((prev, at)) if !repeat && prev == key && now - at < DOUBLE_TAP_US => {
                // Opening the clipboard clears the search, so the first `v` goes too.
                self.show(View::Clipboard);
            }
            _ => {
                if !repeat {
                    self.last_tap.set(Some((key, now)));
                }
                self.type_char("v");
            }
        }
    }

    /// Enter: launches an app, copies clipboard entries, or acts on a settings row.
    fn activate_selected(&self) {
        let selected: Vec<Item> = self
            .entries
            .borrow()
            .iter()
            .filter(|(_, row)| row.is_visible() && row.is_selected())
            .map(|(item, _)| item.clone())
            .collect();
        match selected.as_slice() {
            [] | [Item::FontSizeSetting] => {}
            [Item::App(app)] => {
                self.launch(app);
                self.hide();
            }
            [Item::OpenSettings] => self.show(View::Settings),
            [Item::FontSetting] => self.show_fonts(),
            [Item::Font(font)] => self.set_font(font.clone()),
            clips => {
                if let Err(err) = copy_clips(clips) {
                    eprintln!("al: failed to copy clipboard entries: {err}");
                }
                self.hide();
            }
        }
    }

    /// Escape steps back one view, and closes the launcher from the app list.
    fn back(&self) {
        match self.view.get() {
            View::Apps => self.hide(),
            // With several clipboard entries picked, Escape just drops back to one.
            View::Clipboard if self.list.selected_rows().len() > 1 => {
                // Clone first: `select` updates the cursor, so the borrow must end here.
                let cursor = self.cursor.borrow().clone();
                if let Some(cursor) = cursor {
                    self.select(&cursor);
                }
            }
            View::Clipboard | View::Settings => self.show(View::Apps),
            View::Fonts => {
                // Drop the preview and go back to the saved font.
                self.apply_font();
                self.show_settings(Item::FontSetting);
            }
        }
    }

    fn toggle(&self) {
        if self.window.is_visible() {
            self.hide();
        } else {
            self.window.present();
        }
    }

    /// Hides the window and resets it to a fresh app list while it's out of sight,
    /// so the next open shows up instantly and clean.
    fn hide(&self) {
        self.window.set_visible(false);
        // Drop the surface too. Re-showing a merely hidden layer-shell window
        // leaves GDK's frame clock stuck, and then key presses never arrive.
        // Recreating it is cheap since the renderer stays alive.
        WidgetExt::unrealize(&self.window);
        // Undo any font preview left over from the font list.
        self.apply_font();
        *self.apps.borrow_mut() = load_apps(&self.history.borrow());
        self.preview.cache.borrow_mut().clear();
        self.show(View::Apps);
        // Collapse these now rather than animating them on the next open.
        collapse_now(&self.search_bar);
        collapse_now(&self.preview.root);
    }

    fn cursor_item(&self) -> Option<Item> {
        let cursor = self.cursor.borrow().clone()?;
        self.item_at(&cursor)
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

fn collapse_now(revealer: &gtk::Revealer) {
    let transition = revealer.transition_type();
    revealer.set_transition_type(gtk::RevealerTransitionType::None);
    revealer.set_reveal_child(false);
    revealer.set_transition_type(transition);
}

/// Scrolls so `row` is visible; false if it hasn't been laid out yet.
fn scroll_into_view(scroller: &gtk::ScrolledWindow, list: &gtk::ListBox, row: &gtk::ListBoxRow) -> bool {
    if row.height() == 0 {
        return false;
    }
    let Some(bounds) = row.compute_bounds(list) else {
        return false;
    };
    let adj = scroller.vadjustment();
    let (top, bottom) = (bounds.y() as f64, (bounds.y() + bounds.height()) as f64);
    if top < adj.value() {
        adj.set_value(top);
    } else if bottom > adj.value() + adj.page_size() {
        adj.set_value(bottom - adj.page_size());
    }
    true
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
            _ => None,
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

/// Installed apps plus the Settings entry, most used first, then A–Z.
fn load_apps(history: &History) -> Vec<Item> {
    let mut apps: Vec<_> = gio::AppInfo::all()
        .into_iter()
        .filter(|app| app.should_show())
        .map(Item::App)
        .chain([Item::OpenSettings])
        .collect();
    apps.sort_by_cached_key(|item| (history.rank(item.id().as_deref()), item.label().to_lowercase()));
    apps
}

fn item_row(item: &Item, config: &Config) -> gtk::ListBoxRow {
    match item {
        Item::App(app) => {
            let icon = match app.icon() {
                Some(icon) => gtk::Image::from_gicon(&icon),
                None => gtk::Image::from_icon_name("application-x-executable"),
            };
            icon_row(icon, &app.display_name())
        }
        Item::OpenSettings => icon_row(gtk::Image::from_icon_name("preferences-system"), "Settings"),
        Item::FontSetting => {
            let font = config.font.as_deref().unwrap_or("Default");
            setting_row("Font", &format!("{font}  ›"))
        }
        Item::FontSizeSetting => {
            let size = match config.font_size {
                Some(size) => size.to_string(),
                None => format!("Default ({})", system_font_size()),
            };
            setting_row("Font size", &format!("‹  {size}  ›"))
        }
        Item::Font(_) | Item::Clip { .. } => text_row(&item.label()),
    }
}

/// A settings row: name on the left, current value dimmed on the right.
fn setting_row(name: &str, value: &str) -> gtk::ListBoxRow {
    let hbox = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let name = gtk::Label::builder().label(name).xalign(0.0).hexpand(true).build();
    let value = gtk::Label::new(Some(value));
    value.add_css_class("setting-value");
    hbox.append(&name);
    hbox.append(&value);
    gtk::ListBoxRow::builder().child(&hbox).build()
}

fn text_row(label: &str) -> gtk::ListBoxRow {
    let label = gtk::Label::builder()
        .label(label)
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .single_line_mode(true)
        .build();
    gtk::ListBoxRow::builder().child(&label).build()
}

fn icon_row(icon: gtk::Image, label: &str) -> gtk::ListBoxRow {
    let hbox = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    icon.set_pixel_size(32);
    hbox.append(&icon);
    hbox.append(&gtk::Label::new(Some(label)));
    gtk::ListBoxRow::builder().child(&hbox).build()
}

/// Builds the (hidden) launcher window and wires up its keys.
fn build_launcher(app: &gtk::Application) -> Rc<Launcher> {
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("anaslauncher")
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
    let apps = load_apps(&history);
    let font_provider = gtk::CssProvider::new();
    // Above the base CSS so the chosen font wins.
    gtk::style_context_add_provider_for_display(
        &WidgetExt::display(&window),
        &font_provider,
        gtk::STYLE_PROVIDER_PRIORITY_USER,
    );

    let search_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    search_box.append(&entry);
    search_box.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    let search_bar = gtk::Revealer::builder()
        .transition_type(gtk::RevealerTransitionType::SlideDown)
        .transition_duration(180)
        .child(&search_box)
        .build();

    // The window isn't resizable, so it sizes itself to this: the launcher
    // box, plus the preview pane when that's showing.
    let launcher_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    launcher_box.set_size_request(WIDTH, HEIGHT);
    launcher_box.append(&search_bar);
    launcher_box.append(&scroller);
    let preview = PreviewPane::new();
    let hbox = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    hbox.append(&launcher_box);
    hbox.append(&preview.root);
    window.set_child(Some(&hbox));

    let launcher = Rc::new(Launcher {
        window: window.clone(),
        entry: entry.clone(),
        search_bar,
        list: list.clone(),
        scroller,
        apps: RefCell::new(apps.clone()),
        entries: RefCell::new(Vec::new()),
        view: Cell::new(View::Apps),
        cursor: RefCell::new(None),
        anchor: RefCell::new(None),
        last_tap: Cell::new(None),
        held: Cell::new(None),
        history: RefCell::new(history),
        config: RefCell::new(Config::load()),
        font_provider,
        preview,
    });
    launcher.apply_font();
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
        let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
        // Shift+J/K are aliases for Down/Up; search ignores case, so capitals
        // aren't needed for typing. Checking Shift (not just the uppercase key)
        // keeps j/k typing normally with Caps Lock on.
        let (key, shift) = match key {
            gdk::Key::J if shift && !modified => (gdk::Key::Down, false),
            gdk::Key::K if shift && !modified => (gdk::Key::Up, false),
            key => (key, shift),
        };
        let view = l.view.get();
        let on_size_row = || matches!(l.cursor_item(), Some(Item::FontSizeSetting));
        match key {
            gdk::Key::Escape => l.back(),
            gdk::Key::Return | gdk::Key::KP_Enter => l.activate_selected(),
            gdk::Key::Down if shift && view == View::Clipboard => l.extend_selection(1),
            gdk::Key::Up if shift && view == View::Clipboard => l.extend_selection(-1),
            gdk::Key::Down => l.move_selection(1),
            gdk::Key::Up => l.move_selection(-1),
            gdk::Key::Right if view == View::Settings && on_size_row() => l.adjust_font_size(1),
            gdk::Key::Left if view == View::Settings && on_size_row() => l.adjust_font_size(-1),
            gdk::Key::v if !modified && view == View::Apps => l.clipboard_key(),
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

    // The window is only ever hidden, never closed, while the daemon runs.
    let l = launcher.clone();
    window.connect_close_request(move |_| {
        l.hide();
        glib::Propagation::Stop
    });

    launcher
}
