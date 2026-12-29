//! A Windows 11 style popup menu drawn by the app: rounded panels with icons, switches, values and submenus.
//!
//! [`track`] runs its own message loop until the menu closes, like `TrackPopupMenu`. Items marked `stay` run
//! while the menu remains open, and the menu is rebuilt so it shows their effect.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LBUTTON, VK_LEFT, VK_RBUTTON, VK_RETURN, VK_RIGHT, VK_SPACE, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_TOPMOST, MA_NOACTIVATE, MSG,
    PostQuitMessage, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetForegroundWindow, SetTimer,
    SetWindowPos, ShowWindow, TranslateMessage, WM_ACTIVATE, WM_CHAR, WM_KEYDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_RBUTTONUP,
    WM_TIMER, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use crate::app::cursor_pos;
use crate::gfx::{Font, ORANGE, Rgb, Surface, light_taskbar, low_color, over, premul};

pub const POPUP_CLASS: PCWSTR = w!("ClaudeMonitor.Popup");

const POLL_TIMER: usize = 1;
/// How long the cursor rests on an item before its submenu opens or another one closes.
const SUBMENU_DELAY: Duration = Duration::from_millis(180);
/// A click on the strip that dismissed the menu must not open it again when the button comes up.
const REOPEN_GUARD: Duration = Duration::from_millis(400);

const CHEVRON: char = '\u{E76C}';
const CHECK: char = '\u{E73E}';

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Icon {
    None,
    /// A character of the Windows icon font.
    Glyph(char),
    Swatch(Rgb),
}

/// What an entry shows on its right side besides its value.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mark {
    None,
    Check(bool),
    Switch(bool),
}

#[derive(Clone, Debug)]
pub struct Entry {
    /// The command, 0 for a submenu.
    pub id: usize,
    pub label: String,
    pub icon: Icon,
    pub mark: Mark,
    pub value: String,
    pub enabled: bool,
    pub stay: bool,
    pub sub: Vec<Item>,
}

impl Entry {
    pub fn new(id: usize, icon: Icon, label: impl Into<String>) -> Entry {
        let (value, sub) = (String::new(), Vec::new());
        Entry { id, label: label.into(), icon, mark: Mark::None, value, enabled: true, stay: false, sub }
    }

    pub fn submenu(icon: Icon, label: impl Into<String>, sub: Vec<Item>) -> Entry {
        Entry { sub, ..Entry::new(0, icon, label) }
    }

    /// An on/off option; the menu stays open.
    pub fn switch(id: usize, icon: Icon, label: impl Into<String>, on: bool) -> Entry {
        Entry { mark: Mark::Switch(on), stay: true, ..Entry::new(id, icon, label) }
    }

    /// One of several choices; the menu stays open.
    pub fn choice(id: usize, label: impl Into<String>, on: bool) -> Entry {
        Entry { mark: Mark::Check(on), stay: true, ..Entry::new(id, Icon::None, label) }
    }

    pub fn value(self, value: impl Into<String>) -> Entry {
        Entry { value: value.into(), ..self }
    }

    pub fn icon(self, icon: Icon) -> Entry {
        Entry { icon, ..self }
    }

    pub fn enabled(self, on: bool) -> Entry {
        Entry { enabled: self.enabled && on, ..self }
    }

    pub fn stay(self) -> Entry {
        Entry { stay: true, ..self }
    }
}

impl From<Entry> for Item {
    fn from(e: Entry) -> Item {
        Item::Entry(e)
    }
}

#[derive(Clone, Debug)]
pub enum Item {
    Separator,
    /// A dim line of text.
    Note(String),
    /// A limit with its progress bar.
    Usage {
        label: String,
        detail: String,
        pct: f64,
        alert: bool,
    },
    Entry(Entry),
}

impl Item {
    fn selectable(&self) -> bool {
        matches!(self, Item::Entry(e) if e.enabled)
    }

