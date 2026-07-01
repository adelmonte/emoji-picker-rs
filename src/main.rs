use std::cell::{Cell, RefCell};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, Box as GtkBox, EventControllerKey, FlowBox, Label, Orientation, PolicyType,
    ScrolledWindow, SearchEntry, SelectionMode, Window,
};
use serde::Deserialize;

const EMOJI_URL: &str = "https://raw.githubusercontent.com/github/gemoji/master/db/emoji.json";

static START: OnceLock<Instant> = OnceLock::new();
static BENCH: OnceLock<bool> = OnceLock::new();

fn bench_log(args: std::fmt::Arguments) {
    if *BENCH.get().unwrap_or(&false) {
        let ms = START.get().map(|t| t.elapsed().as_millis()).unwrap_or(0);
        eprintln!("[bench] {args} @ {ms} ms");
    }
}

macro_rules! bench {
    ($($a:tt)*) => { bench_log(format_args!($($a)*)) };
}

#[derive(Deserialize)]
struct RawEmoji {
    emoji: Option<String>,
    description: Option<String>,
    aliases: Option<Vec<String>>,
}

fn cache_file() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join(".cache/emojis.json")
}

fn ensure_cache(path: &PathBuf) {
    if path.exists() {
        return;
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    eprintln!("Downloading emoji data...");
    let _ = Command::new("curl")
        .args(["-L", "-o", &path.to_string_lossy(), EMOJI_URL])
        .status();
}

fn load_emojis() -> Vec<(String, String)> {
    let path = cache_file();
    ensure_cache(&path);
    let data = std::fs::read_to_string(&path).unwrap_or_default();
    let items: Vec<RawEmoji> = serde_json::from_str(&data).unwrap_or_default();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(emoji) = item.emoji else { continue };
        let name = item.description.or_else(|| {
            item.aliases
                .and_then(|a| a.into_iter().next())
                .map(|s| s.replace('_', " "))
        });
        if let Some(name) = name {
            out.push((emoji, name));
        }
    }
    out
}

fn have(cmd: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| dir.join(cmd).is_file())
    })
}

fn emit_emoji(emoji: &str) {
    // Give the window time to close and focus to return to the previous client.
    std::thread::sleep(Duration::from_millis(100));

    if have("wtype") {
        let _ = Command::new("wtype").args(["-s", "100", emoji]).status();
    }

    // Always copy to the clipboard as well.
    if have("wl-copy") {
        if let Ok(mut child) = Command::new("wl-copy").stdin(Stdio::piped()).spawn() {
            if let Some(stdin) = child.stdin.as_mut() {
                let _ = stdin.write_all(emoji.as_bytes());
            }
            let _ = child.wait();
        }
    }
}

