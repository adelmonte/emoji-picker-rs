use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use cosmic_text::{
    Attrs, Buffer as TextBuffer, Family, FontSystem, Metrics, Shaping, SwashCache, SwashContent,
    SwashImage, Wrap,
};
use serde::Deserialize;
use smithay_client_toolkit::{
    activation::{ActivationHandler, ActivationState, RequestData},
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    dispatch2::Dispatch2,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{EventLoop, LoopHandle},
        calloop_wayland_source::WaylandSource,
        client::{
            globals::registry_queue_init,
            protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
            Connection, QueueHandle,
        },
        protocols::wp::{
            fractional_scale::v1::client::{
                wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
                wp_fractional_scale_v1::{self, WpFractionalScaleV1},
            },
            viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
        },
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{
            CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer,
            BTN_LEFT,
        },
        Capability, SeatHandler, SeatState,
    },
    shell::{
        xdg::{
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
            XdgShell,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};

const EMOJI_URL: &str = "https://raw.githubusercontent.com/github/gemoji/master/db/emoji.json";

// Layout, in logical pixels.
const DEFAULT_W: u32 = 700;
const DEFAULT_H: u32 = 500;
const PAD: f64 = 10.0;
const ENTRY_H: f64 = 38.0;
const GAP: f64 = 8.0;
const STATUS_H: f64 = 24.0;
const CELL: f64 = 56.0;
const EMOJI_PX: f64 = 38.0;
const UI_PX: f64 = 15.0;
const RADIUS: f64 = 8.0;

// Colors, 0xAARRGGBB.
const BG: u32 = 0xff242424;
const ENTRY_BG: u32 = 0xff363636;
const ACCENT: u32 = 0xff3584e4;
const TEXT: u32 = 0xffffffff;
const DIM: u32 = 0xff9a9a9a;
const HOVER: u32 = 0xff3a3a3a;
const SELECTED: u32 = 0x803584e4;
const SCROLLBAR: u32 = 0x60ffffff;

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

// Software rasterizer over an opaque XRGB frame.

struct Painter<'a> {
    px: &'a mut [u32],
    w: i32,
    h: i32,
    clip: (i32, i32, i32, i32),
}

#[inline]
fn blend(dst: u32, color: u32, coverage: f32) -> u32 {
    let a = ((color >> 24) as f32 / 255.0) * coverage;
    if a <= 0.0 {
        return dst;
    }
    let mix = |shift: u32| {
        let s = ((color >> shift) & 0xff) as f32;
        let d = ((dst >> shift) & 0xff) as f32;
        ((s * a + d * (1.0 - a)) + 0.5) as u32
    };
    0xff000000 | (mix(16) << 16) | (mix(8) << 8) | mix(0)
}

#[inline]
fn blend_premul(dst: u32, src: u32) -> u32 {
    let a = src >> 24;
    if a == 0 {
        return dst;
    }
    if a == 255 {
        return src;
    }
    let inv = 255 - a;
    let mix = |shift: u32| {
        let s = (src >> shift) & 0xff;
        let d = (dst >> shift) & 0xff;
        (s + (d * inv + 127) / 255).min(255)
    };
    0xff000000 | (mix(16) << 16) | (mix(8) << 8) | mix(0)
}

