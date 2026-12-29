//! The widgets inside the taskbar: one strip with every limit, or one per limit, at either end of the taskbar.

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, TRUE};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation, TreeScope_Descendants, UIA_AutomationIdPropertyId};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, EnumChildWindows, FindWindowExW, FindWindowW, GetClassNameW, GetClientRect, GetParent,
    GetWindowRect, HWND_TOP, IDC_SIZEALL, IsWindow, IsWindowVisible, LoadCursorW, SW_HIDE, SWP_NOACTIVATE, SWP_NOSIZE,
    SWP_SHOWWINDOW, SetCursor, SetWindowPos, ShowWindow, WS_CHILD, WS_CLIPSIBLINGS, WS_EX_LAYERED, WS_EX_NOACTIVATE,
};
use windows::core::{BOOL, PCWSTR, w};

use crate::api::{SESSION, WEEK, find_limit};
use crate::app::{App, STRIP_CLASS, cursor_pos};
use crate::gfx::{
    Font, Mask, ORANGE, Rgb, Surface, glyph, level_color, light_taskbar, low_color, over, premul, round_rect_cov, text_mask,
    theme,
};
use crate::registry::read_dword;
use crate::settings::{HEIGHT_MAX, IconColor, POSITION_MAX, Side, UsageStyle};
use crate::util::log;

/// Windows that belong to the taskbar itself; any other visible child is another program's widget.
const TASKBAR_PARTS: [&str; 16] = [
    "Start",
    "TrayNotifyWnd",
    "ReBarWindow32",
    "MSTaskSwWClass",
    "MSTaskListWClass",
    "TrayDummySearchControl",
    "Windows.UI.Composition.DesktopWindowContentBridge",
    "Windows.UI.Core.CoreWindow",
    "Windows.UI.Input.InputSite.WindowClass",
    "WorkerW",
    "ClockButton",
    "TrayClockWClass",
    "TrayButton",
    "TrayShowDesktopButtonWClass",
    "SIBTrayButton",
    "ClaudeMonitor.Strip",
];

const TASKBAR_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Advanced");
/// How far the mouse has to go, in px, before a Ctrl click becomes a drag.
const DRAG_START: i32 = 4;
/// How often the width of Windows' own Widgets button is looked up again (it changes with the weather).
const WIDGETS_EVERY: Duration = Duration::from_secs(20);
/// The right edge of that button in the taskbar, 0 when there is none.
static WIDGETS_RIGHT: AtomicI32 = AtomicI32::new(0);
/// Whether that is needed since the last look.
static LEFT_USED: AtomicBool = AtomicBool::new(true);

/// One element of a strip's content, after the icon.
#[derive(Clone, PartialEq)]
enum Piece {
    Text(String, Rgb),
    /// A progress ring filled to this many percent.
    Ring(i32, Rgb),
}

/// A strip being moved with Ctrl and the mouse.
pub struct Drag {
    hwnd: HWND,
    /// The cursor when the button went down.
    from: POINT,
    /// The strip's top left corner then, in taskbar coordinates.
    origin: POINT,
    moved: bool,
}

/// What a strip shows; it is redrawn only when this changes.
#[derive(PartialEq)]
struct RenderKey {
    pieces: Vec<Piece>,
    dpi: u32,
    h: i32,
    light: bool,
    hover: bool,
    icon: Rgb,
    background: bool,
}

/// Where a strip was placed: notification area rect, taskbar rect, left, top, width, height.
type PlaceKey = ([i32; 4], [i32; 4], i32, i32, i32, i32);

/// One widget on the taskbar.
pub struct Strip {
    pub hwnd: HWND,
    /// The limits it shows, in order.
    keys: Vec<&'static str>,
    pub hover: bool,
    size: (i32, i32),
    rendered: Option<RenderKey>,
    last_place: Option<PlaceKey>,
}

