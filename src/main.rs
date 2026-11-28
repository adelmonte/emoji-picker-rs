use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use gui_toolkit::{
    Cx, Decorations, DrawCx, Event, KeyEvent, Keysym, ScrollEvent, TextStyle, ToplevelOptions, WindowId, BTN_LEFT,
};
use serde::Deserialize;

const EMOJI_URL: &str = "https://raw.githubusercontent.com/github/gemoji/master/db/emoji.json";

// Layout, in logical pixels.
const DEFAULT_W: u32 = 700;
const DEFAULT_H: u32 = 500;
const PAD: f32 = 10.0;
const ENTRY_H: f32 = 38.0;
const GAP: f32 = 8.0;
const STATUS_H: f32 = 24.0;
const CELL: f32 = 56.0;
const EMOJI_PX: f32 = 38.0;
const RADIUS: f32 = 8.0;

static START: OnceLock<Instant> = OnceLock::new();
static BENCH: OnceLock<bool> = OnceLock::new();

fn bench_enabled() -> bool {
    *BENCH.get().unwrap_or(&false)
}

fn bench_log(args: std::fmt::Arguments) {
    if bench_enabled() {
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
    tags: Option<Vec<String>>,
}

struct Emoji {
    glyph: String,
    name: String,
    // Lowercased description, aliases and tags, for matching.
    keywords: String,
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

fn load_emojis() -> Vec<Emoji> {
    let path = cache_file();
    ensure_cache(&path);
    let data = std::fs::read_to_string(&path).unwrap_or_default();
    let items: Vec<RawEmoji> = serde_json::from_str(&data).unwrap_or_default();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(glyph) = item.emoji else { continue };
        let aliases = item.aliases.unwrap_or_default();
        let tags = item.tags.unwrap_or_default();
        let name = item
            .description
            .or_else(|| aliases.first().map(|s| s.replace('_', " ")));
        let Some(name) = name else { continue };
        let mut keywords = name.to_lowercase();
        for word in aliases.iter().chain(tags.iter()) {
            keywords.push(' ');
            keywords.push_str(&word.replace('_', " ").to_lowercase());
        }
        out.push(Emoji {
            glyph,
            name,
            keywords,
        });
    }
    out
}

fn have(cmd: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(cmd).is_file()))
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

struct Layout {
    grid_x: f32,
    grid_y: f32,
    grid_w: f32,
    grid_h: f32,
    cols: usize,
    offset_x: f32,
}

struct App {
    width: f32,
    height: f32,
    first_frame: bool,
    had_focus: bool,
    picked: Option<String>,

    emojis: Vec<Emoji>,
    query: String,
    filtered: Vec<usize>,
    selected: usize,
    hover: Option<usize>,
    pressed: Option<usize>,
    pointer_pos: Option<(f32, f32)>,
    scroll: f32,
}

impl App {
    fn layout(&self) -> Layout {
        let grid_x = PAD;
        let grid_y = PAD + ENTRY_H + GAP;
        let grid_w = (self.width - 2.0 * PAD).max(CELL);
        let grid_h = (self.height - grid_y - STATUS_H - PAD).max(0.0);
        let cols = ((grid_w / CELL).floor() as usize).max(1);
        let offset_x = ((grid_w - cols as f32 * CELL) / 2.0).max(0.0);
        Layout {
            grid_x,
            grid_y,
            grid_w,
            grid_h,
            cols,
            offset_x,
        }
    }

    fn max_scroll(&self, l: &Layout) -> f32 {
        let rows = self.filtered.len().div_ceil(l.cols);
        (rows as f32 * CELL - l.grid_h).max(0.0)
    }

    fn set_scroll(&mut self, scroll: f32) {
        let l = self.layout();
        self.scroll = scroll.clamp(0.0, self.max_scroll(&l));
    }

