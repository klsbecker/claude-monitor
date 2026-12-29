//! Self-update: checks the latest GitHub release, swaps in the new exe and restarts, then shows the release notes.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
use windows::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MB_YESNO, MESSAGEBOX_RESULT, MESSAGEBOX_STYLE,
    MessageBoxW,
};
use windows::core::{PCWSTR, w};

use crate::http;
use crate::i18n::{fill, tr};
use crate::menu::{REPO_URL, open_url};
use crate::util::{data_dir, log, wide};

/// Whether the menu has automatic updates on; read by the update thread before each check.
pub static AUTO_UPDATE: AtomicBool = AtomicBool::new(true);

/// Held during a check, so the automatic and the manual one never install at the same time.
static CHECKING: Mutex<()> = Mutex::new(());
/// Held by a manual check until its answer is read, so more clicks do not queue more boxes.
static ASKED: Mutex<()> = Mutex::new(());
/// The new version is in place and starting; this instance is about to be replaced.
static INSTALLED: AtomicBool = AtomicBool::new(false);

const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
/// After a failed check, such as without network at sign-in.
const RETRY_AFTER: Duration = Duration::from_secs(30 * 60);
const ASSET: &str = "ClaudeMonitor.exe";
const NOTES_FILE: &str = "whats-new.txt";
/// Keeps the notes box a sensible size.
const NOTES_MAX_CHARS: usize = 1800;

struct Release {
    version: String,
    notes: String,
}

/// `1.2.3` or `v1.2.3` as a comparable triple.
fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.trim().trim_start_matches('v').split('.').map(|p| p.parse::<u32>().ok());
    let v = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(v)
}

fn latest_release() -> Result<Release, String> {
    let (status, body) = http::get(
        w!("api.github.com"),
        w!("/repos/klsbecker/claude-monitor/releases/latest"),
        "Accept: application/vnd.github+json\r\n",
    )?;
    if status != 200 {
        return Err(format!("release lookup: HTTP {status}"));
    }
    let v: serde_json::Value = serde_json::from_slice(&body).map_err(|e| format!("release lookup: {e}"))?;
    let version = v["tag_name"].as_str().ok_or("release lookup: no tag_name")?.trim_start_matches('v').to_owned();
    Ok(Release { version, notes: v["body"].as_str().unwrap_or_default().to_owned() })
}

fn download(version: &str, file: &str) -> Result<Vec<u8>, String> {
    let path = wide(&format!("/klsbecker/claude-monitor/releases/download/v{version}/{file}"));
    let (status, body) = http::get(w!("github.com"), PCWSTR(path.as_ptr()), "")?;
    if status != 200 {
        return Err(format!("download {file}: HTTP {status}"));
    }
    Ok(body)
}

fn sha256_hex(data: &[u8]) -> Result<String, String> {
    let mut out = [0u8; 32];
    let status = unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut out) };
    if status.0 != 0 {
        return Err(format!("sha256: status {:#x}", status.0));
    }
    Ok(out.iter().map(|b| format!("{b:02x}")).collect())
}

/// The hash listed for `ASSET` in a `SHA256SUMS.txt` (`<hash>  <file>` lines).
fn expected_hash(sums: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        let (hash, name) = (it.next()?, it.next()?);
        (name.trim_start_matches('*') == ASSET).then(|| hash.to_ascii_lowercase())
    })
}

/// Markdown release notes as plain text for a message box.
fn plain_notes(md: &str) -> String {
    let text: Vec<String> = md
        .lines()
        .map(|l| {
            let t = l.trim_end();
            if let Some(h) = t.trim_start_matches('#').strip_prefix(' ').filter(|_| t.starts_with('#')) {
                h.to_owned()
            } else if let Some(item) = t.strip_prefix("- ") {
                format!("• {item}")
            } else {
                t.to_owned()
            }
        })
        .collect();
    let joined = text.join("\n").trim().replace("**", "");
    if joined.chars().count() > NOTES_MAX_CHARS {
        format!("{}…", joined.chars().take(NOTES_MAX_CHARS).collect::<String>().trim_end())
    } else {
        joined
    }
}

/// An exe run from a cargo `target` folder is a development build: never overwrite it.
fn updatable_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dev = exe.components().any(|c| c.as_os_str().eq_ignore_ascii_case("target"));
    (!dev).then_some(exe)
}

/// Downloads and verifies `release`, swaps it in for the running exe and starts it, which takes over from
/// this instance. The running exe cannot be overwritten, but it can be renamed.
fn install(exe: &PathBuf, release: &Release) -> Result<(), String> {
    let bytes = download(&release.version, ASSET)?;
    let sums = String::from_utf8_lossy(&download(&release.version, "SHA256SUMS.txt")?).into_owned();
    let want = expected_hash(&sums).ok_or("SHA256SUMS.txt has no entry for the exe")?;
    let got = sha256_hex(&bytes)?;
    if got != want {
        return Err(format!("checksum mismatch (expected {want}, got {got})"));
    }
    let fresh = exe.with_extension("new");
    let old = exe.with_extension("old");
    std::fs::write(&fresh, &bytes).map_err(|e| format!("writing {}: {e}", fresh.display()))?;
    let _ = std::fs::remove_file(&old);
    std::fs::rename(exe, &old).map_err(|e| format!("renaming the running exe: {e}"))?;
    if let Err(e) = std::fs::rename(&fresh, exe) {
        let _ = std::fs::rename(&old, exe);
        return Err(format!("moving the new exe in place: {e}"));
    }
    let notes = format!("{}\n{}", release.version, plain_notes(&release.notes));
    let _ = std::fs::write(data_dir().join(NOTES_FILE), notes);
    log(&format!("updating to v{}", release.version));
    std::process::Command::new(exe).args(std::env::args().skip(1)).spawn().map_err(|e| format!("starting the new exe: {e}"))?;
    INSTALLED.store(true, Ordering::Relaxed);
    Ok(())
}

