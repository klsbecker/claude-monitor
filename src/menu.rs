//! The context menu (click on the strip or the icon) and its commands.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use windows::Win32::Foundation::{COLORREF, HWND, SYSTEMTIME};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{IDYES, MB_ICONWARNING, MB_YESNO, MessageBoxW, SW_SHOWNORMAL};
use windows::core::{PCWSTR, w};

use crate::api::{LIMIT_KEYS, Limit, SESSION, WEEK, default_config_dir, find_config_dirs, find_limit, label};
use crate::app::{change_settings, cursor_pos, quit, with_app};
use crate::gfx::{ORANGE, Rgb};
use crate::history;
use crate::i18n::{Lang, fill, tr};
use crate::popup::{self, Entry, Icon, Item, Mark};
use crate::registry::{autostart_enabled, set_autostart};
use crate::settings::{
    COLOR_PRESETS, DEFAULT_RED, DEFAULT_WARN, INTERVALS, IconColor, LimitPrefs, RED_LEVELS, Settings, Side, UsageStyle,
    WARN_LEVELS,
};
use crate::time::{hm, parse_iso_unix, when};
use crate::util::{home, wide};

pub const REPO_URL: &str = "https://github.com/klsbecker/claude-monitor";

const CMD_REFRESH: usize = 1;
const CMD_AUTOSTART: usize = 2;
const CMD_QUIT: usize = 3;
const CMD_LOGIN: usize = 4;
const CMD_WEB: usize = 5;
const CMD_BACKGROUND: usize = 6;
const CMD_RED_ICON: usize = 7;
const CMD_CLEAR: usize = 8;
const CMD_COLOR_TASKBAR: usize = 9;
const CMD_COLOR_CLAUDE: usize = 10;
const CMD_COLOR_CUSTOM: usize = 11;
const CMD_ABOUT: usize = 12;
const CMD_AUTO_UPDATE: usize = 13;
const CMD_CHECK_UPDATES: usize = 14;
const CMD_SEPARATE: usize = 15;
/// One per entry of `SIDES`.
const CMD_SIDE_FIRST: usize = 16;
const CMD_RESET_POSITION: usize = 20;
/// One per entry of `UsageStyle::ALL`.
const CMD_STYLE_FIRST: usize = 21;
const CMD_INTERVAL_FIRST: usize = 60;
const CMD_TRAY_ICON: usize = 70;
const CMD_COLOR_PRESET: usize = 71;
const CMD_LANG_AUTO: usize = 80;
const CMD_LANG_FIRST: usize = 81;
const CMD_CONFIG_DEFAULT: usize = 90;
const CMD_CONFIG_CHOOSE: usize = 91;
const CMD_CONFIG_FIRST: usize = 92;
const CONFIG_MAX: usize = 8;
/// Per-limit items: CMD_LIMIT_BASE + limit index * CMD_LIMIT_STRIDE + one of the LIMIT_* offsets.
const CMD_LIMIT_BASE: usize = 100;
const CMD_LIMIT_STRIDE: usize = 20;
const LIMIT_SHOW: usize = 0;
const LIMIT_RESET: usize = 1;
const LIMIT_RED: usize = 2;
const LIMIT_WARN: usize = 10;
const LIMIT_SIDE: usize = 16;

const SIDES: [Side; 2] = [Side::Left, Side::Right];

fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().trim_end_matches('\\').eq_ignore_ascii_case(b.to_string_lossy().trim_end_matches('\\'))
}