    fn has_sub(&self) -> bool {
        matches!(self, Item::Entry(e) if e.enabled && !e.sub.is_empty())
    }
}

/// The next selectable item from `from` in direction `step`, wrapping around.
fn step(items: &[Item], from: Option<usize>, step: isize) -> Option<usize> {
    let n = items.len() as isize;
    let start = from.map_or(if step > 0 { -1 } else { n }, |i| i as isize);
    (1..=n).map(|k| (start + step * k).rem_euclid(n.max(1)) as usize).find(|&i| items[i].selectable())
}

/// The next selectable item after `from` whose label starts with `c`.
fn by_letter(items: &[Item], from: Option<usize>, c: char) -> Option<usize> {
    let n = items.len();
    let start = from.map_or(0, |i| i + 1);
    let starts = |e: &Entry| e.label.chars().next().is_some_and(|l| l.to_lowercase().eq(c.to_lowercase()));
    (0..n).map(|k| (start + k) % n).find(|&i| matches!(&items[i], Item::Entry(e) if e.enabled && starts(e)))
}

/// Keeps `[pos, pos + len)` inside `[lo, hi)`, favoring the start when it does not fit.
fn keep_inside(pos: i32, len: i32, lo: i32, hi: i32) -> i32 {
    pos.min(hi - len).max(lo)
}

struct Colors {
    bg: Rgb,
    fg: Rgb,
    dim: Rgb,
    off: Rgb,
    border: Rgb,
    line: Rgb,
    hover: Rgb,
    track: Rgb,
}

fn colors(light: bool) -> Colors {
    if light {
        Colors {
            bg: (249, 249, 249),
            fg: (26, 26, 26),
            dim: (96, 96, 96),
            off: (160, 160, 160),
            border: (208, 208, 208),
            line: (228, 228, 228),
            hover: (237, 237, 237),
            track: (214, 214, 214),
        }
    } else {
        Colors {
            bg: (43, 43, 43),
            fg: (255, 255, 255),
            dim: (170, 170, 170),
            off: (112, 112, 112),
            border: (66, 66, 66),
            line: (62, 62, 62),
            hover: (58, 58, 58),
            track: (80, 80, 80),
        }
    }
}

/// One open panel: the root menu or a submenu.
struct Level {
    hwnd: HWND,
    items: Vec<Item>,
    /// The index of the parent level's entry it belongs to.
    from: usize,
    hot: Option<usize>,
    /// Top and height of each item, from the panel's top.
    rows: Vec<(i32, i32)>,
    panel: RECT,
}

impl Level {
    fn contains(&self, p: POINT) -> bool {
        p.x >= self.panel.left && p.x < self.panel.right && p.y >= self.panel.top && p.y < self.panel.bottom
    }

    fn hit(&self, p: POINT) -> Option<usize> {
        let y = p.y - self.panel.top;
        let i = self.rows.iter().position(|&(top, h)| y >= top && y < top + h)?;
        (self.contains(p) && self.items[i].selectable()).then_some(i)
    }
}

struct Tracker {
    hinst: HINSTANCE,
    scale: f32,
    light: bool,
    work: RECT,
    levels: Vec<Level>,
    cursor: POINT,
    hover_since: Option<Instant>,
    /// The chosen entry: command and whether the menu stays open.
    chosen: Option<(usize, bool)>,
    done: bool,
}