/// The automatic check; false when it could not be done or the update failed.
fn check(exe: &PathBuf) -> bool {
    let Ok(_guard) = CHECKING.lock() else { return false };
    if INSTALLED.load(Ordering::Relaxed) {
        return true;
    }
    let current = parse_version(env!("CARGO_PKG_VERSION"));
    match latest_release() {
        Ok(r) if parse_version(&r.version) > current => {
            let result = install(exe, &r);
            if let Err(e) = &result {
                log(&format!("update to v{} failed: {e}", r.version));
            }
            result.is_ok()
        }
        Ok(_) => true,
        Err(e) => {
            log(&format!("update check: {e}"));
            false
        }
    }
}

fn message(text: &str, style: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    let text = wide(text);
    unsafe { MessageBoxW(None, PCWSTR(text.as_ptr()), w!("Claude Monitor"), style | MB_SETFOREGROUND) }
}

/// "Check for updates" in the menu: tells the result and offers to install a newer version. Runs on its own
/// thread, so the widget keeps working meanwhile.
pub fn check_now() {
    std::thread::spawn(|| {
        let Ok(_asked) = ASKED.try_lock() else { return };
        let Ok(_guard) = CHECKING.lock() else { return };
        if INSTALLED.load(Ordering::Relaxed) {
            return;
        }
        let current = env!("CARGO_PKG_VERSION");
        let result = latest_release().and_then(|r| {
            if parse_version(&r.version) <= parse_version(current) {
                message(&fill(tr().update_latest, &[("version", &format!("v{current}"))]), MB_OK | MB_ICONINFORMATION);
                return Ok(());
            }
            let versions = [("version", &*format!("v{}", r.version)), ("current", &*format!("v{current}"))];
            if message(&fill(tr().update_available, &versions), MB_YESNO | MB_ICONINFORMATION) != IDYES {
                return Ok(());
            }
            match updatable_exe() {
                Some(exe) => install(&exe, &r),
                None => {
                    open_url(&format!("{REPO_URL}/releases/latest"));
                    Ok(())
                }
            }
        });
        if let Err(e) = result {
            log(&format!("update: {e}"));
            message(&fill(tr().update_failed, &[("error", &e)]), MB_OK | MB_ICONWARNING);
        }
    });
}

/// Shows the notes saved by the instance that updated, once.
fn show_whats_new() {
    let file = data_dir().join(NOTES_FILE);
    let Ok(text) = std::fs::read_to_string(&file) else { return };
    let _ = std::fs::remove_file(&file);
    let (version, notes) = text.split_once('\n').unwrap_or((&text, ""));
    if parse_version(version) != parse_version(env!("CARGO_PKG_VERSION")) {
        return;
    }
    let title = wide(&fill(tr().whats_new_title, &[("version", &format!("v{}", version.trim()))]));
    let body = wide(notes.trim());
    unsafe {
        MessageBoxW(None, PCWSTR(body.as_ptr()), PCWSTR(title.as_ptr()), MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND);
    }
}

/// Starts the background thread: release notes of an update just applied, then a check at start and every
/// six hours while automatic updates are on.
pub fn start(demo: bool) {
    if demo {
        return;
    }
    let Some(exe) = updatable_exe() else { return };
    // Its own thread: checks go on while the notes are open.
    std::thread::spawn(show_whats_new);
    std::thread::spawn(move || {
        // The instance that was replaced has quit by now and released its renamed file.
        let _ = std::fs::remove_file(exe.with_extension("old"));
        let mut next: Option<Instant> = None;
        loop {
            if !AUTO_UPDATE.load(Ordering::Relaxed) {
                next = None;
            } else if next.is_none_or(|t| Instant::now() >= t) {
                let wait = if check(&exe) { CHECK_EVERY } else { RETRY_AFTER };
                next = Some(Instant::now() + wait);
            }
            std::thread::sleep(Duration::from_secs(60));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert!(parse_version("v1.10.0") > parse_version("1.9.9"));
        assert!(parse_version("1.1.0") > parse_version("1.0.0"));
        assert_eq!(parse_version("1.2"), None);
        assert_eq!(parse_version("1.2.3-rc1"), None);
    }

    #[test]
    fn sha256_of_abc() {
        assert_eq!(sha256_hex(b"abc").unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn hash_is_found_by_file_name() {
        let sums = "ABCD  ClaudeMonitor.exe\n1234  other.exe\n";
        assert_eq!(expected_hash(sums).as_deref(), Some("abcd"));
    }

    #[test]
    fn notes_lose_their_markdown() {
        assert_eq!(plain_notes("### Added\n\n- **One** and\n- Two"), "Added\n\n• One and\n• Two");
    }
}