    fn refilter(&mut self) {
        let q = self.query.to_lowercase();
        self.filtered = self
            .emojis
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                q.is_empty() || e.keywords.contains(&q) || e.glyph.contains(&self.query)
            })
            .map(|(i, _)| i)
            .collect();
        self.selected = 0;
        self.scroll = 0.0;
        self.update_hover();
    }

    fn hit_test(&self, (x, y): (f32, f32)) -> Option<usize> {
        let l = self.layout();
        if x < l.grid_x || y < l.grid_y || x >= l.grid_x + l.grid_w || y >= l.grid_y + l.grid_h {
            return None;
        }
        let col = ((x - l.grid_x - l.offset_x) / CELL).floor();
        if col < 0.0 || col as usize >= l.cols {
            return None;
        }
        let row = ((y - l.grid_y + self.scroll) / CELL).floor() as usize;
        let idx = row * l.cols + col as usize;
        (idx < self.filtered.len()).then_some(idx)
    }

    fn update_hover(&mut self) {
        self.hover = self.pointer_pos.and_then(|pos| self.hit_test(pos));
    }

    fn select(&mut self, idx: usize) {
        if self.filtered.is_empty() {
            return;
        }
        self.selected = idx.min(self.filtered.len() - 1);
        let l = self.layout();
        let top = (self.selected / l.cols) as f32 * CELL;
        if top < self.scroll {
            self.set_scroll(top);
        } else if top + CELL > self.scroll + l.grid_h {
            self.set_scroll(top + CELL - l.grid_h);
        }
        self.update_hover();
    }

    fn move_selection(&mut self, delta: isize) {
        let target = self.selected as isize + delta;
        if target >= 0 && (target as usize) < self.filtered.len() {
            self.select(target as usize);
        } else if delta.unsigned_abs() > 1 {
            // Page/row jumps past either end land on the first/last item.
            self.select(if target < 0 { 0 } else { usize::MAX });
        }
    }

    fn pick(&mut self, cx: &mut Cx<App>, idx: usize) {
        if let Some(&i) = self.filtered.get(idx) {
            self.picked = Some(self.emojis[i].glyph.clone());
            cx.quit();
        }
    }

    fn handle_key(&mut self, cx: &mut Cx<App>, event: KeyEvent) {
        let l = self.layout();
        let cols = l.cols as isize;
        let page = cols * ((l.grid_h / CELL).floor() as isize).max(1);
        let ctrl = event.modifiers.ctrl;
        match event.keysym {
            Keysym::Escape => cx.quit(),
            Keysym::Return | Keysym::KP_Enter => self.pick(cx, self.selected),
            Keysym::Left => self.move_selection(-1),
            Keysym::Right => self.move_selection(1),
            Keysym::Up => self.move_selection(-cols),
            Keysym::Down => self.move_selection(cols),
            Keysym::Page_Up => self.move_selection(-page),
            Keysym::Page_Down => self.move_selection(page),
            Keysym::Home => self.select(0),
            Keysym::End => self.select(usize::MAX),
            Keysym::BackSpace if ctrl => {
                let trimmed = self.query.trim_end();
                let cut = trimmed.rfind(' ').map_or(0, |i| i + 1);
                self.query.truncate(cut);
                self.refilter();
            }
            Keysym::BackSpace => {
                if self.query.pop().is_some() {
                    self.refilter();
                }
            }
            Keysym::u if ctrl => {
                self.query.clear();
                self.refilter();
            }
            _ => {
                if ctrl || event.modifiers.alt {
                    return;
                }
                if let Some(s) = event.utf8.filter(|s| !s.chars().any(char::is_control)) {
                    if !s.is_empty() {
                        self.query.push_str(&s);
                        self.refilter();
                    }
                }
            }
        }
    }

    fn scroll_by(&mut self, ev: &ScrollEvent) {
        let delta = if ev.value120.1 != 0 {
            ev.value120.1 as f32 / 120.0 * CELL
        } else {
            ev.dy as f32
        };
        if delta != 0.0 {
            let scroll = self.scroll + delta;
            self.set_scroll(scroll);
            self.update_hover();
        }
    }

    fn paint(&mut self, dc: &mut DrawCx) {
        let theme = dc.theme;
        let (w, h) = (dc.width, dc.height);
        let l = self.layout();
        let ui = theme.text_style();
        let dim = ui.color(theme.entry.placeholder);
        let accent = theme.entry.focus_border;
        dc.clear(theme.bg);

        // Search entry.
        dc.fill_bordered(
            PAD,
            PAD,
            w - 2.0 * PAD,
            ENTRY_H,
            RADIUS,
            1.5,
            theme.entry.bg,
            accent,
        );
        let text_x = PAD + 12.0;
        dc.push_clip(PAD, PAD, w - 2.0 * PAD - 12.0, ENTRY_H);
        let entry_text = ui.color(theme.entry.fg);
        let query_w = if self.query.is_empty() {
            dc.text_v_centered(text_x + 4.0, PAD, ENTRY_H, "Search emojis...", &dim, None);
            0.0
        } else {
            dc.text_v_centered(text_x, PAD, ENTRY_H, &self.query, &entry_text, None)
        };
        dc.fill_rect(
            (text_x + query_w).round() + 1.0,
            (PAD + ENTRY_H * 0.25).round(),
            1.5,
            (ENTRY_H * 0.5).round(),
            accent,
        );
        dc.pop_clip();

        // Emoji grid.
        dc.push_clip(l.grid_x, l.grid_y, l.grid_w, l.grid_h);
        if self.filtered.is_empty() {
            let msg = "No matches";
            let (mw, _) = dc.measure(msg, &dim);
            dc.text(l.grid_x + l.grid_w / 2.0 - mw / 2.0, l.grid_y + 20.0, msg, &dim, None);
        }
        let emoji_style = TextStyle::new("emoji", EMOJI_PX, 400, theme.fg);
        let selected_bg = theme.selected_bg.fade(0.5);
        let hover_bg = theme.fg.fade(0.08);
        let first_row = (self.scroll / CELL).floor() as usize;
        let last_row = ((self.scroll + l.grid_h) / CELL).ceil() as usize;
        for row in first_row..last_row {
            for col in 0..l.cols {
                let idx = row * l.cols + col;
                let Some(&emoji_idx) = self.filtered.get(idx) else {
                    break;
                };
                let cx = l.grid_x + l.offset_x + col as f32 * CELL;
                let cy = l.grid_y + row as f32 * CELL - self.scroll;
                let bg = if idx == self.selected {
                    Some(selected_bg)
                } else if Some(idx) == self.hover {
                    Some(hover_bg)
                } else {
                    None
                };
                if let Some(bg) = bg {
                    let m = 2.0;
                    dc.fill_rounded_rect(cx + m, cy + m, CELL - 2.0 * m, CELL - 2.0 * m, RADIUS, bg);
                }
                dc.text_ink_centered(cx + CELL / 2.0, cy + CELL / 2.0, &self.emojis[emoji_idx].glyph, &emoji_style);
            }
        }
        dc.pop_clip();

        // Scrollbar.
        let max_scroll = self.max_scroll(&l);
        if max_scroll > 0.0 {
            let content_h = l.grid_h + max_scroll;
            let thumb_h = (l.grid_h * l.grid_h / content_h).max(24.0);
            let thumb_y = l.grid_y + (l.grid_h - thumb_h) * (self.scroll / max_scroll);
            let bar_w = 4.0;
            dc.fill_rounded_rect(
                w - PAD / 2.0 - bar_w / 2.0,
                thumb_y,
                bar_w,
                thumb_h,
                bar_w / 2.0,
                theme.fg.fade(0.4),
            );
        }

        // Status line: name of the hovered (or selected) emoji, and the match count.
        let status_y = h - PAD - STATUS_H;
        let count = if self.query.is_empty() {
            format!("{} emojis", self.filtered.len())
        } else {
            format!("{} / {}", self.filtered.len(), self.emojis.len())
        };
        let (count_w, _) = dc.measure(&count, &dim);
        let count_x = w - PAD - count_w;
        dc.text_v_centered(count_x, status_y, STATUS_H, &count, &dim, None);
        let shown = self
            .hover
            .or((!self.filtered.is_empty()).then_some(self.selected));
        if let Some(&i) = shown.and_then(|idx| self.filtered.get(idx)) {
            let max_w = (count_x - 16.0 - PAD).max(0.0);
            dc.text_v_centered(PAD, status_y, STATUS_H, &self.emojis[i].name, &ui, Some(max_w));
        }
    }
}