thread_local! {
    static TRACKER: RefCell<Option<Tracker>> = const { RefCell::new(None) };
    static DISMISSED: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Whether the menu is on screen.
pub fn is_open() -> bool {
    TRACKER.with(|c| c.try_borrow().map_or(true, |t| t.as_ref().is_some_and(|t| !t.done)))
}

/// Hands input to the menu, unless it was dismissed.
fn with_open(f: impl FnOnce(&mut Tracker)) {
    with_tracker(|t| {
        if !t.done {
            f(t)
        }
    });
}

fn with_tracker<R>(f: impl FnOnce(&mut Tracker) -> R) -> Option<R> {
    TRACKER.with(|c| c.try_borrow_mut().ok().and_then(|mut t| t.as_mut().map(f)))
}

/// Where the entry `index` of `old` is in `new`: rows come and go with new data, and labels change with the
/// settings and the language.
fn same_entry(old: &[Item], index: usize, new: &[Item]) -> Option<usize> {
    let Some(Item::Entry(entry)) = old.get(index) else { return None };
    let by_label = new.iter().position(|i| matches!(i, Item::Entry(e) if e.label == entry.label));
    by_label.or_else(|| {
        let nth = old[..index].iter().filter(|i| matches!(i, Item::Entry(_))).count();
        let (at, item) = new.iter().enumerate().filter(|(_, i)| matches!(i, Item::Entry(_))).nth(nth)?;
        matches!(item, Item::Entry(e) if e.id == entry.id && e.sub.is_empty() == entry.sub.is_empty()).then_some(at)
    })
}

impl Tracker {
    fn px(&self, v: f32) -> i32 {
        (v * self.scale).round() as i32
    }

    /// Room around the panel for its shadow.
    fn margin(&self) -> i32 {
        self.px(12.0)
    }

    fn row_height(&self, item: &Item) -> i32 {
        match item {
            Item::Separator => self.px(9.0),
            Item::Note(_) => self.px(24.0),
            Item::Usage { .. } => self.px(42.0),
            Item::Entry(_) => self.px(32.0),
        }
    }

    /// The panel's size and rows.
    fn layout(&self, items: &[Item]) -> (i32, i32, Vec<(i32, i32)>) {
        let (text, small, bold) = (self.text_font(), self.small_font(), self.bold_font());
        let mut width = self.px(190.0);
        if let Some(probe) = Surface::new(1, 1) {
            for item in items {
                let w = match item {
                    Item::Separator => 0,
                    Item::Note(t) => probe.measure(small.0, t).cx + self.px(32.0),
                    Item::Usage { label, detail, .. } => {
                        let texts = probe.measure(bold.0, label).cx + probe.measure(small.0, detail).cx;
                        texts + self.px(16.0 + 8.0 + 24.0 + 44.0 + 16.0)
                    }
                    Item::Entry(e) => {
                        let value = if e.value.is_empty() { 0 } else { probe.measure(small.0, &e.value).cx + self.px(20.0) };
                        let mark = if e.mark == Mark::None && e.sub.is_empty() { 0 } else { self.px(44.0) };
                        self.label_x(items) + probe.measure(text.0, &e.label).cx + value + mark + self.px(18.0)
                    }
                };
                width = width.max(w);
            }
        }
        let pad = self.px(4.0);
        let room = self.work.bottom - self.work.top - 2 * pad;
        let wanted: i32 = items.iter().map(|i| self.row_height(i)).sum();
        // A menu taller than the screen gets tighter rows instead of losing its last entries.
        let squeeze = if wanted > room { room as f32 / wanted as f32 } else { 1.0 };
        let mut y = pad;
        let rows = items
            .iter()
            .map(|i| {
                let h = (self.row_height(i) as f32 * squeeze) as i32;
                y += h;
                (y - h, h)
            })
            .collect();
        (width, y + pad, rows)
    }

    /// Where labels start: past the icon column when any entry has an icon.
    fn label_x(&self, items: &[Item]) -> i32 {
        let icons = items.iter().any(|i| matches!(i, Item::Entry(e) if e.icon != Icon::None));
        self.px(if icons { 44.0 } else { 16.0 })
    }

    fn text_font(&self) -> Font {
        Font::text(self.px(14.0), 400)
    }

    fn small_font(&self) -> Font {
        Font::text(self.px(12.0), 400)
    }

    fn bold_font(&self) -> Font {
        Font::text(self.px(14.0), 600)
    }

    /// Opens a panel for `items`; `place` turns its size into its top left corner.
    fn open(&mut self, items: Vec<Item>, from: usize, place: impl FnOnce(i32, i32) -> POINT) -> Option<HWND> {
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                POPUP_CLASS,
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(self.hinst),
                None,
            )
        }
        .ok()?;
        let (w, h, rows) = self.layout(&items);
        let at = place(w, h);
        let panel = RECT { left: at.x, top: at.y, right: at.x + w, bottom: at.y + h };
        self.levels.push(Level { hwnd, items, from, hot: None, rows, panel });
        self.draw(self.levels.len() - 1);
        unsafe {
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW;
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
        }
        Some(hwnd)
    }

    /// Closes the panels from level `from` on.
    fn close_from(&mut self, from: usize) {
        for level in self.levels.drain(from.min(self.levels.len())..) {
            unsafe {
                let _ = DestroyWindow(level.hwnd);
            }
        }
    }

    fn open_sub(&mut self, level: usize, item: usize) {
        if self.levels.get(level + 1).is_some_and(|l| l.from == item) {
            return;
        }
        self.close_from(level + 1);
        let parent = &self.levels[level];
        let Some(Item::Entry(e)) = parent.items.get(item).filter(|i| i.has_sub()) else { return };
        let (items, panel, top) = (e.sub.clone(), parent.panel, parent.rows[item].0);
        let (work, overlap, pad) = (self.work, self.px(4.0), self.px(4.0));
        self.open(items, item, |w, h| {
            let right = panel.right - overlap;
            let x = if right + w <= work.right { right } else { panel.left - w + overlap };
            POINT { x: keep_inside(x, w, work.left, work.right), y: keep_inside(panel.top + top - pad, h, work.top, work.bottom) }
        });
    }

    fn set_hot(&mut self, level: usize, hot: Option<usize>) {
        if self.levels[level].hot != hot {
            self.levels[level].hot = hot;
            self.draw(level);
        }
    }

    /// Follows the cursor; called on a short timer while the menu is open.
    fn poll(&mut self) {
        let pt = cursor_pos();
        let over_level = self.levels.iter().rposition(|l| l.contains(pt));
        let pressed = |key: u16| unsafe { GetAsyncKeyState(key as i32) } < 0;
        if over_level.is_none() && (pressed(VK_LBUTTON.0) || pressed(VK_RBUTTON.0)) {
            self.dismiss();
            return;
        }
        // Only a moving cursor takes the selection, so it does not fight the arrow keys.
        if (pt.x, pt.y) != (self.cursor.x, self.cursor.y) {
            self.cursor = pt;
            match over_level {
                Some(l) => {
                    for i in 0..l {
                        let from = self.levels[i + 1].from;
                        self.set_hot(i, Some(from));
                    }
                    let hit = self.levels[l].hit(pt);
                    if self.levels[l].hot != hit || self.hover_since.is_none() {
                        self.hover_since = Some(Instant::now());
                    }
                    self.set_hot(l, hit);
                }
                None => {
                    let last = self.levels.len() - 1;
                    self.set_hot(last, None);
                    self.hover_since = None;
                }
            }
        }
        if let (Some(l), Some(since)) = (over_level, self.hover_since)
            && since.elapsed() >= SUBMENU_DELAY
        {
            self.hover_since = None;
            match self.levels[l].hot {
                Some(i) if self.levels[l].items[i].has_sub() => self.open_sub(l, i),
                Some(_) => self.close_from(l + 1),
                None => {}
            }
        }
    }

    fn dismiss(&mut self) {
        self.done = true;
        // A dialog opened by a message handled in the menu's loop would keep `track` from closing them.
        for level in &self.levels {
            unsafe {
                let _ = ShowWindow(level.hwnd, SW_HIDE);
            }
        }
        DISMISSED.set(Some(Instant::now()));
    }

    /// Runs the entry `item` of `level`, or opens its submenu.
    fn activate(&mut self, level: usize, item: usize) {
        let Some(Item::Entry(e)) = self.levels[level].items.get(item).filter(|i| i.selectable()) else { return };
        if e.sub.is_empty() {
            self.chosen = Some((e.id, e.stay));
        } else {
            self.open_sub(level, item);
        }
    }

    fn click(&mut self, hwnd: HWND) {
        let pt = cursor_pos();
        if let Some(l) = self.levels.iter().position(|l| l.hwnd == hwnd)
            && let Some(i) = self.levels[l].hit(pt)
        {
            self.activate(l, i);
        }
    }

    fn key(&mut self, key: u16) {
        let l = self.levels.len() - 1;
        let hot = self.levels[l].hot;
        let items = &self.levels[l].items;
        let target = match key {
            k if k == VK_DOWN.0 => step(items, hot, 1),
            k if k == VK_UP.0 => step(items, hot, -1),
            k if k == VK_HOME.0 => step(items, None, 1),
            k if k == VK_END.0 => step(items, None, -1),
            k if k == VK_ESCAPE.0 || (k == VK_LEFT.0 && l > 0) => {
                if l == 0 {
                    self.done = true;
                } else {
                    self.close_from(l);
                }
                return;
            }
            k if k == VK_RETURN.0 || k == VK_SPACE.0 || k == VK_RIGHT.0 => {
                if let Some(i) = hot.filter(|&i| k != VK_RIGHT.0 || items[i].has_sub()) {
                    self.activate(l, i);
                    if self.levels.len() > l + 1 {
                        let first = step(&self.levels[l + 1].items, None, 1);
                        self.set_hot(l + 1, first);
                    }
                }
                return;
            }
            _ => return,
        };
        self.set_hot(l, target);
    }

    fn letter(&mut self, c: char) {
        let l = self.levels.len() - 1;
        if let Some(i) = by_letter(&self.levels[l].items, self.levels[l].hot, c) {
            self.set_hot(l, Some(i));
        }
    }

    /// Shows `items` in place of the root's, keeping the open submenus whose entries still exist.
    fn rebuild(&mut self, items: Vec<Item>) {
        self.light = light_taskbar();
        let mut next = Some(items);
        for i in 0..self.levels.len() {
            let Some(items) = next.take() else {
                self.close_from(i);
                break;
            };
            let (w, h, rows) = self.layout(&items);
            let work = self.work;
            let level = &mut self.levels[i];
            // The root grows upwards from the taskbar; submenus keep their top.
            let top = if i == 0 { level.panel.bottom - h } else { level.panel.top };
            let left = keep_inside(level.panel.left, w, work.left, work.right);
            let top = keep_inside(top, h, work.top, work.bottom);
            level.panel = RECT { left, top, right: left + w, bottom: top + h };
            level.rows = rows;
            let old = std::mem::replace(&mut level.items, items);
            level.hot = level.hot.and_then(|h| same_entry(&old, h, &level.items)).filter(|&h| level.items[h].selectable());
            self.draw(i);
            next = self.levels.get(i + 1).and_then(|c| same_entry(&old, c.from, &self.levels[i].items)).and_then(|from| {
                self.levels[i + 1].from = from;
                match &self.levels[i].items[from] {
                    Item::Entry(e) if e.enabled && !e.sub.is_empty() => Some(e.sub.clone()),
                    _ => None,
                }
            });
        }
    }

    fn draw(&self, index: usize) {
        let level = &self.levels[index];
        let c = colors(self.light);
        let m = self.margin();
        let (w, h) = (level.panel.right - level.panel.left, level.panel.bottom - level.panel.top);
        let Some(mut s) = Surface::new(w, h) else { return };
        s.canvas().fill(0, 0, w, h, c.bg);
        for (i, item) in level.items.iter().enumerate() {
            self.draw_item(&mut s, item, level.rows[i], level.hot == Some(i), self.label_x(&level.items), &c);
        }
        s.finish_panel(8.0 * self.scale, c.border);
        let Some(mut out) = Surface::new(w + 2 * m, h + 2 * m) else { return };
        self.draw_shadow(&mut out, w, h);
        let src = s.canvas();
        let dst = out.canvas();
        for y in 0..h {
            for x in 0..w {
                let i = ((y + m) * dst.w + x + m) as usize;
                dst.px[i] = over(dst.px[i], src.px[(y * w + x) as usize]);
            }
        }
        out.present(level.hwnd, Some(POINT { x: level.panel.left - m, y: level.panel.top - m }));
    }

    /// A soft shadow around the panel, a little lower than it.
    fn draw_shadow(&self, out: &mut Surface, w: i32, h: i32) {
        let m = self.margin() as f32;
        let drop = 3.0 * self.scale;
        let strength = if self.light { 46.0 } else { 90.0 };
        let c = out.canvas();
        for y in 0..c.h {
            for x in 0..c.w {
                let dx = (m - x as f32).max(x as f32 - (m + w as f32 - 1.0)).max(0.0);
                let dy = (m + drop - y as f32).max(y as f32 - (m + drop + h as f32 - 1.0)).max(0.0);
                let fade = (1.0 - dx.hypot(dy) / (m - drop)).clamp(0.0, 1.0);
                c.px[(y * c.w + x) as usize] = premul((0, 0, 0), (strength * fade * fade) as u8);
            }
        }
    }

    fn draw_item(&self, s: &mut Surface, item: &Item, (top, height): (i32, i32), hot: bool, label_x: i32, c: &Colors) {
        let px = |v: f32| self.px(v);
        let w = s.w;
        let mid = |cy: i32| top + (height - cy) / 2;
        match item {
            Item::Separator => s.canvas().fill(0, top + height / 2, w, px(1.0).max(1), c.line),
            Item::Note(text) => {
                let font = self.small_font();
                let sz = s.measure(font.0, text);
                s.text(font.0, px(16.0), mid(sz.cy), text, c.dim);
            }
            Item::Usage { label, detail, pct, alert } => {
                let (bold, small) = (self.bold_font(), self.small_font());
                let accent = if *alert { low_color(self.light) } else { ORANGE };
                let ls = s.measure(bold.0, label);
                let y = top + px(6.0);
                s.text(bold.0, px(16.0), y, label, c.fg);
                let ds = s.measure(small.0, detail);
                s.text(small.0, px(24.0) + ls.cx, y + (ls.cy - ds.cy) / 2 + px(1.0), detail, c.dim);
                let value = format!("{pct:.0}%");
                let vs = s.measure(bold.0, &value);
                s.text(bold.0, w - px(16.0) - vs.cx, y, &value, if *alert { accent } else { c.fg });
                let (bx, by, bw, bh) = (px(16.0) as f32, (top + height - px(10.0)) as f32, (w - px(32.0)) as f32, px(4.0) as f32);
                let mut canvas = s.canvas();
                canvas.round_rect((bx, by, bw, bh), bh / 2.0, c.track);
                let filled = (pct.clamp(0.0, 100.0) / 100.0) as f32 * bw;
                if filled > 0.0 {
                    canvas.round_rect((bx, by, filled.max(bh), bh), bh / 2.0, accent);
                }
            }
            Item::Entry(e) => {
                if hot {
                    let rect = (px(4.0) as f32, (top + px(1.0)) as f32, (w - px(8.0)) as f32, (height - px(2.0)) as f32);
                    s.canvas().round_rect(rect, 4.0 * self.scale, c.hover);
                }
                let ink = if e.enabled { c.fg } else { c.off };
                match e.icon {
                    Icon::None => {}
                    Icon::Glyph(g) => self.draw_glyph(s, g, 16.0, px(16.0), (top, height), ink),
                    Icon::Swatch(rgb) => {
                        let d = 14.0 * self.scale;
                        let rect = (px(17.0) as f32, top as f32 + (height as f32 - d) / 2.0, d, d);
                        s.canvas().round_rect(rect, d / 2.0, rgb);
                    }
                }
                let text = self.text_font();
                let ts = s.measure(text.0, &e.label);
                s.text(text.0, label_x, mid(ts.cy), &e.label, ink);
                let mut right = w - px(16.0);
                if !e.sub.is_empty() {
                    right -= px(10.0);
                    self.draw_glyph(s, CHEVRON, 10.0, right, (top, height), if e.enabled { c.dim } else { c.off });
                    right -= px(10.0);
                }
                match e.mark {
                    Mark::None | Mark::Check(false) => {}
                    Mark::Check(true) => {
                        right -= px(14.0);
                        self.draw_glyph(s, CHECK, 14.0, right, (top, height), if e.enabled { ORANGE } else { c.off });
                    }
                    Mark::Switch(on) => {
                        right -= px(32.0);
                        self.draw_switch(s, right, (top, height), on, e.enabled, c);
                    }
                }
                if !e.value.is_empty() {
                    let small = self.small_font();
                    let vs = s.measure(small.0, &e.value);
                    s.text(small.0, right - vs.cx, mid(vs.cy), &e.value, if e.enabled { c.dim } else { c.off });
                }
            }
        }
    }

    fn draw_glyph(&self, s: &mut Surface, glyph: char, size: f32, x: i32, (top, height): (i32, i32), color: Rgb) {
        let font = Font::icons(self.px(size));
        let text = glyph.to_string();
        let sz = s.measure(font.0, &text);
        s.text(font.0, x, top + (height - sz.cy) / 2, &text, color);
    }

    fn draw_switch(&self, s: &mut Surface, x: i32, (top, height): (i32, i32), on: bool, enabled: bool, c: &Colors) {
        let (w, h) = (32.0 * self.scale, 16.0 * self.scale);
        let (x, y) = (x as f32, top as f32 + (height as f32 - h) / 2.0);
        let mut canvas = s.canvas();
        let body = match (on, enabled) {
            (true, true) => ORANGE,
            (true, false) => c.off,
            (false, _) => c.track,
        };
        canvas.round_rect((x, y, w, h), h / 2.0, body);
        let d = 10.0 * self.scale;
        let kx = if on { x + w - d - 3.0 * self.scale } else { x + 3.0 * self.scale };
        let knob = if on { (255, 255, 255) } else { c.dim };
        canvas.round_rect((kx, y + (h - d) / 2.0, d, d), d / 2.0, knob);
    }
}