impl Painter<'_> {
    fn set_clip(&mut self, x: i32, y: i32, w: i32, h: i32) {
        self.clip = (x.max(0), y.max(0), (x + w).min(self.w), (y + h).min(self.h));
    }

    fn reset_clip(&mut self) {
        self.clip = (0, 0, self.w, self.h);
    }

    #[inline]
    fn put(&mut self, x: i32, y: i32, color: u32, coverage: f32) {
        let (x0, y0, x1, y1) = self.clip;
        if x < x0 || y < y0 || x >= x1 || y >= y1 {
            return;
        }
        let i = (y * self.w + x) as usize;
        self.px[i] = blend(self.px[i], color, coverage);
    }

    #[inline]
    fn put_premul(&mut self, x: i32, y: i32, src: u32) {
        let (x0, y0, x1, y1) = self.clip;
        if x < x0 || y < y0 || x >= x1 || y >= y1 {
            return;
        }
        let i = (y * self.w + x) as usize;
        self.px[i] = blend_premul(self.px[i], src);
    }

    fn fill(&mut self, color: u32) {
        self.px.fill(color);
    }

    fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32) {
        for yy in y..y + h {
            for xx in x..x + w {
                self.put(xx, yy, color, 1.0);
            }
        }
    }

    // Anti-aliased rounded rectangle via a signed distance field.
    fn rounded_rect(&mut self, x: f64, y: f64, w: f64, h: f64, r: f64, color: u32) {
        let r = r.min(w / 2.0).min(h / 2.0);
        let (cx, cy) = (x + w / 2.0, y + h / 2.0);
        let (hx, hy) = (w / 2.0 - r, h / 2.0 - r);
        for py in y.floor() as i32..(y + h).ceil() as i32 {
            for px in x.floor() as i32..(x + w).ceil() as i32 {
                let qx = (px as f64 + 0.5 - cx).abs() - hx;
                let qy = (py as f64 + 0.5 - cy).abs() - hy;
                let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
                let d = outside + qx.max(qy).min(0.0) - r;
                let coverage = (0.5 - d).clamp(0.0, 1.0) as f32;
                if coverage > 0.0 {
                    self.put(px, py, color, coverage);
                }
            }
        }
    }

    fn blit(&mut self, tile: &Tile, x: i32, y: i32) {
        for ty in 0..tile.h {
            for tx in 0..tile.w {
                let src = tile.px[(ty * tile.w + tx) as usize];
                self.put_premul(x + tx, y + ty, src);
            }
        }
    }

    fn glyph(&mut self, image: &SwashImage, x: i32, y: i32, color: u32) {
        let (w, h) = (image.placement.width as i32, image.placement.height as i32);
        match image.content {
            SwashContent::Mask => {
                for gy in 0..h {
                    for gx in 0..w {
                        let a = image.data[(gy * w + gx) as usize];
                        if a > 0 {
                            self.put(x + gx, y + gy, color, a as f32 / 255.0);
                        }
                    }
                }
            }
            SwashContent::Color => {
                for gy in 0..h {
                    for gx in 0..w {
                        let i = ((gy * w + gx) * 4) as usize;
                        let p = &image.data[i..i + 4];
                        let c = (p[3] as u32) << 24
                            | (p[0] as u32) << 16
                            | (p[1] as u32) << 8
                            | p[2] as u32;
                        self.put(x + gx, y + gy, c, 1.0);
                    }
                }
            }
            SwashContent::SubpixelMask => {}
        }
    }
}

// A pre-rendered emoji, premultiplied ARGB, cropped to its ink bounds.
struct Tile {
    w: i32,
    h: i32,
    px: Vec<u32>,
}

struct Text {
    fonts: FontSystem,
    swash: SwashCache,
    buffer: TextBuffer,
    emoji_family: Option<String>,
}

impl Text {
    fn new() -> Self {
        // Resolve the system's sans-serif and emoji fonts through fontconfig;
        // fontdb's generic families otherwise default to fonts that may not exist.
        let lookups: Vec<_> = ["sans-serif", "emoji"]
            .iter()
            .map(|pattern| {
                Command::new("fc-match")
                    .args(["-f", "%{family[0]}", pattern])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .ok()
            })
            .collect();
        let mut fonts = FontSystem::new();
        let has_family = |fonts: &FontSystem, name: &str| {
            fonts
                .db()
                .faces()
                .any(|face| face.families.iter().any(|(f, _)| f == name))
        };
        let mut resolved = lookups.into_iter().map(|child| {
            let out = child?.wait_with_output().ok()?;
            let name = String::from_utf8(out.stdout).ok()?.trim().to_string();
            (!name.is_empty()).then_some(name)
        });
        let (sans, emoji) = (resolved.next().flatten(), resolved.next().flatten());

        let sans = sans.filter(|name| has_family(&fonts, name)).or_else(|| {
            [
                "Noto Sans",
                "DejaVu Sans",
                "Cantarell",
                "Liberation Sans",
                "Inter",
            ]
            .into_iter()
            .find(|name| has_family(&fonts, name))
            .map(String::from)
        });
        if let Some(sans) = sans {
            fonts.db_mut().set_sans_serif_family(sans);
        }

        let emoji_family = emoji
            .filter(|name| name.contains("Emoji") && has_family(&fonts, name))
            .or_else(|| {
                let families: Vec<&String> = fonts
                    .db()
                    .faces()
                    .flat_map(|face| face.families.iter().map(|(f, _)| f))
                    .collect();
                ["Color Emoji", "Emoji"]
                    .iter()
                    .find_map(|needle| families.iter().find(|f| f.contains(needle)))
                    .map(|f| f.to_string())
            });
        let mut buffer = TextBuffer::new(&mut fonts, Metrics::new(16.0, 20.0));
        buffer.set_wrap(Wrap::None);
        Text {
            fonts,
            swash: SwashCache::new(),
            buffer,
            emoji_family,
        }
    }