/// `path` with the home folder shortened to `~`.
fn tilde(path: &Path) -> String {
    match path.strip_prefix(home()) {
        Ok(rest) => format!("~\\{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// The folders listed besides the default: those with a sign-in found in the home folder, plus the chosen one.
fn config_folders(chosen: Option<&PathBuf>) -> Vec<PathBuf> {
    let default = default_config_dir();
    let mut folders: Vec<PathBuf> = find_config_dirs().into_iter().filter(|d| !same_path(d, &default)).collect();
    if let Some(c) = chosen
        && !folders.iter().any(|d| same_path(d, c))
    {
        folders.push(c.clone());
    }
    folders.truncate(CONFIG_MAX);
    folders
}

pub fn open_url(url: &str) {
    let url = wide(url);
    unsafe {
        let _ = ShellExecuteW(None, w!("open"), PCWSTR(url.as_ptr()), None, None, SW_SHOWNORMAL);
    }
}

/// The Windows icon font's characters used in the menu.
mod glyphs {
    pub const GLOBE: char = '\u{E774}';
    pub const REFRESH: char = '\u{E72C}';
    pub const CLOCK: char = '\u{E823}';
    pub const STOPWATCH: char = '\u{E916}';
    pub const CALENDAR: char = '\u{E787}';
    pub const EYE: char = '\u{E7B3}';
    pub const WARNING: char = '\u{E7BA}';
    pub const BELL: char = '\u{EA8F}';
    pub const RESET: char = '\u{E777}';
    pub const TASKBAR: char = '\u{E90E}';
    pub const SEPARATE: char = '\u{E8A9}';
    pub const SIDE_LEFT: char = '\u{E90C}';
    pub const SIDE_RIGHT: char = '\u{E90D}';
    pub const UNDO: char = '\u{E7A7}';
    pub const RING: char = '\u{EA3A}';
    pub const PIN: char = '\u{E718}';
    pub const PALETTE: char = '\u{E790}';
    pub const COLOR: char = '\u{EF3C}';
    pub const BACKGROUND: char = '\u{E7F4}';
    pub const SETTINGS: char = '\u{E713}';
    pub const FOLDER: char = '\u{E8B7}';
    pub const LANGUAGE: char = '\u{F2B7}';
    pub const SIGN_IN: char = '\u{E77B}';
    pub const POWER: char = '\u{E7E8}';
    pub const DELETE: char = '\u{E74D}';
    pub const UPDATES: char = '\u{E896}';
    pub const SYNC: char = '\u{E895}';
    pub const INFO: char = '\u{E946}';
    pub const QUIT: char = '\u{E711}';
}
use glyphs::*;

/// What the menu shows besides the settings.
struct Facts {
    items: Vec<Limit>,
    error: Option<String>,
    updated: Option<SYSTEMTIME>,
    settings: Settings,
    folders: Vec<PathBuf>,
}

fn facts() -> Option<Facts> {
    with_app(|a| {
        let s = a.shared.lock().unwrap();
        let (items, error, updated) = (s.items.clone().unwrap_or_default(), s.error.clone(), s.updated);
        let folders = config_folders(a.settings.config_dir.as_ref());
        Facts { items, error, updated, settings: a.settings.clone(), folders }
    })
}

/// The usage at the top: each limit with its bar, the last error and when it was read.
fn header(f: &Facts) -> Vec<Item> {
    let mut out: Vec<Item> = f
        .items
        .iter()
        .map(|l| {
            let reset = l.reset.as_deref().and_then(parse_iso_unix);
            Item::Usage {
                label: label(&l.key).to_owned(),
                detail: reset.map(|at| fill(tr().resets, &[("when", &when(at))])).unwrap_or_default(),
                pct: l.pct,
                alert: l.pct >= f.settings.limit(&l.key).red as f64,
            }
        })
        .collect();
    if let Some(e) = &f.error {
        // An HTTP error carries the whole response; its first line is enough here.
        let line: String = e.lines().next().unwrap_or_default().chars().take(60).collect();
        out.push(Item::Note(fill(tr().error, &[("error", &line)])));
    }
    match &f.updated {
        Some(t) => out.push(Item::Note(fill(tr().checked_at, &[("time", &hm(t))]))),
        None => out.push(Item::Note(tr().loading.into())),
    }
    out
}

fn limit_menu(i: usize, key: &str, prefs: &LimitPrefs, settings: &Settings) -> Vec<Item> {
    let t = tr();
    let id = |item: usize| CMD_LIMIT_BASE + i * CMD_LIMIT_STRIDE + item;
    let red = RED_LEVELS.iter().enumerate().map(|(j, v)| {
        let def = if *v == DEFAULT_RED { t.default_suffix } else { "" };
        Entry::choice(id(LIMIT_RED + j), format!("{v}%{def}"), *v == prefs.red).into()
    });
    let warn = WARN_LEVELS.iter().enumerate().map(|(j, v)| {
        let label = match *v {
            0 => t.never.to_owned(),
            v if v == DEFAULT_WARN => format!("{v}%{}", t.default_suffix),
            v => format!("{v}%"),
        };
        Entry::choice(id(LIMIT_WARN + j), label, *v == prefs.warn).into()
    });
    let warn_label =
        if prefs.warn == 0 { t.menu_warn_never.to_owned() } else { fill(t.menu_warn_at, &[("pct", &prefs.warn.to_string())]) };
    let mut out: Vec<Item> = vec![Entry::switch(id(LIMIT_SHOW), Icon::Glyph(EYE), t.menu_show, prefs.show).into()];
    if settings.separate {
        let side = settings.place_of(key).0;
        out.push(
            Entry::submenu(side_icon(side), t.menu_side, side_choices(side, id(LIMIT_SIDE)))
                .enabled(prefs.show && !settings.tray_icon)
                .into(),
        );
    }
    let red_label = fill(t.menu_red_from, &[("pct", &prefs.red.to_string())]);
    out.push(Entry::submenu(Icon::Glyph(WARNING), red_label, red.collect()).into());
    out.push(Entry::submenu(Icon::Glyph(BELL), warn_label, warn.collect()).into());
    out.push(Entry::switch(id(LIMIT_RESET), Icon::Glyph(RESET), t.menu_notify_reset, prefs.notify_reset).into());
    out
}

fn side_icon(side: Side) -> Icon {
    Icon::Glyph(if side == Side::Left { SIDE_LEFT } else { SIDE_RIGHT })
}

/// Left and right, as commands `first` and `first + 1`.
fn side_choices(side: Side, first: usize) -> Vec<Item> {
    SIDES
        .iter()
        .enumerate()
        .map(|(j, s)| {
            let name = if *s == Side::Left { tr().side_left } else { tr().side_right };
            Entry::choice(first + j, name, *s == side).icon(side_icon(*s)).into()
        })
        .collect()
}

fn taskbar_menu(s: &Settings) -> Vec<Item> {
    let t = tr();
    let strip = !s.tray_icon;
    // Everything but the last entry only changes the strips, which icon mode hides.
    vec![
        Entry::switch(CMD_SEPARATE, Icon::Glyph(SEPARATE), t.menu_separate, s.separate).enabled(strip).into(),
        Entry::submenu(side_icon(s.side), t.menu_side, side_choices(s.side, CMD_SIDE_FIRST)).enabled(strip).into(),
        Entry::new(CMD_RESET_POSITION, Icon::Glyph(UNDO), t.menu_reset_position).stay().enabled(strip && s.moved()).into(),
        Item::Note(t.drag_hint.into()),
        Item::Separator,
        Entry::switch(CMD_TRAY_ICON, Icon::Glyph(PIN), t.menu_tray_icon, s.tray_icon).into(),
    ]
}

fn appearance_menu(s: &Settings) -> Vec<Item> {
    let t = tr();
    let c = s.icon_color;
    let mut colors: Vec<Item> = vec![
        Entry::choice(CMD_COLOR_TASKBAR, t.color_taskbar, c == IconColor::Taskbar).into(),
        Entry::choice(CMD_COLOR_CLAUDE, t.color_claude, c == IconColor::Claude).icon(Icon::Swatch(ORANGE)).into(),
        Item::Separator,
    ];
    let mut preset = false;
    for (j, (rgb, name)) in COLOR_PRESETS.iter().zip(t.color_presets).enumerate() {
        let on = c == IconColor::Rgb(*rgb);
        preset |= on;
        colors.push(Entry::choice(CMD_COLOR_PRESET + j, name, on).icon(Icon::Swatch(*rgb)).into());
    }
    colors.push(Item::Separator);
    let custom = match c {
        IconColor::Rgb(rgb) if !preset => Some(rgb),
        _ => None,
    };
    let entry = Entry::new(CMD_COLOR_CUSTOM, custom.map_or(Icon::None, Icon::Swatch), t.color_custom);
    colors.push(Entry { mark: Mark::Check(custom.is_some()), ..entry }.into());
    let strip = !s.tray_icon;
    let styles = UsageStyle::ALL.iter().zip(t.usage_styles).enumerate();
    let styles = styles.map(|(j, (style, name))| Entry::choice(CMD_STYLE_FIRST + j, name, *style == s.style).into());
    vec![
        Entry::submenu(Icon::Glyph(RING), t.menu_usage_style, styles.collect()).enabled(strip).into(),
        Entry::submenu(Icon::Glyph(COLOR), t.menu_icon_color, colors).enabled(strip).into(),
        Entry::switch(CMD_RED_ICON, Icon::Glyph(WARNING), t.menu_red_icon, s.red_icon).enabled(strip).into(),
        Entry::switch(CMD_BACKGROUND, Icon::Glyph(BACKGROUND), t.menu_background, s.background).enabled(strip).into(),
    ]
}

fn settings_menu(f: &Facts) -> Vec<Item> {
    let (t, s) = (tr(), &f.settings);
    let default = fill(t.config_default, &[("path", &tilde(&default_config_dir()))]);
    let mut folders: Vec<Item> = vec![Entry::choice(CMD_CONFIG_DEFAULT, default, s.config_dir.is_none()).into()];
    for (j, dir) in f.folders.iter().enumerate() {
        let on = s.config_dir.as_ref().is_some_and(|c| same_path(c, dir));
        folders.push(Entry::choice(CMD_CONFIG_FIRST + j, tilde(dir), on).into());
    }
    folders.push(Item::Separator);
    folders.push(Entry::new(CMD_CONFIG_CHOOSE, Icon::None, t.config_choose).into());

    let mut languages: Vec<Item> =
        vec![Entry::choice(CMD_LANG_AUTO, t.language_auto, s.language.is_none()).into(), Item::Separator];
    for (j, l) in Lang::ALL.iter().enumerate() {
        languages.push(Entry::choice(CMD_LANG_FIRST + j, l.native_name(), s.language == Some(*l)).into());
    }
    vec![
        Entry::switch(CMD_AUTOSTART, Icon::Glyph(POWER), t.menu_autostart, autostart_enabled()).into(),
        Entry::submenu(Icon::Glyph(LANGUAGE), t.menu_language, languages).into(),
        Item::Separator,
        Entry::submenu(Icon::Glyph(FOLDER), t.menu_config_dir, folders).into(),
        Entry::new(CMD_LOGIN, Icon::Glyph(SIGN_IN), t.menu_sign_in).into(),
        Entry::new(CMD_CLEAR, Icon::Glyph(DELETE), t.menu_clear_history).into(),
    ]
}

fn minutes(m: u32) -> String {
    if m == 1 { tr().one_minute.to_owned() } else { fill(tr().minutes, &[("n", &m.to_string())]) }
}

fn build(f: &Facts) -> Vec<Item> {
    let (t, s) = (tr(), &f.settings);
    let mut out = header(f);
    out.push(Item::Separator);
    out.push(Entry::new(CMD_REFRESH, Icon::Glyph(REFRESH), t.menu_refresh).into());
    let intervals = INTERVALS.iter().enumerate();
    let intervals = intervals.map(|(i, m)| Entry::choice(CMD_INTERVAL_FIRST + i, minutes(*m), *m == s.interval).into());
    out.push(Entry::submenu(Icon::Glyph(CLOCK), t.menu_interval, intervals.collect()).value(minutes(s.interval)).into());
    out.push(Entry::new(CMD_WEB, Icon::Glyph(GLOBE), t.menu_web).into());
    out.push(Item::Separator);
    for (i, (key, prefs)) in s.limits.iter().enumerate() {
        if matches!(*key, SESSION | WEEK) || find_limit(&f.items, key).is_some() {
            let icon = Icon::Glyph(if *key == SESSION { STOPWATCH } else { CALENDAR });
            out.push(Entry::submenu(icon, label(key), limit_menu(i, key, prefs, s)).into());
        }
    }
    out.push(Item::Separator);
    out.push(Entry::submenu(Icon::Glyph(TASKBAR), t.menu_taskbar, taskbar_menu(s)).into());
    out.push(Entry::submenu(Icon::Glyph(PALETTE), t.menu_appearance, appearance_menu(s)).into());
    out.push(Entry::submenu(Icon::Glyph(SETTINGS), t.menu_settings, settings_menu(f)).into());
    let updates = vec![
        Entry::new(CMD_CHECK_UPDATES, Icon::Glyph(SYNC), t.menu_check_updates).into(),
        Entry::switch(CMD_AUTO_UPDATE, Icon::Glyph(UPDATES), t.menu_auto_update, s.auto_update).into(),
    ];
    let version = concat!("v", env!("CARGO_PKG_VERSION"));
    out.push(Entry::submenu(Icon::Glyph(UPDATES), t.menu_updates, updates).value(version).into());
    out.push(Item::Separator);
    out.push(Entry::new(CMD_ABOUT, Icon::Glyph(INFO), fill(t.menu_about, &[("version", version)])).into());
    out.push(Entry::new(CMD_QUIT, Icon::Glyph(QUIT), t.menu_quit).into());
    out
}

/// Shows the menu at the cursor and runs the chosen commands.
pub fn show() {
    let Some((main, hinst, dpi, wake)) = with_app(|a| {
        a.hide_card();
        (a.main, a.hinst, a.dpi(), a.wake.clone())
    }) else {
        return;
    };
    let items = || facts().map(|f| build(&f)).unwrap_or_default();
    let command = |id: usize| {
        let folders = facts().map(|f| f.folders).unwrap_or_default();
        run(id, main, &wake, &folders);
    };
    if let Some(id) = popup::track(hinst, dpi, cursor_pos(), &items, &mut |id| command(id)) {
        command(id);
    }
}

/// The folder picker; `None` when cancelled.
fn pick_folder(owner: HWND, initial: &Path) -> Option<PathBuf> {
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
    use windows::Win32::UI::Shell::{
        FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName,
        SIGDN_FILESYSPATH,
    };
    use windows::core::HSTRING;
    unsafe {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        dialog.SetOptions(dialog.GetOptions().ok()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM).ok()?;
        if let Ok(folder) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(initial.as_os_str()), None) {
            let _ = dialog.SetFolder(&folder);
        }
        dialog.Show(Some(owner)).ok()?;
        let name = dialog.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = name.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(name.0 as *const _));
        path
    }
}

/// Reads the sign-in from `dir` (`None`: Claude Code's own folder) and reads the usage again right away.
fn set_config_dir(dir: Option<PathBuf>, wake: &Sender<()>) {
    change_settings(|s| s.config_dir = dir);
    let _ = wake.send(());
}

fn pick_color(main: HWND, initial: Rgb) -> Option<Rgb> {
    use windows::Win32::UI::Controls::Dialogs::{CC_FULLOPEN, CC_RGBINIT, CHOOSECOLORW, ChooseColorW};
    let mut custom = [COLORREF(0x00FF_FFFF); 16];
    let (r, g, b) = initial;
    let mut cc = CHOOSECOLORW {
        lStructSize: size_of::<CHOOSECOLORW>() as u32,
        hwndOwner: main,
        rgbResult: COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16),
        lpCustColors: custom.as_mut_ptr(),
        Flags: CC_FULLOPEN | CC_RGBINIT,
        ..Default::default()
    };
    if !unsafe { ChooseColorW(&mut cc) }.as_bool() {
        return None;
    }
    let c = cc.rgbResult.0;
    Some((c as u8, (c >> 8) as u8, (c >> 16) as u8))
}