impl gui_toolkit::App for App {
    fn event(&mut self, cx: &mut Cx<Self>, win: WindowId, event: Event) {
        match event {
            Event::Resized { width, height } => {
                self.width = width;
                self.height = height;
                let scroll = self.scroll;
                self.set_scroll(scroll);
                self.update_hover();
            }
            Event::CloseRequested => cx.quit(),
            Event::FocusIn => self.had_focus = true,
            // Close on focus loss.
            Event::FocusOut if self.had_focus => cx.quit(),
            Event::PointerEnter { x, y } | Event::PointerMotion { x, y } => {
                self.pointer_pos = Some((x as f32, y as f32));
                self.update_hover();
            }
            Event::PointerLeave => {
                self.pointer_pos = None;
                self.pressed = None;
                self.update_hover();
            }
            Event::PointerButton { x, y, button: BTN_LEFT, pressed } => {
                let hit = self.hit_test((x as f32, y as f32));
                if pressed {
                    self.pressed = hit;
                } else if let Some(idx) = hit.filter(|_| hit == self.pressed.take()) {
                    self.pick(cx, idx);
                }
            }
            Event::Scroll(ev) => self.scroll_by(&ev),
            Event::Key(ev) if ev.pressed => self.handle_key(cx, ev),
            _ => return,
        }
        cx.redraw(win);
    }