    fn shape(&mut self, text: &str, size: f32, family: Family) -> f32 {
        let fonts = &mut self.fonts;
        self.buffer
            .set_metrics_and_size(Metrics::new(size, size * 1.25), None, None);
        self.buffer
            .set_text(text, &Attrs::new().family(family), Shaping::Advanced, None);
        self.buffer.shape_until_scroll(fonts, false);
        self.buffer
            .layout_runs()
            .map(|run| run.line_w)
            .fold(0.0, f32::max)
    }

    fn measure(&mut self, text: &str, size: f32) -> f32 {
        self.shape(text, size, Family::SansSerif)
    }

    // Draws one line with its top-left at (x, y); returns its width.
    fn draw(&mut self, p: &mut Painter, text: &str, x: f32, y: f32, size: f32, color: u32) -> f32 {
        let width = self.shape(text, size, Family::SansSerif);
        for run in self.buffer.layout_runs() {
            for glyph in run.glyphs {
                let pg = glyph.physical((x, y + run.line_y), 1.0);
                if let Some(image) = self.swash.get_image(&mut self.fonts, pg.cache_key) {
                    p.glyph(
                        image,
                        pg.x + image.placement.left,
                        pg.y - image.placement.top,
                        color,
                    );
                }
            }
        }
        width
    }

    fn render_emoji(&mut self, emoji: &str, size: f32) -> Tile {
        let family = self.emoji_family.clone();
        let family = family.as_deref().map_or(Family::SansSerif, Family::Name);
        self.shape(emoji, size, family);

        let mut images = Vec::new();
        for run in self.buffer.layout_runs() {
            for glyph in run.glyphs {
                let pg = glyph.physical((0.0, run.line_y), 1.0);
                if let Some(image) = self.swash.get_image_uncached(&mut self.fonts, pg.cache_key) {
                    let x = pg.x + image.placement.left;
                    let y = pg.y - image.placement.top;
                    images.push((x, y, image));
                }
            }
        }

        let x0 = images.iter().map(|(x, _, _)| *x).min().unwrap_or(0);
        let y0 = images.iter().map(|(_, y, _)| *y).min().unwrap_or(0);
        let x1 = images
            .iter()
            .map(|(x, _, i)| x + i.placement.width as i32)
            .max()
            .unwrap_or(0);
        let y1 = images
            .iter()
            .map(|(_, y, i)| y + i.placement.height as i32)
            .max()
            .unwrap_or(0);
        let (w, h) = ((x1 - x0).max(0), (y1 - y0).max(0));

        let mut px = vec![0u32; (w * h) as usize];
        let mut painter = Painter {
            px: &mut px,
            w,
            h,
            clip: (0, 0, w, h),
        };
        for (x, y, image) in &images {
            painter.glyph_premul(image, x - x0, y - y0);
        }
        Tile { w, h, px }
    }
}