fn clear_history(main: HWND) {
    let text = wide(tr().clear_history_confirm);
    let answer = unsafe { MessageBoxW(Some(main), PCWSTR(text.as_ptr()), w!("Claude Monitor"), MB_YESNO | MB_ICONWARNING) };
    if answer == IDYES {
        history::clear();
        with_app(|a| {
            a.shared.lock().unwrap().history.clear();
            a.tick();
        });
    }
}

fn run(cmd: usize, main: HWND, wake: &Sender<()>, folders: &[PathBuf]) {
    let in_range = |first: usize, n: usize| (first..first + n).contains(&cmd).then(|| cmd - first);
    match cmd {
        CMD_REFRESH => {
            let _ = wake.send(());
        }
        CMD_WEB => open_url("https://claude.ai/settings/usage"),
        CMD_ABOUT => open_url(REPO_URL),
        CMD_AUTOSTART => set_autostart(!autostart_enabled()),
        CMD_LOGIN => crate::login::offer(main),
        CMD_BACKGROUND => change_settings(|s| s.background = !s.background),
        CMD_TRAY_ICON => change_settings(|s| s.tray_icon = !s.tray_icon),
        CMD_AUTO_UPDATE => change_settings(|s| s.auto_update = !s.auto_update),
        CMD_RED_ICON => change_settings(|s| s.red_icon = !s.red_icon),
        CMD_COLOR_TASKBAR => change_settings(|s| s.icon_color = IconColor::Taskbar),
        CMD_COLOR_CLAUDE => change_settings(|s| s.icon_color = IconColor::Claude),
        CMD_COLOR_CUSTOM => {
            let initial = with_app(|a| match a.settings.icon_color {
                IconColor::Rgb(c) => c,
                _ => ORANGE,
            })
            .unwrap_or(ORANGE);
            if let Some(c) = pick_color(main, initial) {
                change_settings(|s| s.icon_color = IconColor::Rgb(c));
            }
        }
        CMD_CHECK_UPDATES => crate::update::check_now(),
        CMD_SEPARATE => change_settings(|s| s.separate = !s.separate),
        CMD_RESET_POSITION => change_settings(|s| s.reset_places(None)),
        CMD_LANG_AUTO => change_settings(|s| s.language = None),
        CMD_CONFIG_DEFAULT => set_config_dir(None, wake),
        CMD_CONFIG_CHOOSE => {
            if let Some(dir) = pick_folder(main, &crate::api::config_dir()) {
                let dir = if same_path(&dir, &default_config_dir()) { None } else { Some(dir) };
                set_config_dir(dir, wake);
            }
        }
        CMD_CLEAR => clear_history(main),
        CMD_QUIT => quit(),
        _ => {
            if let Some(j) = in_range(CMD_COLOR_PRESET, COLOR_PRESETS.len()) {
                change_settings(|s| s.icon_color = IconColor::Rgb(COLOR_PRESETS[j]));
            } else if let Some(j) = in_range(CMD_SIDE_FIRST, SIDES.len()) {
                // The choice for all widgets replaces the ones made for each.
                change_settings(|s| s.reset_places(Some(SIDES[j])));
            } else if let Some(j) = in_range(CMD_STYLE_FIRST, UsageStyle::ALL.len()) {
                change_settings(|s| s.style = UsageStyle::ALL[j]);
            } else if let Some(j) = in_range(CMD_INTERVAL_FIRST, INTERVALS.len()) {
                change_settings(|s| s.interval = INTERVALS[j]);
            } else if let Some(j) = in_range(CMD_CONFIG_FIRST, folders.len()) {
                set_config_dir(Some(folders[j].clone()), wake);
            } else if let Some(j) = in_range(CMD_LANG_FIRST, Lang::ALL.len()) {
                change_settings(|s| s.language = Some(Lang::ALL[j]));
            } else if let Some(rel) = in_range(CMD_LIMIT_BASE, LIMIT_KEYS.len() * CMD_LIMIT_STRIDE) {
                let (i, item) = (rel / CMD_LIMIT_STRIDE, rel % CMD_LIMIT_STRIDE);
                change_settings(|s| {
                    let p = &mut s.limits[i].1;
                    match item {
                        LIMIT_SHOW => p.show = !p.show,
                        LIMIT_RESET => p.notify_reset = !p.notify_reset,
                        x if (LIMIT_SIDE..LIMIT_SIDE + SIDES.len()).contains(&x) => {
                            (p.side, p.offset) = (Some(SIDES[x - LIMIT_SIDE]), 0);
                        }
                        x if (LIMIT_RED..LIMIT_RED + RED_LEVELS.len()).contains(&x) => p.red = RED_LEVELS[x - LIMIT_RED],
                        x if (LIMIT_WARN..LIMIT_WARN + WARN_LEVELS.len()).contains(&x) => p.warn = WARN_LEVELS[x - LIMIT_WARN],
                        _ => {}
                    }
                });
            }
        }
    }
}