pub unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER => {
            with_open(Tracker::poll);
        }
        WM_LBUTTONUP | WM_RBUTTONUP => {
            with_open(|t| t.click(hwnd));
        }
        WM_KEYDOWN => {
            with_open(|t| t.key(wp.0 as u16));
        }
        WM_CHAR => {
            if let Some(c) = char::from_u32(wp.0 as u32).filter(|c| c.is_alphanumeric()) {
                with_open(|t| t.letter(c));
            }
        }
        // The keyboard focus stays on the root panel.
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_ACTIVATE if wp.0 & 0xFFFF == 0 => {
            with_open(Tracker::dismiss);
        }
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    LRESULT(0)
}

/// Shows the menu made by `build` above (or below) `at` and returns the command chosen, once it is closed.
/// Commands of `stay` entries go to `run` with the menu still open.
pub fn track(hinst: HINSTANCE, dpi: u32, at: POINT, build: &dyn Fn() -> Vec<Item>, run: &mut dyn FnMut(usize)) -> Option<usize> {
    if with_tracker(|t| t.done = true).is_some() {
        return None;
    }
    if DISMISSED.take().is_some_and(|t| t.elapsed() < REOPEN_GUARD) {
        return None;
    }
    let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe {
        let _ = GetMonitorInfoW(MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST), &mut mi);
    }
    let scale = dpi as f32 / 96.0;
    let edge = (8.0 * scale) as i32;
    let r = mi.rcWork;
    let work = RECT { left: r.left + edge, top: r.top + edge, right: r.right - edge, bottom: r.bottom - edge };
    let mut tracker = Tracker {
        hinst,
        scale,
        light: light_taskbar(),
        work,
        levels: Vec::new(),
        cursor: at,
        hover_since: None,
        chosen: None,
        done: false,
    };
    let root = tracker.open(build(), 0, |w, h| POINT {
        x: keep_inside(at.x - w / 2, w, work.left, work.right),
        y: keep_inside(at.y - h, h, work.top, work.bottom),
    })?;
    TRACKER.with(|c| *c.borrow_mut() = Some(tracker));
    unsafe {
        let _ = SetForegroundWindow(root);
        SetTimer(Some(root), POLL_TIMER, 15, None);
    }
    let mut result = None;
    let mut msg = MSG::default();
    loop {
        if unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 <= 0 {
            // The app is quitting: hand the message on to the main loop.
            unsafe { PostQuitMessage(msg.wParam.0 as i32) };
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        match with_tracker(|t| t.chosen.take()).flatten() {
            Some((id, true)) => {
                run(id);
                let items = build();
                with_tracker(|t| t.rebuild(items));
            }
            Some((id, false)) => {
                result = Some(id);
                break;
            }
            None => {}
        }
        if with_tracker(|t| t.done).unwrap_or(true) {
            break;
        }
    }
    // Taken out first: destroying the windows sends them messages that look for the tracker.
    if let Some(mut t) = TRACKER.with(|c| c.borrow_mut().take()) {
        t.close_from(0);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items() -> Vec<Item> {
        vec![
            Item::Note("x".into()),
            Entry::new(1, Icon::None, "Refresh").into(),
            Item::Separator,
            Entry::new(2, Icon::None, "Off").enabled(false).into(),
            Entry::new(3, Icon::None, "Red").into(),
        ]
    }

    #[test]
    fn arrows_skip_what_cannot_be_chosen_and_wrap() {
        let items = items();
        assert_eq!(step(&items, None, 1), Some(1));
        assert_eq!(step(&items, Some(1), 1), Some(4));
        assert_eq!(step(&items, Some(4), 1), Some(1));
        assert_eq!(step(&items, None, -1), Some(4));
        assert_eq!(step(&items, Some(1), -1), Some(4));
        assert_eq!(step(&[Item::Separator], None, 1), None);
        assert_eq!(step(&[], None, 1), None);
    }

    #[test]
    fn entries_are_found_again_after_a_rebuild() {
        let old = items();
        let mut new = items();
        new.insert(0, Item::Note("error".into()));
        assert_eq!(same_entry(&old, 4, &new), Some(5));
        // Another language: same place among the entries.
        new[2] = Entry::new(1, Icon::None, "Atualizar").into();
        assert_eq!(same_entry(&old, 1, &new), Some(2));
        new.truncate(5);
        assert_eq!(same_entry(&old, 4, &new), None);
        assert_eq!(same_entry(&old, 0, &new), None);
    }

    #[test]
    fn letters_cycle_through_matching_entries() {
        let items = items();
        assert_eq!(by_letter(&items, None, 'r'), Some(1));
        assert_eq!(by_letter(&items, Some(1), 'R'), Some(4));
        assert_eq!(by_letter(&items, Some(4), 'r'), Some(1));
        assert_eq!(by_letter(&items, None, 'o'), None);
    }

    #[test]
    fn panels_stay_on_the_screen() {
        assert_eq!(keep_inside(90, 20, 0, 100), 80);
        assert_eq!(keep_inside(-5, 20, 0, 100), 0);
        assert_eq!(keep_inside(10, 200, 0, 100), 0);
    }
}