impl Painter<'_> {
    // Like `glyph`, but composites onto a transparent premultiplied tile.
    fn glyph_premul(&mut self, image: &SwashImage, x: i32, y: i32) {
        let (w, h) = (image.placement.width as i32, image.placement.height as i32);
        for gy in 0..h {
            for gx in 0..w {
                let (r, g, b, a) = match image.content {
                    SwashContent::Color => {
                        let i = ((gy * w + gx) * 4) as usize;
                        let p = &image.data[i..i + 4];
                        (p[0] as u32, p[1] as u32, p[2] as u32, p[3] as u32)
                    }
                    SwashContent::Mask => {
                        (255, 255, 255, image.data[(gy * w + gx) as usize] as u32)
                    }
                    SwashContent::SubpixelMask => continue,
                };
                if a == 0 {
                    continue;
                }
                let (tx, ty) = (x + gx, y + gy);
                if tx < 0 || ty < 0 || tx >= self.w || ty >= self.h {
                    continue;
                }
                let pm = |c: u32| (c * a + 127) / 255;
                let src = a << 24 | pm(r) << 16 | pm(g) << 8 | pm(b);
                let i = (ty * self.w + tx) as usize;
                let dst = self.px[i];
                let inv = 255 - a;
                let mix = |shift: u32| {
                    ((src >> shift) & 0xff) + (((dst >> shift) & 0xff) * inv + 127) / 255
                };
                self.px[i] = mix(24).min(255) << 24
                    | mix(16).min(255) << 16
                    | mix(8).min(255) << 8
                    | mix(0).min(255);
            }
        }
    }
}

struct Layout {
    grid_x: f64,
    grid_y: f64,
    grid_w: f64,
    grid_h: f64,
    cols: usize,
    offset_x: f64,
}

struct App {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    compositor: CompositorState,
    shm: Shm,
    _activation: Option<ActivationState>,
    qh: QueueHandle<App>,
    loop_handle: LoopHandle<'static, App>,

    window: Window,
    viewport: Option<WpViewport>,
    _fractional: Option<WpFractionalScaleV1>,
    pool: SlotPool,
    frame: Vec<u32>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<ThemedPointer>,
    modifiers: Modifiers,

    width: u32,
    height: u32,
    scale: f64,
    configured: bool,
    dirty: bool,
    frame_pending: bool,
    first_frame: bool,
    had_focus: bool,
    exit: bool,
    picked: Option<String>,

    emojis: Vec<Emoji>,
    query: String,
    filtered: Vec<usize>,
    selected: usize,
    hover: Option<usize>,
    pressed: Option<usize>,
    pointer_pos: Option<(f64, f64)>,
    scroll: f64,

    text: Text,
    tiles: HashMap<usize, Tile>,
    tile_scale: f64,
}

impl App {
    fn layout(&self) -> Layout {
        let grid_x = PAD;
        let grid_y = PAD + ENTRY_H + GAP;
        let grid_w = (self.width as f64 - 2.0 * PAD).max(CELL);
        let grid_h = (self.height as f64 - grid_y - STATUS_H - PAD).max(0.0);
        let cols = ((grid_w / CELL).floor() as usize).max(1);
        let offset_x = ((grid_w - cols as f64 * CELL) / 2.0).max(0.0);
        Layout {
            grid_x,
            grid_y,
            grid_w,
            grid_h,
            cols,
            offset_x,
        }
    }

    fn max_scroll(&self, l: &Layout) -> f64 {
        let rows = self.filtered.len().div_ceil(l.cols);
        (rows as f64 * CELL - l.grid_h).max(0.0)
    }

    fn set_scroll(&mut self, scroll: f64) {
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
        self.request_redraw();
    }

    fn hit_test(&self, (x, y): (f64, f64)) -> Option<usize> {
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
        let hover = self.pointer_pos.and_then(|pos| self.hit_test(pos));
        if hover != self.hover {
            self.hover = hover;
            self.request_redraw();
        }
    }