/// Where widgets can go, in taskbar coordinates.
struct Space {
    /// The notification area and the taskbar, on screen.
    tray: RECT,
    bar: RECT,
    height: i32,
    scale: f32,
    /// The free space at the left end.
    left: (i32, i32),
    /// Where the strips on the right end.
    right_end: i32,
}

struct Scan {
    taskbar: HWND,
    found: Vec<(i32, i32)>,
}

/// Collects the horizontal extent of other programs' windows inside the taskbar.
unsafe extern "system" fn scan_child(hwnd: HWND, lp: LPARAM) -> BOOL {
    unsafe {
        let scan = &mut *(lp.0 as *mut Scan);
        if GetParent(hwnd).ok() != Some(scan.taskbar) || !IsWindowVisible(hwnd).as_bool() {
            return TRUE;
        }
        let mut name = [0u16; 128];
        let n = GetClassNameW(hwnd, &mut name).max(0) as usize;
        let class = String::from_utf16_lossy(&name[..n]);
        if TASKBAR_PARTS.contains(&class.as_str()) {
            return TRUE;
        }
        let mut r = RECT::default();
        let _ = GetWindowRect(hwnd, &mut r);
        let mut p = POINT { x: r.left, y: r.top };
        let _ = ScreenToClient(scan.taskbar, &mut p);
        scan.found.push((p.x, p.x + r.right - r.left));
        TRUE
    }
}

/// Moves `[left, left + width)` towards `side`'s free direction until it is clear of every range in `taken`:
/// leftwards from the notification area, rightwards from the left end.
fn avoid(taken: &[(i32, i32)], mut left: i32, width: i32, gap: i32, side: Side) -> i32 {
    while let Some(&(a, b)) = taken.iter().find(|&&(a, b)| a < left + width && b > left) {
        left = match side {
            Side::Right => a - width - gap,
            Side::Left => b + gap,
        };
    }
    left
}

/// The end of the taskbar a strip dropped at `x` belongs to and its distance from it: the nearest one, as long
/// as the strip fits in the `left` space (icons aligned left can take all of it).
fn dropped_at(x: i32, width: i32, left: (i32, i32), right_end: i32) -> (Side, i32) {
    let (from_left, from_right) = ((x - left.0).max(0), (right_end - x - width).max(0));
    if x + width <= left.1 && left.0 + width <= left.1 && from_left < from_right {
        (Side::Left, from_left)
    } else {
        (Side::Right, from_right)
    }
}

/// The strips' limits: every one of `shown` together, or each on its own.
fn groups(shown: Vec<&'static str>, separate: bool) -> Vec<Vec<&'static str>> {
    if separate && shown.len() > 1 { shown.into_iter().map(|k| vec![k]).collect() } else { vec![shown] }
}

/// The short name that tells separate widgets apart.
fn tag(key: &str) -> &'static str {
    match key {
        SESSION => "5h",
        WEEK => "7d",
        "seven_day_opus" => "Opus",
        "seven_day_sonnet" => "Sonnet",
        _ => "",
    }
}

/// Keeps `WIDGETS_RIGHT` up to date. On its own thread: the search waits for Explorer, and a thread that owns
/// windows must not do that. Starts with the app, so the value is there before a widget is first dragged.
pub fn watch_widgets_button() {
    std::thread::spawn(|| {
        let automation: Option<IUIAutomation> = unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()
        };
        let Some(automation) = automation else { return };
        loop {
            if read_dword(TASKBAR_KEY, "TaskbarDa") != Some(0) && LEFT_USED.swap(false, Ordering::Relaxed) {
                let right = element_right(&automation, "WidgetsButton");
                WIDGETS_RIGHT.store(right.unwrap_or(0), Ordering::Relaxed);
                if right.is_none() {
                    // At sign-in Explorer may not have built the button yet.
                    LEFT_USED.store(true, Ordering::Relaxed);
                }
            }
            std::thread::sleep(WIDGETS_EVERY);
        }
    });
}

