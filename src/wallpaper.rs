use crate::config::{Config, WallpaperStyle};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW,
    RegQueryValueExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN, SPI_SETDESKWALLPAPER, SPIF_SENDCHANGE,
    SPIF_UPDATEINIFILE, SystemParametersInfoW,
};
use windows::core::w;

/// The wall is generated in-process now (see `wallgen`), fetching Letterboxd's
/// diary RSS plus one image per poster tile — many small requests rather than
/// one, so a slow/flaky network can still make a single attempt take a while.
/// Give it room, and retry transient failures below.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ATTEMPTS: u32 = 3;
const RETRY_BACKOFF: Duration = Duration::from_secs(5);

pub fn screen_size() -> (i32, i32) {
    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
}

pub fn cache_path() -> PathBuf {
    crate::config::data_dir().join("wallpaper.jpg")
}

pub fn lockscreen_cache_path() -> PathBuf {
    crate::config::data_dir().join("lockscreen.jpg")
}

fn http_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        // Letterboxd and its poster CDN are third-party sites now (previously
        // only our own Cloudflare Worker was called) — identify the client
        // rather than sending reqwest's default UA.
        .user_agent(concat!("Wallboxd/", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap_or_else(|_| reqwest::blocking::Client::new())
}

/// Guards `refresh()`/`apply_cached()` against overlapping execution.
///
/// Nothing previously stopped two of these from running at once: the tray's
/// "Refresh now" stays fully clickable while the Settings dialog is open
/// (`EnableWindow`-disabling the dialog's owner window doesn't block
/// `WM_TRAYICON`, a custom message Shell32 posts directly), so a user could
/// click "Refresh Now" inside Settings, then the tray's "Refresh now" before
/// the first one finished — two concurrent calls, each writing
/// `wallpaper.jpg`/`lockscreen.jpg` and each running `set_lockscreen_file`'s
/// unique-file cleanup loop, which deletes every `lockscreen_*.jpg` except
/// its *own* call's file. One call's cleanup could delete the *other* call's
/// freshly-created file before that call's `LockScreen::SetImageFileAsync`
/// got to use it — a plausible source of intermittent, hard-to-reproduce
/// "failed to set lockscreen" errors with no clear cause in the log.
/// `apply_cached()` does the same file writes and is reachable
/// independently (e.g. synchronously on the UI thread right after saving
/// settings), so it takes the same lock.
static REFRESH_LOCK: AtomicBool = AtomicBool::new(false);

struct RefreshGuard;

impl RefreshGuard {
    /// `None` if a refresh/apply is already in progress anywhere.
    fn try_acquire() -> Option<Self> {
        if REFRESH_LOCK.swap(true, Ordering::AcqRel) {
            None
        } else {
            Some(RefreshGuard)
        }
    }
}

impl Drop for RefreshGuard {
    fn drop(&mut self) {
        REFRESH_LOCK.store(false, Ordering::Release);
    }
}

/// Whether a `refresh()`/`apply_cached()` call is currently running anywhere
/// in the process. UI code checks this *before* spawning a new refresh
/// thread so an already-busy click fails fast with no dialog flash, instead
/// of relying solely on `refresh()`'s own lock (which still exists as the
/// authoritative guard — this is purely a UX nicety on top of it, and can
/// race harmlessly with `try_acquire` itself: worst case is one redundant
/// spawn that then gets the "already in progress" `Err` immediately).
pub fn is_in_progress() -> bool {
    REFRESH_LOCK.load(Ordering::Acquire)
}

/// `on_progress(done, total)` fires as poster tiles finish fetching (see
/// `wallgen::generate`) — pass `&|_, _| {}` for a silent refresh.
pub fn refresh(cfg: &Config, on_progress: &(dyn Fn(u32, u32) + Sync)) -> Result<(), String> {
    let Some(_guard) = RefreshGuard::try_acquire() else {
        return Err(
            "Another refresh is already in progress — try again once it finishes.".to_string(),
        );
    };

    let (w, h) = screen_size();
    let client = http_client();
    let main_path = cache_path();

    fetch_wallpaper(
        cfg.source,
        &cfg.username,
        w,
        h,
        cfg.poster_count,
        &main_path,
        &client,
        on_progress,
    )?;
    set_wallpaper_file(&main_path, cfg.style)?;

    if cfg.set_lockscreen {
        let (lock_source, lock_user) = lockscreen_target(cfg);

        let lock_path = if lockscreen_reuses_desktop(cfg) {
            main_path
        } else {
            let path = lockscreen_cache_path();
            fetch_wallpaper(
                lock_source,
                lock_user,
                w,
                h,
                cfg.poster_count,
                &path,
                &client,
                on_progress,
            )?;
            path
        };

        if let Err(e) = set_lockscreen_file(&lock_path) {
            crate::applog::error(&format!("failed to set lockscreen: {e}"));
        }
    }

    Ok(())
}

/// Source and username the lock screen wall is built from. Each falls back to
/// the desktop setting on its own, so a Trakt lock screen over a Letterboxd
/// desktop (or the reverse) needs only one field changed.
fn lockscreen_target(cfg: &Config) -> (crate::config::PosterSource, &str) {
    let source = cfg.lockscreen_source.unwrap_or(cfg.source);
    let username = if cfg.lockscreen_username.is_empty() {
        cfg.username.as_str()
    } else {
        cfg.lockscreen_username.as_str()
    };
    (source, username)
}

/// True when the lock screen wants exactly the desktop wall, so the cached
/// `wallpaper.jpg` is reused instead of fetching the same posters twice.
fn lockscreen_reuses_desktop(cfg: &Config) -> bool {
    let (source, username) = lockscreen_target(cfg);
    source == cfg.source && username == cfg.username
}

#[allow(clippy::too_many_arguments)]
fn fetch_wallpaper(
    source: crate::config::PosterSource,
    username: &str,
    w: i32,
    h: i32,
    poster_count: Option<u32>,
    path: &Path,
    client: &reqwest::blocking::Client,
    on_progress: &(dyn Fn(u32, u32) + Sync),
) -> Result<(), String> {
    let mut last_err = String::new();
    for attempt in 0..MAX_ATTEMPTS {
        match crate::wallgen::generate(
            source,
            username,
            w as u32,
            h as u32,
            poster_count,
            client,
            on_progress,
        ) {
            Ok(jpeg_bytes) => {
                std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
                std::fs::write(path, &jpeg_bytes).map_err(|e| e.to_string())?;
                return Ok(());
            }
            Err(e) => {
                let retryable = e.is_retryable();
                last_err = e.to_string();
                if !retryable || attempt + 1 == MAX_ATTEMPTS {
                    return Err(last_err);
                }
                std::thread::sleep(RETRY_BACKOFF);
            }
        }
    }
    Err(last_err)
}

pub fn apply_cached(cfg: &Config) -> Result<(), String> {
    let Some(_guard) = RefreshGuard::try_acquire() else {
        return Err(
            "A refresh is already in progress; it will apply the current wallpaper/lock screen \
            shortly, so skipping the redundant cached re-apply."
                .to_string(),
        );
    };

    let main_path = cache_path();
    if main_path.exists() {
        set_wallpaper_file(&main_path, cfg.style)?;
    } else {
        return Err("no cached wallpaper yet".into());
    }

    if cfg.set_lockscreen {
        let lock_path = if lockscreen_reuses_desktop(cfg) {
            main_path
        } else {
            lockscreen_cache_path()
        };

        if lock_path.exists()
            && let Err(e) = set_lockscreen_file(&lock_path)
        {
            crate::applog::error(&format!("failed to set lockscreen from cache: {e}"));
        }
    }
    Ok(())
}

fn set_wallpaper_file(path: &Path, style: WallpaperStyle) -> Result<(), String> {
    set_style_registry(style)?;

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    unsafe {
        SystemParametersInfoW(
            SPI_SETDESKWALLPAPER,
            0,
            Some(wide.as_mut_ptr().cast()),
            SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
        )
    }
    .map_err(|e| e.to_string())
}

/// Sets the lock screen image.
///
/// Confirmed by live testing: without package (MSIX/APPX) identity, UWP lock
/// screen APIs decline unconditionally. With package identity present, the
/// modern `UserProfilePersonalizationSettings.TrySetLockScreenImageAsync`
/// still silently returned `Ok(false)` for this Desktop Bridge app — tested
/// across package identity, confirmed genuine "Picture" mode, no competing
/// lock-screen provider app, and a uniquely-named file, none of which helped
/// (see AGENTS.md's "Lock screen" section for the full history).
///
/// The fix: the older `LockScreen::SetImageFileAsync` API, which throws on
/// real failure instead of silently returning false, and — confirmed by
/// reading `LockScreen::OriginalImageFile()` back immediately after calling
/// it — actually applies the image. Keeping the unique-filename workaround
/// alongside it (harmless, and was already in place) rather than re-testing
/// its necessity with this specific API.
///
/// No package identity is required for this API, unlike the newer
/// `TrySetLockScreenImageAsync`: the plain `cargo build` exe sets the lock
/// screen successfully (verified by the `OriginalImageFile` read-back and a
/// freshly written `LockScreen_*` slot in SystemData). The earlier identity
/// gate came from testing the other API and is gone.
fn set_lockscreen_file(path: &Path) -> Result<(), String> {
    use std::future::IntoFuture;
    use windows::Storage::StorageFile;
    use windows::System::UserProfile::LockScreen;
    use windows::core::HSTRING;

    if lock_screen_image_locked_by_policy() {
        return Err(
            "A Windows policy (\"Prevent changing lock screen and logon image\") forbids setting \
            the lock screen image; ask the device administrator to allow it."
                .to_string(),
        );
    }

    // Windows Spotlight owns the lock screen while it is enabled, and Windows
    // then accepts app-set images without ever displaying them. Turning it
    // off is the only way a custom image can appear, and the user asked for
    // one by enabling "Set lock screen wallpaper".
    if disable_spotlight_lock_screen()? {
        crate::applog::info(
            "turned off Windows Spotlight on the lock screen so the custom image can display",
        );
    }

    // Workaround for Windows UWP lock screen API quirk:
    // We copy the image to a uniquely named file first to ensure Windows treats it as new.
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let unique_name = format!("lockscreen_{timestamp}.jpg");
    let unique_path = path.with_file_name(&unique_name);

    if let Err(e) = std::fs::copy(path, &unique_path) {
        return Err(format!(
            "failed to copy lockscreen file for unique naming: {e}"
        ));
    }

    let path_str = unique_path.to_str().ok_or("invalid path")?;
    let hstring_path = HSTRING::from(path_str);

    let result = || -> windows::core::Result<Option<String>> {
        let file = futures::executor::block_on(
            StorageFile::GetFileFromPathAsync(&hstring_path)?.into_future(),
        )?;

        // Use the older LockScreen API, which successfully applies the image
        // for Desktop Bridge apps where UserProfilePersonalizationSettings fails.
        futures::executor::block_on(LockScreen::SetImageFileAsync(&file)?.into_future())?;

        // S_OK does not mean the lock screen changed. When Windows Spotlight,
        // a slideshow, or a third-party lock screen provider owns the lock
        // screen, Windows accepts the image and keeps showing its own -
        // confirmed on build 26300 with Spotlight on: SetImageFileAsync
        // returned success on every run while OriginalImageFile stayed empty
        // and nothing ever appeared. OriginalImageFile is the API's own record
        // of the image it applied, so read it back instead of trusting S_OK.
        Ok(LockScreen::OriginalImageFile()
            .ok()
            .and_then(|applied| applied.Path().ok())
            .map(|applied| applied.to_string_lossy()))
    }();

    // Clean up old unique files, keeping only the newly created one.
    if let Some(dir) = path.parent()
        && let Ok(entries) = std::fs::read_dir(dir)
    {
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let fname_str = fname.to_string_lossy();
            if fname_str.starts_with("lockscreen_")
                && fname_str.ends_with(".jpg")
                && fname_str != unique_name
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    match result {
        Ok(Some(applied)) if same_file_name(&applied, &unique_name) => {
            crate::applog::info(&format!("lock screen image set: {applied}"));
            Ok(())
        }
        // Build 26300 reports `null` here even when the image is genuinely
        // stored and then displayed (verified by locking the session), so a
        // missing read-back is a diagnostic, not proof of failure.
        Ok(applied) => {
            crate::applog::info(&format!(
                "lock screen image stored; Windows reported {} as the current image",
                applied.as_deref().unwrap_or("nothing")
            ));
            Ok(())
        }
        Err(e) => Err(format!(
            "Windows declined to set the lock screen image: {}. Make sure the lock screen \
            background is set to \"Picture\" in Settings > Personalization > Lock screen.",
            e
        )),
    }
}

const LOCK_SCREEN_POLICY_KEY: windows::core::PCWSTR =
    w!("SOFTWARE\\Policies\\Microsoft\\Windows\\Personalization");
const CONTENT_DELIVERY_MANAGER_KEY: &str =
    "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\ContentDeliveryManager";

fn read_registry_dword(hkey: HKEY, name: windows::core::PCWSTR) -> Result<Option<u32>, String> {
    use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;

    let mut value: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let mut kind = REG_VALUE_TYPE::default();
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            name,
            None,
            Some(&mut kind),
            Some(&mut value as *mut u32 as *mut u8),
            Some(&mut size),
        )
    };
    if status.0 == ERROR_FILE_NOT_FOUND.0 {
        return Ok(None);
    }
    status.ok().map_err(|e| e.to_string())?;
    Ok(Some(value))
}