fn build_ui(main_loop: &glib::MainLoop) {
    let emojis: Rc<Vec<(String, String)>> = Rc::new(load_emojis());
    bench!("emojis loaded ({})", emojis.len());
    let search_text = Rc::new(RefCell::new(String::new()));

    let window = Window::builder()
        .title("Emoji Picker")
        .default_width(700)
        .default_height(500)
        .build();

    let vbox = GtkBox::new(Orientation::Vertical, 6);
    vbox.set_margin_top(10);
    vbox.set_margin_bottom(10);
    vbox.set_margin_start(10);
    vbox.set_margin_end(10);
    window.set_child(Some(&vbox));

    let search = SearchEntry::new();
    search.set_placeholder_text(Some("Search emojis..."));
    vbox.append(&search);

    let scroll = ScrolledWindow::new();
    scroll.set_policy(PolicyType::Never, PolicyType::Automatic);
    scroll.set_vexpand(true);
    vbox.append(&scroll);

    let flowbox = FlowBox::new();
    flowbox.set_valign(Align::Start);
    flowbox.set_max_children_per_line(30);
    flowbox.set_selection_mode(SelectionMode::None);
    scroll.set_child(Some(&flowbox));

    // Populate incrementally: a first chunk synchronously so the viewport is
    // filled when the window appears, the rest on idle so the window shows fast
    // instead of blocking while GTK shapes all ~1900 emoji glyphs up front.
    // Each label's FlowBoxChild index maps back into `emojis`.
    let add_label = {
        let flowbox = flowbox.clone();
        let emojis = emojis.clone();
        move |i: usize| {
            let label = Label::new(None);
            label.set_markup(&format!(
                "<span font=\"32\">{}</span>",
                glib::markup_escape_text(&emojis[i].0)
            ));
            flowbox.insert(&label, -1);
        }
    };

    let first_chunk = emojis.len().min(300);
    for i in 0..first_chunk {
        add_label(i);
    }
    bench!("first chunk built ({first_chunk})");

    if first_chunk < emojis.len() {
        let total = emojis.len();
        let next = Cell::new(first_chunk);
        glib::idle_add_local(move || {
            let start = next.get();
            let end = (start + 300).min(total);
            for i in start..end {
                add_label(i);
            }
            next.set(end);
            if end >= total {
                bench!("all widgets built");
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }

    // Filter on the shared search text; the child index is the emoji index.
    {
        let emojis = emojis.clone();
        let search_text = search_text.clone();
        flowbox.set_filter_func(move |child| {
            let text = search_text.borrow();
            if text.is_empty() {
                return true;
            }
            match emojis.get(child.index() as usize) {
                Some((emoji, name)) => {
                    name.to_lowercase().contains(text.as_str()) || emoji.contains(text.as_str())
                }
                None => true,
            }
        });
    }

    {
        let search_text = search_text.clone();
        let flowbox = flowbox.clone();
        search.connect_search_changed(move |entry| {
            *search_text.borrow_mut() = entry.text().to_lowercase();
            flowbox.invalidate_filter();
        });
    }

    // Tooltips are resolved lazily on hover rather than set on every child.
    flowbox.set_has_tooltip(true);
    {
        let emojis = emojis.clone();
        flowbox.connect_query_tooltip(move |fb, x, y, _keyboard, tooltip| {
            if let Some(child) = fb.child_at_pos(x, y) {
                if let Some((_emoji, name)) = emojis.get(child.index() as usize) {
                    tooltip.set_text(Some(name));
                    return true;
                }
            }
            false
        });
    }

    {
        let emojis = emojis.clone();
        let main_loop = main_loop.clone();
        let window = window.clone();
        flowbox.connect_child_activated(move |_fb, child| {
            let Some((emoji, _name)) = emojis.get(child.index() as usize) else {
                return;
            };
            let emoji = emoji.clone();
            window.set_visible(false);
            emit_emoji(&emoji);
            let main_loop = main_loop.clone();
            glib::timeout_add_local_once(Duration::from_millis(200), move || main_loop.quit());
        });
    }

    // ESC to close.
    let key = EventControllerKey::new();
    {
        let window = window.clone();
        key.connect_key_pressed(move |_c, keyval, _code, _state| {
            if keyval == gdk::Key::Escape {
                window.close();
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
    }
    window.add_controller(key);

    // Close on focus loss.
    window.connect_is_active_notify(|w| {
        if !w.is_active() {
            w.close();
        }
    });

    // Closing the window ends the main loop.
    {
        let main_loop = main_loop.clone();
        window.connect_close_request(move |_| {
            main_loop.quit();
            glib::Propagation::Proceed
        });
    }

    if *BENCH.get().unwrap_or(&false) {
        let main_loop = main_loop.clone();
        // Break after the first tick, so this fires exactly once at first frame.
        window.add_tick_callback(move |_w, _clock| {
            bench!("first frame");
            main_loop.quit();
            glib::ControlFlow::Break
        });
    }

    window.present();
    search.grab_focus();
}

fn main() -> glib::ExitCode {
    START.set(Instant::now()).ok();
    BENCH.set(std::env::var_os("EMOJI_BENCH").is_some()).ok();

    // Transient launcher: skip the accessibility bridge. Avoids the
    // org.a11y.atspi.Registry criticals when no a11y daemon is running.
    std::env::set_var("GTK_A11Y", "none");
    // A grid of text renders fine on the cairo renderer, which has the fastest
    // first paint and avoids the Vulkan device/swapchain cold start.
    if std::env::var_os("GSK_RENDERER").is_none() {
        std::env::set_var("GSK_RENDERER", "cairo");
    }
    // Skip GTK's synchronous system-settings read at first window realize. That
    // read queries xdg-desktop-portal (color-scheme/fonts/cursor) and blocks for
    // ~700 ms here; using built-in defaults instead is the single biggest launch
    // win. Trade-off: the picker no longer follows the system light/dark theme.
    match std::env::var("GDK_DEBUG") {
        Ok(v) if !v.is_empty() => std::env::set_var("GDK_DEBUG", format!("{v},default-settings")),
        _ => std::env::set_var("GDK_DEBUG", "default-settings"),
    }

    // Wayland app-id for window rules (niri matches app-id="emoji").
    glib::set_prgname(Some("emoji"));

    gtk4::init().expect("failed to initialize GTK");
    bench!("gtk initialized");

    let main_loop = glib::MainLoop::new(None, false);
    build_ui(&main_loop);
    main_loop.run();

    glib::ExitCode::SUCCESS
}