    fn draw(&mut self, dc: &mut DrawCx, _win: WindowId) {
        self.width = dc.width;
        self.height = dc.height;
        self.paint(dc);
        if self.first_frame {
            bench!("first frame committed ({}x{} @ {})", dc.width, dc.height, dc.scale());
        }
    }

    fn presented(&mut self, cx: &mut Cx<Self>, _win: WindowId) {
        if self.first_frame {
            self.first_frame = false;
            bench!("first frame presented");
            if bench_enabled() {
                cx.quit();
            }
        }
    }
}

fn main() {
    START.set(Instant::now()).ok();
    BENCH.set(std::env::var_os("EMOJI_BENCH").is_some()).ok();

    // Use the launcher's activation token, if any, so the compositor focuses us.
    let activation_token = std::env::var("XDG_ACTIVATION_TOKEN").ok();
    std::env::remove_var("XDG_ACTIVATION_TOKEN");

    let result = gui_toolkit::run(|cx| {
        let mut opts = ToplevelOptions::new("Emoji Picker", "emoji", (DEFAULT_W, DEFAULT_H));
        opts.min_size = Some((240, 200));
        opts.decorations = Decorations::Server;
        opts.activation_token = activation_token;
        cx.open_toplevel(opts);
        bench!("window created");

        let emojis = load_emojis();
        bench!("emojis loaded ({})", emojis.len());

        App {
            width: DEFAULT_W as f32,
            height: DEFAULT_H as f32,
            first_frame: true,
            had_focus: false,
            picked: None,
            filtered: (0..emojis.len()).collect(),
            emojis,
            query: String::new(),
            selected: 0,
            hover: None,
            pressed: None,
            pointer_pos: None,
            scroll: 0.0,
        }
    });

    let picked = match result {
        Ok(mut app) => app.picked.take(),
        Err(e) => {
            eprintln!("emoji: {e}");
            std::process::exit(1);
        }
    };

    if let Some(emoji) = picked {
        emit_emoji(&emoji);
    }
}