/// `NoChangingLockScreen` is the only documented way an administrator can
/// forbid this outright, so detect it up front and say so instead of failing
/// silently on every refresh.
fn lock_screen_image_locked_by_policy() -> bool {
    let mut hkey = HKEY::default();
    unsafe {
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            LOCK_SCREEN_POLICY_KEY,
            None,
            KEY_READ,
            &mut hkey,
        )
        .ok()
        .is_err()
        {
            return false;
        }
        let blocked = read_registry_dword(hkey, w!("NoChangingLockScreen"))
            .ok()
            .flatten()
            == Some(1);
        let _ = RegCloseKey(hkey);
        blocked
    }
}

/// Windows Spotlight replaces any app-set lock screen image while it is on.
/// Confirmed on build 26300: `SetImageFileAsync` returned success and stored
/// the image in its rotation slots, but the lock screen kept showing
/// Spotlight until these values were 0 - only then did the poster wall
/// appear. Returns whether anything was changed.
fn disable_spotlight_lock_screen() -> Result<bool, String> {
    let mut changed = false;
    for name in [
        "RotatingLockScreenEnabled",
        "RotatingLockScreenOverlayEnabled",
        // Microsoft's own misspelling; both spellings exist in the wild.
        "SubscribedContent-LocksreenEnabled",
    ] {
        if read_hkcu_dword(CONTENT_DELIVERY_MANAGER_KEY, name)? == Some(1) {
            write_hkcu_dword(CONTENT_DELIVERY_MANAGER_KEY, name, 0)?;
            if read_hkcu_dword(CONTENT_DELIVERY_MANAGER_KEY, name)? != Some(0) {
                return Err(format!(
                    "Windows kept {name} enabled, so Spotlight would override the image"
                ));
            }
            changed = true;
        }
    }
    Ok(changed)
}