    fn select(&mut self, idx: usize) {
        if self.filtered.is_empty() {
            return;
        }
        self.selected = idx.min(self.filtered.len() - 1);
        let l = self.layout();
        let top = (self.selected / l.cols) as f64 * CELL;
        if top < self.scroll {
            self.set_scroll(top);
        } else if top + CELL > self.scroll + l.grid_h {
            self.set_scroll(top + CELL - l.grid_h);
        }
        self.update_hover();
        self.request_redraw();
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

    fn pick(&mut self, idx: usize) {
        if let Some(&i) = self.filtered.get(idx) {
            self.picked = Some(self.emojis[i].glyph.clone());
            self.exit = true;
        }
    }

    fn handle_key(&mut self, event: KeyEvent) {
        let l = self.layout();
        let cols = l.cols as isize;
        let page = cols * ((l.grid_h / CELL).floor() as isize).max(1);
        match event.keysym {
            Keysym::Escape => self.exit = true,
            Keysym::Return | Keysym::KP_Enter => self.pick(self.selected),
            Keysym::Left => self.move_selection(-1),
            Keysym::Right => self.move_selection(1),
            Keysym::Up => self.move_selection(-cols),
            Keysym::Down => self.move_selection(cols),
            Keysym::Page_Up => self.move_selection(-page),
            Keysym::Page_Down => self.move_selection(page),
            Keysym::Home => self.select(0),
            Keysym::End => self.select(usize::MAX),
            Keysym::BackSpace if self.modifiers.ctrl => {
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
            Keysym::u if self.modifiers.ctrl => {
                self.query.clear();
                self.refilter();
            }
            _ => {
                if self.modifiers.ctrl || self.modifiers.alt {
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

    fn set_scale(&mut self, scale: f64) {
        if (scale - self.scale).abs() > f64::EPSILON {
            self.scale = scale;
            self.request_redraw();
        }
    }

    fn request_redraw(&mut self) {
        self.dirty = true;
        if self.configured && !self.frame_pending {
            self.draw();
        }
    }

    fn draw(&mut self) {
        self.dirty = false;
        let s = self.scale;
        let pw = ((self.width as f64 * s).round() as i32).max(1);
        let ph = ((self.height as f64 * s).round() as i32).max(1);

        if (self.tile_scale - s).abs() > f64::EPSILON {
            self.tiles.clear();
            self.tile_scale = s;
        }

        self.frame.resize((pw * ph) as usize, 0);
        let mut frame = std::mem::take(&mut self.frame);
        self.paint(&mut Painter {
            px: &mut frame,
            w: pw,
            h: ph,
            clip: (0, 0, pw, ph),
        });

        let (buffer, canvas) = self
            .pool
            .create_buffer(pw, ph, pw * 4, wl_shm::Format::Xrgb8888)
            .expect("create shm buffer");
        for (dst, src) in canvas.chunks_exact_mut(4).zip(&frame) {
            dst.copy_from_slice(&src.to_le_bytes());
        }
        self.frame = frame;

        let surface = self.window.wl_surface();
        if let Some(viewport) = &self.viewport {
            viewport.set_destination(self.width as i32, self.height as i32);
        } else {
            surface.set_buffer_scale(s.round() as i32);
        }
        surface.damage_buffer(0, 0, pw, ph);
        surface.frame(&self.qh, FrameCallbackData(surface.clone()));
        buffer.attach_to(surface).expect("attach buffer");
        self.window.commit();
        self.frame_pending = true;

        if self.first_frame {
            bench!("first frame committed ({pw}x{ph} @ {s})");
        }
    }

    fn paint(&mut self, p: &mut Painter) {
        let s = self.scale;
        let w = self.width as f64;
        let h = self.height as f64;
        let l = self.layout();
        p.fill(BG);

        // Search entry.
        p.rounded_rect(
            PAD * s,
            PAD * s,
            (w - 2.0 * PAD) * s,
            ENTRY_H * s,
            RADIUS * s,
            ACCENT,
        );
        let inset = (1.5 * s).max(1.0);
        p.rounded_rect(
            PAD * s + inset,
            PAD * s + inset,
            (w - 2.0 * PAD) * s - 2.0 * inset,
            ENTRY_H * s - 2.0 * inset,
            RADIUS * s - inset,
            ENTRY_BG,
        );
        let text_x = ((PAD + 12.0) * s) as f32;
        let line_h = UI_PX * 1.25;
        let text_y = ((PAD + (ENTRY_H - line_h) / 2.0) * s) as f32;
        let size = (UI_PX * s) as f32;
        p.set_clip(
            (PAD * s) as i32,
            (PAD * s) as i32,
            ((w - 2.0 * PAD - 12.0) * s) as i32,
            (ENTRY_H * s) as i32,
        );
        let query_w = if self.query.is_empty() {
            self.text.draw(
                p,
                "Search emojis...",
                text_x + (4.0 * s) as f32,
                text_y,
                size,
                DIM,
            );
            0.0
        } else {
            let query = self.query.clone();
            self.text.draw(p, &query, text_x, text_y, size, TEXT)
        };
        p.rect(
            (text_x + query_w) as i32 + 1,
            ((PAD + ENTRY_H * 0.25) * s) as i32,
            (1.5 * s).round().max(1.0) as i32,
            (ENTRY_H * 0.5 * s) as i32,
            ACCENT,
        );

        // Emoji grid.
        p.set_clip(
            (l.grid_x * s) as i32,
            (l.grid_y * s) as i32,
            (l.grid_w * s).ceil() as i32,
            (l.grid_h * s).ceil() as i32,
        );
        if self.filtered.is_empty() {
            let msg = "No matches";
            let mw = self.text.measure(msg, size) as f64;
            let x = (l.grid_x + l.grid_w / 2.0) * s - mw / 2.0;
            self.text
                .draw(p, msg, x as f32, ((l.grid_y + 20.0) * s) as f32, size, DIM);
        }
        let first_row = (self.scroll / CELL).floor() as usize;
        let last_row = ((self.scroll + l.grid_h) / CELL).ceil() as usize;
        let emoji_px = (EMOJI_PX * s) as f32;
        for row in first_row..last_row {
            for col in 0..l.cols {
                let idx = row * l.cols + col;
                let Some(&emoji_idx) = self.filtered.get(idx) else {
                    break;
                };
                let cx = l.grid_x + l.offset_x + col as f64 * CELL;
                let cy = l.grid_y + row as f64 * CELL - self.scroll;
                let bg = if idx == self.selected {
                    Some(SELECTED)
                } else if Some(idx) == self.hover {
                    Some(HOVER)
                } else {
                    None
                };
                if let Some(bg) = bg {
                    let m = 2.0;
                    p.rounded_rect(
                        (cx + m) * s,
                        (cy + m) * s,
                        (CELL - 2.0 * m) * s,
                        (CELL - 2.0 * m) * s,
                        RADIUS * s,
                        bg,
                    );
                }
                if !self.tiles.contains_key(&emoji_idx) {
                    let tile = self
                        .text
                        .render_emoji(&self.emojis[emoji_idx].glyph, emoji_px);
                    self.tiles.insert(emoji_idx, tile);
                }
                let tile = &self.tiles[&emoji_idx];
                let tx = ((cx + CELL / 2.0) * s).round() as i32 - tile.w / 2;
                let ty = ((cy + CELL / 2.0) * s).round() as i32 - tile.h / 2;
                p.blit(tile, tx, ty);
            }
        }

        // Scrollbar.
        p.reset_clip();
        let max_scroll = self.max_scroll(&l);
        if max_scroll > 0.0 {
            let content_h = l.grid_h + max_scroll;
            let thumb_h = (l.grid_h * l.grid_h / content_h).max(24.0);
            let thumb_y = l.grid_y + (l.grid_h - thumb_h) * (self.scroll / max_scroll);
            let bar_w = 4.0;
            p.rounded_rect(
                (w - PAD / 2.0 - bar_w / 2.0) * s,
                thumb_y * s,
                bar_w * s,
                thumb_h * s,
                bar_w / 2.0 * s,
                SCROLLBAR,
            );
        }

        // Status line: name of the hovered (or selected) emoji, and the match count.
        p.reset_clip();
        let status_y = ((h - PAD - STATUS_H + (STATUS_H - line_h) / 2.0) * s) as f32;
        let count = if self.query.is_empty() {
            format!("{} emojis", self.filtered.len())
        } else {
            format!("{} / {}", self.filtered.len(), self.emojis.len())
        };
        let count_w = self.text.measure(&count, size);
        let count_x = ((w - PAD) * s) as f32 - count_w;
        self.text.draw(p, &count, count_x, status_y, size, DIM);
        let shown = self
            .hover
            .or((!self.filtered.is_empty()).then_some(self.selected));
        if let Some(&i) = shown.and_then(|idx| self.filtered.get(idx)) {
            let name = self.emojis[i].name.clone();
            p.set_clip(0, 0, (count_x - 16.0 * s as f32) as i32, p.h);
            self.text
                .draw(p, &name, (PAD * s) as f32, status_y, size, TEXT);
        }
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        factor: i32,
    ) {
        if self.viewport.is_none() {
            self.set_scale(factor as f64);
        }
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.frame_pending = false;
        if self.first_frame {
            self.first_frame = false;
            bench!("first frame presented");
            if *BENCH.get().unwrap_or(&false) {
                self.exit = true;
                return;
            }
        }
        if self.dirty {
            self.draw();
        }
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl WindowHandler for App {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.exit = true;
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &Window,
        configure: WindowConfigure,
        _: u32,
    ) {
        self.width = configure.new_size.0.map_or(DEFAULT_W, |v| v.get());
        self.height = configure.new_size.1.map_or(DEFAULT_H, |v| v.get());
        self.configured = true;
        let scroll = self.scroll;
        self.set_scroll(scroll);
        self.update_hover();
        // A configure must be answered with a commit even if a frame is pending.
        self.draw();
    }
}

impl ActivationHandler for App {
    type RequestUdata = ();
    fn new_token(&mut self, _: String, _: &RequestData<()>) {}
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            let loop_handle = self.loop_handle.clone();
            self.keyboard = self
                .seat_state
                .get_keyboard_with_repeat(
                    qh,
                    &seat,
                    None,
                    loop_handle,
                    Box::new(|app, _, event| app.handle_key(event)),
                )
                .ok();
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            let surface = self.compositor.create_surface(qh);
            self.pointer = self
                .seat_state
                .get_pointer_with_theme::<App, ()>(
                    qh,
                    &seat,
                    self.shm.wl_shm(),
                    surface,
                    ThemeSpec::default(),
                )
                .ok();
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard {
            if let Some(keyboard) = self.keyboard.take() {
                keyboard.release();
            }
        }
        if capability == Capability::Pointer {
            self.pointer = None;
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        surface: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        if self.window.wl_surface() == surface {
            self.had_focus = true;
        }
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        surface: &wl_surface::WlSurface,
        _: u32,
    ) {
        // Close on focus loss.
        if self.window.wl_surface() == surface && self.had_focus {
            self.exit = true;
        }
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.handle_key(event);
    }

    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        // Compositor-side repeat (wl_keyboard v10); client-side repeat uses the callback.
        self.handle_key(event);
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: RawModifiers,
        _: u32,
    ) {
        self.modifiers = modifiers;
    }
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        conn: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            if &event.surface != self.window.wl_surface() {
                continue;
            }
            match event.kind {
                PointerEventKind::Enter { .. } => {
                    if let Some(pointer) = &self.pointer {
                        let _ = pointer.set_cursor(conn, CursorIcon::Default);
                    }
                    self.pointer_pos = Some(event.position);
                    self.update_hover();
                }
                PointerEventKind::Leave { .. } => {
                    self.pointer_pos = None;
                    self.pressed = None;
                    self.update_hover();
                }
                PointerEventKind::Motion { .. } => {
                    self.pointer_pos = Some(event.position);
                    self.update_hover();
                }
                PointerEventKind::Press {
                    button: BTN_LEFT, ..
                } => {
                    self.pressed = self.hit_test(event.position);
                }
                PointerEventKind::Release {
                    button: BTN_LEFT, ..
                } => {
                    let hit = self.hit_test(event.position);
                    if let Some(idx) = hit.filter(|_| hit == self.pressed.take()) {
                        self.pick(idx);
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    let delta = if vertical.value120 != 0 {
                        vertical.value120 as f64 / 120.0 * CELL
                    } else if vertical.discrete != 0 {
                        vertical.discrete as f64 * CELL
                    } else {
                        vertical.absolute
                    };
                    if delta != 0.0 {
                        let scroll = self.scroll + delta;
                        self.set_scroll(scroll);
                        self.update_hover();
                        self.request_redraw();
                    }
                }
                _ => {}
            }
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

// User data for the fractional-scale and viewporter objects.
struct ScaleData;

impl Dispatch2<WpFractionalScaleV1, App> for ScaleData {
    fn event(
        &self,
        app: &mut App,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            app.set_scale(scale as f64 / 120.0);
        }
    }
}

macro_rules! no_events {
    ($($iface:ty),*) => {$(
        impl Dispatch2<$iface, App> for ScaleData {
            fn event(
                &self,
                _: &mut App,
                _: &$iface,
                _: <$iface as smithay_client_toolkit::reexports::client::Proxy>::Event,
                _: &Connection,
                _: &QueueHandle<App>,
            ) {
            }
        }
    )*};
}

no_events!(WpFractionalScaleManagerV1, WpViewporter, WpViewport);

smithay_client_toolkit::delegate_dispatch2!(App);
smithay_client_toolkit::delegate_registry!(App);

fn main() {
    START.set(Instant::now()).ok();
    BENCH.set(std::env::var_os("EMOJI_BENCH").is_some()).ok();

    let conn = Connection::connect_to_env().expect("failed to connect to a Wayland compositor");
    let (globals, event_queue) = registry_queue_init(&conn).expect("failed to read globals");
    let qh = event_queue.handle();
    let mut event_loop: EventLoop<App> = EventLoop::try_new().expect("failed to create event loop");
    WaylandSource::new(conn.clone(), event_queue)
        .insert(event_loop.handle())
        .expect("failed to insert Wayland source");

    let compositor = CompositorState::bind(&globals, &qh).expect("wl_compositor not available");
    let xdg_shell = XdgShell::bind(&globals, &qh).expect("xdg_wm_base not available");
    let shm = Shm::bind(&globals, &qh).expect("wl_shm not available");
    let activation = ActivationState::bind(&globals, &qh).ok();
    let fractional_manager: Option<WpFractionalScaleManagerV1> =
        globals.bind(&qh, 1..=1, ScaleData).ok();
    let viewporter: Option<WpViewporter> = globals.bind(&qh, 1..=1, ScaleData).ok();

    let surface = compositor.create_surface(&qh);
    let (viewport, fractional) = match (&fractional_manager, &viewporter) {
        (Some(manager), Some(viewporter)) => (
            Some(viewporter.get_viewport(&surface, &qh, ScaleData)),
            Some(manager.get_fractional_scale(&surface, &qh, ScaleData)),
        ),
        _ => (None, None),
    };

    let window = xdg_shell.create_window(surface, WindowDecorations::RequestServer, &qh);
    window.set_title("Emoji Picker");
    // Wayland app-id for window rules (niri matches app-id="emoji").
    window.set_app_id("emoji");
    window.set_min_size(Some((240, 200)));
    window.commit();

    // Use the launcher's activation token, if any, so the compositor focuses us.
    if let (Some(activation), Ok(token)) = (&activation, std::env::var("XDG_ACTIVATION_TOKEN")) {
        activation.activate::<App>(window.wl_surface(), token);
        std::env::remove_var("XDG_ACTIVATION_TOKEN");
    }
    bench!("window created");

    let text = Text::new();
    bench!("fonts loaded (emoji font: {:?})", text.emoji_family);
    let emojis = load_emojis();
    bench!("emojis loaded ({})", emojis.len());

    let pool = SlotPool::new((DEFAULT_W * DEFAULT_H * 4) as usize, &shm)
        .expect("failed to create shm pool");

    let mut app = App {
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        compositor,
        shm,
        _activation: activation,
        qh: qh.clone(),
        loop_handle: event_loop.handle(),

        window,
        viewport,
        _fractional: fractional,
        pool,
        frame: Vec::new(),
        keyboard: None,
        pointer: None,
        modifiers: Modifiers::default(),

        width: DEFAULT_W,
        height: DEFAULT_H,
        scale: 1.0,
        configured: false,
        dirty: true,
        frame_pending: false,
        first_frame: true,
        had_focus: false,
        exit: false,
        picked: None,

        filtered: (0..emojis.len()).collect(),
        emojis,
        query: String::new(),
        selected: 0,
        hover: None,
        pressed: None,
        pointer_pos: None,
        scroll: 0.0,

        text,
        tiles: HashMap::new(),
        tile_scale: 0.0,
    };

    while !app.exit {
        event_loop
            .dispatch(None, &mut app)
            .expect("event loop failed");
    }

    let picked = app.picked.take();
    drop(app);
    let _ = conn.flush();

    if let Some(emoji) = picked {
        emit_emoji(&emoji);
    }
}