/// The right edge of the taskbar element with this automation id, in taskbar coordinates.
fn element_right(automation: &IUIAutomation, id: &str) -> Option<i32> {
    unsafe {
        let taskbar = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()).ok()?;
        let root = automation.ElementFromHandle(taskbar).ok()?;
        let condition = automation.CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from(id)).ok()?;
        let rect = root.FindFirst(TreeScope_Descendants, &condition).ok()?.CurrentBoundingRectangle().ok()?;
        let mut p = POINT { x: rect.right, y: rect.top };
        let _ = ScreenToClient(taskbar, &mut p);
        (rect.right > rect.left).then_some(p.x)
    }
}

impl App {
    /// The limits to show on the taskbar, in display order.
    fn shown_limits(&self) -> Vec<&'static str> {
        let s = self.shared.lock().unwrap();
        // The extra weekly limits only show up when the plan reports them.
        let known = |key: &str| matches!(key, SESSION | WEEK) || s.items.as_ref().is_some_and(|i| find_limit(i, key).is_some());
        self.settings.limits.iter().filter(|(key, prefs)| prefs.show && known(key)).map(|(key, _)| *key).collect()
    }

    /// Makes sure every wanted strip exists as a child of the current taskbar (Explorer may have restarted).
    pub fn ensure_strips(&mut self) -> bool {
        unsafe {
            let taskbar = self.taskbar;
            let alive = |s: &Strip| IsWindow(Some(s.hwnd)).as_bool() && GetParent(s.hwnd).is_ok_and(|p| p == taskbar);
            if !IsWindow(Some(taskbar)).as_bool() || !self.strips.iter().all(alive) {
                self.destroy_strips();
                let Ok(taskbar) = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) else {
                    return false;
                };
                if FindWindowExW(Some(taskbar), None, w!("TrayNotifyWnd"), PCWSTR::null()).is_err() {
                    return false;
                }
                self.taskbar = taskbar;
            }
            let wanted = groups(self.shown_limits(), self.settings.separate);
            for extra in self.strips.drain(wanted.len().min(self.strips.len())..) {
                let _ = DestroyWindow(extra.hwnd);
            }
            for (i, keys) in wanted.into_iter().enumerate() {
                if let Some(strip) = self.strips.get_mut(i) {
                    strip.keys = keys;
                    continue;
                }
                match CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_NOACTIVATE,
                    STRIP_CLASS,
                    w!(""),
                    WS_CHILD | WS_CLIPSIBLINGS,
                    0,
                    0,
                    1,
                    1,
                    Some(self.taskbar),
                    None,
                    Some(self.hinst),
                    None,
                ) {
                    Ok(hwnd) => {
                        self.strips.push(Strip { hwnd, keys, hover: false, size: (0, 0), rendered: None, last_place: None })
                    }
                    Err(e) => {
                        log(&format!("CreateWindowExW: {}", e.message()));
                        return false;
                    }
                }
            }
            true
        }
    }

    pub fn destroy_strips(&mut self) {
        for strip in std::mem::take(&mut self.strips) {
            unsafe {
                if IsWindow(Some(strip.hwnd)).as_bool() {
                    let _ = DestroyWindow(strip.hwnd);
                }
            }
        }
    }

    pub fn hide_strips(&mut self) {
        for strip in &mut self.strips {
            unsafe {
                let _ = ShowWindow(strip.hwnd, SW_HIDE);
            }
            strip.last_place = None;
        }
    }

    /// Forgets what was drawn and where, so the next tick does both again.
    pub fn invalidate_strips(&mut self) {
        for strip in &mut self.strips {
            strip.rendered = None;
            strip.last_place = None;
        }
    }

    /// A strip's content after the icon: "42%", "•", "18%" (or "!" / "…"), and whether any of its limits is at
    /// its red level.
    fn strip_pieces(&self, keys: &[&'static str], light: bool) -> (Vec<Piece>, bool) {
        let fg: Rgb = if light { (0, 0, 0) } else { (255, 255, 255) };
        let dim: Rgb = if light { (110, 110, 110) } else { (150, 150, 150) };
        let mut out: Vec<Piece> = Vec::new();
        if let ([key], true) = (keys, self.strips.len() > 1) {
            out.push(Piece::Text(tag(key).into(), dim));
        }
        let s = self.shared.lock().unwrap();
        let Some(items) = &s.items else {
            out.push(if s.error.is_some() { Piece::Text("!".into(), low_color(light)) } else { Piece::Text("…".into(), dim) });
            return (out, false);
        };
        let stale = s.error.is_some();
        let style = self.settings.style;
        let mut red = false;
        for (i, key) in keys.iter().enumerate() {
            let level = self.settings.limit(key).red;
            let v = find_limit(items, key).map(|l| l.pct);
            red |= v.is_some_and(|p| p >= level as f64);
            if i > 0 && style == UsageStyle::Number {
                out.push(Piece::Text("•".into(), dim));
            }
            let color = if stale { dim } else { level_color(v, level, light, fg) };
            if style != UsageStyle::Number {
                out.push(Piece::Ring(v.unwrap_or(0.0).round() as i32, color));
            }
            if style != UsageStyle::Ring {
                out.push(Piece::Text(v.map_or("--".to_owned(), |p| format!("{p:.0}%")), color));
            }
        }
        (out, red && !stale)
    }

    pub fn render_strips(&mut self) {
        for i in 0..self.strips.len() {
            self.render_strip(i);
        }
    }

    pub fn render_strip(&mut self, index: usize) {
        let mut client = RECT::default();
        let _ = unsafe { GetClientRect(self.taskbar, &mut client) };
        let dpi = self.dpi();
        let scale = dpi as f32 / 96.0;
        let px = |v: f32| (v * scale).round() as i32;
        let h = (client.bottom - client.top).clamp(px(24.0), px(64.0));
        let light = light_taskbar();
        let hover = self.strips[index].hover;
        let (pieces, red) = self.strip_pieces(&self.strips[index].keys, light);
        let fg: Rgb = if light { (0, 0, 0) } else { (255, 255, 255) };
        let icon_rgb = if red && self.settings.red_icon {
            low_color(light)
        } else {
            match self.settings.icon_color {
                IconColor::Taskbar => fg,
                IconColor::Claude => ORANGE,
                IconColor::Rgb(c) => c,
            }
        };
        let background = self.settings.background;
        let key = RenderKey { pieces: pieces.clone(), dpi, h, light, hover, icon: icon_rgb, background };
        if self.strips[index].rendered.as_ref() == Some(&key) {
            return;
        }
        let font = Font::text(px(13.0), 400);
        let icon = glyph(px(16.0));
        let ring = px(16.0);
        let drawn: Vec<(Option<Mask>, &Piece)> = pieces
            .iter()
            .map(|p| match p {
                Piece::Text(t, _) => (Some(text_mask(t, font.0, light)), p),
                Piece::Ring(..) => (None, p),
            })
            .collect();
        let width = |m: &Option<Mask>| m.as_ref().map_or(ring, |m| m.w);
        let (pad, icon_gap, gap) = (px(8.0), px(5.0), px(5.0));
        let text_w: i32 = drawn.iter().map(|(m, _)| width(m)).sum::<i32>() + gap * (drawn.len() as i32 - 1).max(0);
        let w = pad + icon.w + if drawn.is_empty() { 0 } else { icon_gap + text_w } + pad;
        let Some(mut surface) = Surface::new(w, h) else {
            return;
        };
        {
            let mut c = surface.canvas();
            // Alpha 1 instead of 0 keeps the whole strip hoverable and clickable while staying invisible.
            c.px.fill([0, 0, 0, 1]);
            let rect = (0.0, px(4.0) as f32, w as f32, (h - 2 * px(4.0)) as f32);
            let mut plate = |color: Rgb, alpha: f32| {
                for y in 0..h {
                    for x in 0..w {
                        let cov = round_rect_cov(x, y, rect, 4.0 * scale);
                        if cov > 0.0 {
                            let i = (y * w + x) as usize;
                            c.px[i] = over(c.px[i], premul(color, (alpha * cov) as u8));
                        }
                    }
                }
            };
            if background {
                // Keeps the text readable on translucent or busy taskbars.
                plate(theme(light).bg, 220.0);
            }
            if hover {
                // The taskbar buttons' own hover plate: a faint rounded rectangle.
                if light { plate((0, 0, 0), 14.0) } else { plate((255, 255, 255), 21.0) }
            }
            c.mask_alpha(&icon, pad, (h - icon.h) / 2, icon_rgb, 1.0);
            let mut x = pad + icon.w + icon_gap;
            for (mask, piece) in &drawn {
                match (mask, piece) {
                    (Some(m), Piece::Text(_, color)) => c.mask_alpha(m, x, (h - m.h) / 2, *color, 1.0),
                    (_, Piece::Ring(pct, color)) => {
                        let fraction = *pct as f32 / 100.0;
                        c.ring((x, (h - ring) / 2), ring, 3.0 * scale, fraction, *color, (fg, 50));
                    }
                    _ => {}
                }
                x += width(mask) + gap;
            }
        }
        let strip = &mut self.strips[index];
        surface.present(strip.hwnd, None);
        strip.size = (w, h);
        strip.rendered = Some(key);
        strip.last_place = None;
    }

    /// The free ends of the space for widgets at the taskbar's left end, in taskbar coordinates: past the
    /// Widgets button up to the Start button, or past the icons when those are aligned left.
    fn left_space(&self, tray_left: i32, edge: i32) -> (i32, i32) {
        let part = |class: PCWSTR| unsafe {
            let hwnd = FindWindowExW(Some(self.taskbar), None, class, PCWSTR::null()).ok()?;
            let mut r = RECT::default();
            GetWindowRect(hwnd, &mut r).ok()?;
            let mut p = POINT { x: r.left, y: r.top };
            let _ = ScreenToClient(self.taskbar, &mut p);
            Some((p.x, p.x + r.right - r.left))
        };
        let start = part(w!("Start")).map_or(0, |s| s.0);
        let centered = read_dword(TASKBAR_KEY, "TaskbarAl") != Some(0) && start > 0;
        if !centered {
            return (part(w!("ReBarWindow32")).map_or(0, |r| r.1) + edge, tray_left);
        }
        if read_dword(TASKBAR_KEY, "TaskbarDa") == Some(0) {
            return (edge, start);
        }
        LEFT_USED.store(true, Ordering::Relaxed);
        (WIDGETS_RIGHT.load(Ordering::Relaxed) + edge, start)
    }

    /// The space for widgets and the taskbar's size, in taskbar coordinates; `None` for a vertical taskbar.
    /// The left end is left empty unless `with_left`.
    fn space(&self, with_left: bool) -> Option<Space> {
        unsafe {
            let tray = FindWindowExW(Some(self.taskbar), None, w!("TrayNotifyWnd"), PCWSTR::null()).ok()?;
            let (mut tr, mut bar, mut client) = (RECT::default(), RECT::default(), RECT::default());
            let _ = GetWindowRect(tray, &mut tr);
            let _ = GetWindowRect(self.taskbar, &mut bar);
            let _ = GetClientRect(self.taskbar, &mut client);
            if bar.bottom - bar.top > bar.right - bar.left {
                return None;
            }
            let scale = self.dpi() as f32 / 96.0;
            let px = |v: i32| (v as f32 * scale).round() as i32;
            let mut p = POINT { x: tr.left, y: bar.top };
            let _ = ScreenToClient(self.taskbar, &mut p);
            let left = if with_left { self.left_space(p.x, px(6)) } else { (0, 0) };
            Some(Space { tray: tr, bar, height: client.bottom, scale, left, right_end: p.x - px(2 + self.offset) })
        }
    }

    /// The side and offset of each strip, as chosen in the menu or by dragging.
    fn place_of(&self, strip: &Strip) -> (Side, i32) {
        strip.keys.first().map_or((self.settings.side, self.settings.offset_x), |key| self.settings.place_of(key))
    }

    /// Keeps the strips at their places, side by side in their display order and clear of other programs'
    /// widgets.
    pub fn place_strips(&mut self) {
        if self.drag.as_ref().is_some_and(|d| unsafe { GetCapture() } == d.hwnd) {
            return;
        }
        self.drag = None;
        let places: Vec<(Side, i32)> = self.strips.iter().map(|s| self.place_of(s)).collect();
        let Some(space) = self.space(places.iter().any(|p| p.0 == Side::Left)) else { return };
        let Space { tray: tr, bar, height, scale, .. } = space;
        let px = |v: i32| (v as f32 * scale).round() as i32;
        let mut scan = Scan { taskbar: self.taskbar, found: Vec::new() };
        unsafe {
            let _ = EnumChildWindows(Some(self.taskbar), Some(scan_child), LPARAM(&mut scan as *mut Scan as isize));
        }
        let mut taken = scan.found;
        taken.retain(|(a, b)| b - a < (bar.right - bar.left) / 2);

        let gap = px(4);
        let mut lefts: Vec<Option<i32>> = vec![None; self.strips.len()];
        // Moved strips go first, so the others make room for them. The rest fill up from their end of the
        // taskbar, which on the right means the last one first.
        let mut order: Vec<usize> = (0..self.strips.len()).collect();
        order.sort_by_key(|&i| {
            let (side, offset) = places[i];
            (offset == 0, offset, if side == Side::Left { i as i32 } else { -(i as i32) })
        });
        for i in order {
            let w = self.strips[i].size.0;
            let (side, offset) = places[i];
            let (from, to) = space.left;
            let on_left = avoid(&taken, from + px(offset), w, gap, Side::Left);
            // Without room before the icons the strip stays on the right.
            let x = if side == Side::Left && on_left + w <= to {
                on_left
            } else {
                let offset = if side == Side::Right { offset } else { 0 };
                let x = avoid(&taken, space.right_end - px(offset) - w, w, gap, Side::Right);
                if x < 0 { avoid(&taken, space.right_end - w, w, gap, Side::Right) } else { x }
            };
            lefts[i] = Some(x);
            taken.push((x, x + w));
        }

        let shift = px(self.settings.offset_y);
        for (strip, left) in self.strips.iter_mut().zip(lefts.into_iter().flatten()) {
            let (w, h) = strip.size;
            let top = ((height - h) / 2 + shift).clamp(0, (height - h).max(0));
            let key: PlaceKey =
                ([tr.left, tr.top, tr.right, tr.bottom], [bar.left, bar.top, bar.right, bar.bottom], left, top, w, h);
            unsafe {
                if strip.last_place == Some(key) && IsWindowVisible(strip.hwnd).as_bool() {
                    continue;
                }
                strip.last_place = Some(key);
                let _ = SetWindowPos(strip.hwnd, None, left, top, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
            }
        }
    }

    /// Ctrl and the left button went down on a strip: it follows the mouse until the button goes up.
    pub fn start_drag(&mut self, index: usize) {
        let hwnd = self.strips[index].hwnd;
        self.hide_card();
        let mut r = RECT::default();
        unsafe {
            let _ = GetWindowRect(hwnd, &mut r);
            let mut origin = POINT { x: r.left, y: r.top };
            let _ = ScreenToClient(self.taskbar, &mut origin);
            SetCapture(hwnd);
            self.drag = Some(Drag { hwnd, from: cursor_pos(), origin, moved: false });
        }
    }

    /// Moves the strip being dragged; false when there is none.
    pub fn drag_move(&mut self) -> bool {
        let pt = cursor_pos();
        let Some(drag) = &mut self.drag else { return false };
        let Some(strip) = self.strips.iter().find(|s| s.hwnd == drag.hwnd) else { return false };
        let (dx, dy) = (pt.x - drag.from.x, pt.y - drag.from.y);
        drag.moved |= dx.abs().max(dy.abs()) >= DRAG_START;
        if drag.moved {
            let mut client = RECT::default();
            let (w, h) = strip.size;
            unsafe {
                let _ = GetClientRect(self.taskbar, &mut client);
                let x = (drag.origin.x + dx).clamp(0, (client.right - w).max(0));
                let y = (drag.origin.y + dy).clamp(0, (client.bottom - h).max(0));
                SetCursor(LoadCursorW(None, IDC_SIZEALL).ok());
                let _ = SetWindowPos(drag.hwnd, Some(HWND_TOP), x, y, 0, 0, SWP_NOACTIVATE | SWP_NOSIZE);
            }
        }
        true
    }

    /// Drops the strip being dragged and saves its place; false when none was moved.
    pub fn end_drag(&mut self) -> bool {
        let Some(drag) = self.drag.take() else { return false };
        if !drag.moved {
            unsafe {
                let _ = ReleaseCapture();
            }
            return false;
        }
        let mut r = RECT::default();
        unsafe {
            let _ = GetWindowRect(drag.hwnd, &mut r);
            let _ = ReleaseCapture();
        }
        let key = self.strips.iter().find(|s| s.hwnd == drag.hwnd).map(|s| s.keys.first().copied());
        if let (Some(key), Some(space)) = (key, self.space(true)) {
            let mut p = POINT { x: r.left, y: r.top };
            let _ = unsafe { ScreenToClient(self.taskbar, &mut p) };
            let unscaled = |v: i32| (v as f32 / space.scale).round() as i32;
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            let (side, offset) = dropped_at(p.x, w, space.left, space.right_end);
            let offset = unscaled(offset).clamp(0, POSITION_MAX);
            let s = &mut self.settings;
            s.offset_y = unscaled(p.y - (space.height - h) / 2).clamp(-HEIGHT_MAX, HEIGHT_MAX);
            match s.limits.iter_mut().find(|(k, _)| s.separate && Some(*k) == key) {
                Some((_, prefs)) => (prefs.side, prefs.offset) = (Some(side), offset),
                None => (s.side, s.offset_x) = (side, offset),
            }
            s.save();
        }
        self.invalidate_strips();
        self.tick();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_step_away_from_other_widgets() {
        let taken = [(6, 50), (54, 98)];
        assert_eq!(avoid(&taken, 6, 60, 4, Side::Left), 102);
        assert_eq!(avoid(&taken, 200, 60, 4, Side::Left), 200);
        assert_eq!(avoid(&[(900, 950)], 920, 60, 4, Side::Right), 836);
        assert_eq!(avoid(&[(900, 950), (800, 850)], 920, 60, 4, Side::Right), 736);
    }

    #[test]
    fn dropped_strips_belong_to_the_nearest_end() {
        let left = (6, 695);
        assert_eq!(dropped_at(106, 80, left, 1604), (Side::Left, 100));
        assert_eq!(dropped_at(1300, 80, left, 1604), (Side::Right, 224));
        // Over the Start button there is no room on the left.
        assert_eq!(dropped_at(650, 80, left, 1604), (Side::Right, 874));
        assert_eq!(dropped_at(1700, 80, left, 1604), (Side::Right, 0));
        // No space at all on the left.
        assert_eq!(dropped_at(1000, 80, (1610, 1604), 1602), (Side::Right, 522));
    }

    #[test]
    fn limits_are_grouped_or_split() {
        assert_eq!(groups(vec![SESSION, WEEK], false), [vec![SESSION, WEEK]]);
        assert_eq!(groups(vec![SESSION, WEEK], true), [vec![SESSION], vec![WEEK]]);
        assert_eq!(groups(vec![WEEK], true), [vec![WEEK]]);
        assert_eq!(groups(Vec::new(), true), [Vec::<&str>::new()]);
    }
}