/// Runs `reg.exe` without a console window. Every HKCU write goes through it:
/// a packaged (MSIX) process's HKCU writes are copy-on-write virtualized into
/// a private per-package hive - the same mechanism that redirects
/// `%LOCALAPPDATA%` into `LocalCache` - so a packaged Wallboxd writes, reads
/// back its own value, and Windows (and the lock screen, which runs outside
/// the package) still sees the old one. Confirmed with the 0.1.2 package:
/// `RotatingLockScreenEnabled` stayed 1 through every refresh, and the
/// wallpaper-style value never moved off the default either. `reg.exe`
/// started by the app is a separate, unpackaged process, so its writes reach
/// the real hive.
fn reg_exe(args: &[&str]) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let output = std::process::Command::new("reg.exe")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("could not run reg.exe: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "reg.exe {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn read_hkcu_dword(path: &str, name: &str) -> Result<Option<u32>, String> {
    let output = match reg_exe(&["query", path, "/v", name]) {
        Ok(output) => output,
        // A missing key or value is not an error: it means "not configured".
        Err(_) => return Ok(None),
    };
    output
        .split_whitespace()
        .find_map(|token| {
            token
                .strip_prefix("0x")
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
        })
        .map(Some)
        .ok_or_else(|| format!("could not parse reg.exe output for {name}: {output}"))
}

fn write_hkcu_dword(path: &str, name: &str, value: u32) -> Result<(), String> {
    reg_exe(&[
        "add",
        path,
        "/v",
        name,
        "/t",
        "REG_DWORD",
        "/d",
        &value.to_string(),
        "/f",
    ])
    .map(|_| ())
}

fn write_hkcu_string(path: &str, name: &str, value: &str) -> Result<(), String> {
    reg_exe(&["add", path, "/v", name, "/t", "REG_SZ", "/d", value, "/f"]).map(|_| ())
}

/// Compares only the file name: `LockScreen::OriginalImageFile` reports the
/// path in different forms depending on the API/build (`C:\...`,
/// `file:///C:/...`), but the unique name is the part that proves which file
/// Windows actually applied.
fn same_file_name(applied: &str, expected: &str) -> bool {
    std::path::Path::new(applied)
        .file_name()
        .map(|name| name.to_string_lossy().eq_ignore_ascii_case(expected))
        .unwrap_or(false)
}

/// Sets the desktop background display mode (Fill/Fit/Stretch/Center/Tile/
/// Span) that Windows applies whenever a wallpaper is set. This has to be
/// written before `SPI_SETDESKWALLPAPER` — Windows reads it at apply time,
/// not the other way around.
fn set_style_registry(style: WallpaperStyle) -> Result<(), String> {
    let (style_val, tile_val) = style.registry_values();
    // Through reg.exe, not RegSetValueExW: a packaged build's own HKCU writes
    // are virtualized into its private hive, so the style never reached the
    // registry Explorer reads (confirmed: the Store build stayed on the
    // default Fill while the app reported success).
    write_hkcu_string("HKCU\\Control Panel\\Desktop", "WallpaperStyle", style_val)?;
    write_hkcu_string("HKCU\\Control Panel\\Desktop", "TileWallpaper", tile_val)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU32;

    /// Regression test for a real bug: the tray's "Refresh now" stayed
    /// clickable while the Settings dialog's own "Refresh Now" was running
    /// (see `RefreshGuard`'s doc comment), letting two `refresh()`/
    /// `apply_cached()` calls race on the same wallpaper/lock-screen files.
    /// Exercises `RefreshGuard` directly (not the full `refresh()`, which
    /// needs network + a real username) under genuine concurrent contention
    /// — 8 threads racing for one lock — rather than asserting on the
    /// single-threaded case, which would pass even with a broken guard.
    #[test]
    fn concurrent_refresh_guard_rejects_overlap() {
        let acquired_count = Arc::new(AtomicU32::new(0));
        let rejected_count = Arc::new(AtomicU32::new(0));

        let mut handles = Vec::new();
        for _ in 0..8 {
            let acquired_count = Arc::clone(&acquired_count);
            let rejected_count = Arc::clone(&rejected_count);
            handles.push(std::thread::spawn(move || {
                match RefreshGuard::try_acquire() {
                    Some(_guard) => {
                        acquired_count.fetch_add(1, Ordering::SeqCst);
                        // Hold the lock briefly so the other 7 threads are
                        // guaranteed to observe it held.
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                    None => {
                        rejected_count.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let acquired = acquired_count.load(Ordering::SeqCst);
        let rejected = rejected_count.load(Ordering::SeqCst);
        assert_eq!(acquired, 1, "exactly one thread should win the lock");
        assert_eq!(rejected, 7, "the other 7 should be rejected, not race in");
        assert!(
            !REFRESH_LOCK.load(Ordering::SeqCst),
            "lock must be released after all guards drop"
        );
    }

    #[test]
    fn applied_lockscreen_paths_compare_by_file_name() {
        let expected = "lockscreen_1795909507488.jpg";
        assert!(same_file_name(
            r"C:\Users\abusa\AppData\Local\Wallboxd\lockscreen_1795909507488.jpg",
            expected
        ));
        assert!(same_file_name(
            "file:///C:/Users/abusa/AppData/Local/Wallboxd/lockscreen_1795909507488.jpg",
            expected
        ));
        assert!(same_file_name(
            r"c:\users\abusa\appdata\local\wallboxd\LOCKSCREEN_1795909507488.JPG",
            expected
        ));
        assert!(!same_file_name(
            r"C:\Users\abusa\AppData\Local\Wallboxd\lockscreen_1.jpg",
            expected
        ));
        assert!(!same_file_name("", expected));
    }

    /// The lock screen follows the desktop independently per field: changing
    /// only the service keeps the desktop account, and an empty username
    /// keeps following the desktop's.
    #[test]
    fn lockscreen_target_falls_back_field_by_field() {
        use crate::config::PosterSource;

        let mut cfg = Config {
            username: "abusayed".to_string(),
            ..Config::default()
        };
        assert_eq!(
            lockscreen_target(&cfg),
            (PosterSource::Letterboxd, "abusayed")
        );
        assert!(lockscreen_reuses_desktop(&cfg));

        cfg.source = PosterSource::Trakt;
        assert_eq!(lockscreen_target(&cfg), (PosterSource::Trakt, "abusayed"));

        cfg.lockscreen_source = Some(PosterSource::Letterboxd);
        assert_eq!(
            lockscreen_target(&cfg),
            (PosterSource::Letterboxd, "abusayed")
        );
        assert!(!lockscreen_reuses_desktop(&cfg));

        cfg.lockscreen_username = "lrs".to_string();
        assert_eq!(lockscreen_target(&cfg), (PosterSource::Letterboxd, "lrs"));
    }
}
