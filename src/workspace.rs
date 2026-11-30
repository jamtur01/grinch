// Thin AppKit/Foundation glue: anything that touches NSWorkspace / NSEvent
// lives here so the engine stays framework-free.

use std::collections::{HashMap, HashSet};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, class, msg_send};
use objc2_app_kit::{
    NSRunningApplication, NSWorkspace, NSWorkspaceDidLaunchApplicationNotification,
    NSWorkspaceDidTerminateApplicationNotification, NSWorkspaceOpenConfiguration,
};
use objc2_application_services::{
    AXError, AXIsProcessTrusted, AXIsProcessTrustedWithOptions, AXUIElement,
    kAXTrustedCheckOptionPrompt,
};
use objc2_core_foundation::{CFDictionary, CFRetained, CFString, CFType, kCFBooleanTrue};
use objc2_foundation::{
    NSActivityOptions, NSArray, NSBundle, NSError, NSNotification, NSProcessInfo, NSString, NSURL,
};

// Raw FFI for CGEventSourceFlagsState. The objc2-core-graphics 0.3.2 crate
// declares a dependency on objc2-metal 0.3.2 which isn't published, so we
// can't use the crate-provided binding. CoreGraphics is already linked via
// objc2-application-services (which transitively pulls in core-graphics for
// AX types), so the symbol is available at link time.
const KCG_EVENT_SOURCE_STATE_COMBINED_SESSION_STATE: i32 = 0;
// Bit positions match Apple's CGEventTypes.h kCGEventFlagMask* constants.
const KCG_EVENT_FLAG_MASK_ALPHA_SHIFT: u64 = 1 << 16; // Caps Lock
const KCG_EVENT_FLAG_MASK_SHIFT: u64 = 1 << 17;
const KCG_EVENT_FLAG_MASK_CONTROL: u64 = 1 << 18;
const KCG_EVENT_FLAG_MASK_ALTERNATE: u64 = 1 << 19; // Option
const KCG_EVENT_FLAG_MASK_COMMAND: u64 = 1 << 20;
const KCG_EVENT_FLAG_MASK_SECONDARY_FN: u64 = 1 << 23; // Fn / Globe

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceFlagsState(state_id: i32) -> u64;
}

/// Soft cap on cache entry counts (BUNDLE_URL_CACHE, IDENTIFIER_CACHE).
/// The interning caches here are bounded in practice by how many
/// browsers / fn-returned identifiers a real config produces (≤ a
/// few dozen on any normal machine). A user config with a dynamic
/// `open` fn that produces unbounded distinct strings (e.g. per-click
/// UUIDs) would otherwise grow them without bound. Stop *inserting*
/// past this threshold so size plateaus; hot entries (already
/// cached) keep returning quickly, misses past the cap pay the
/// LaunchServices lookup each time.
const CACHE_SOFT_CAP: usize = 1024;

use crate::engine::{BrowserSpec, DiagnosticLog, LaunchPlan, ModifierFlags, launch_error_event};

#[derive(Clone, Debug, Default)]
pub struct Opener {
    pub bundle_id: String,
    pub name: String,
    pub path: String,
    pub pid: i32,
}

pub fn running_app_bundle_ids() -> HashSet<String> {
    let workspace = NSWorkspace::sharedWorkspace();
    let apps = workspace.runningApplications();
    let count = apps.count();
    let mut out = HashSet::with_capacity(count);
    for i in 0..count {
        let app = apps.objectAtIndex(i);
        if let Some(id) = app.bundleIdentifier() {
            out.insert(id.to_string());
        }
    }
    out
}

/// Process-wide cached snapshot of running app bundle IDs. The snapshot
/// stays valid until the next NSWorkspace launch/terminate notification
/// invalidates it (see `install_running_apps_observer`). Without the
/// observer (e.g., in tests, before app start), every call rebuilds.
///
/// Returned as `Arc` so the per-resolve cache can hold a reference that
/// outlives any concurrent invalidation without copying the underlying
/// `HashSet` (typically 50–200 entries).
static RUNNING_APPS_CACHE: Mutex<Option<Arc<HashSet<String>>>> = Mutex::new(None);

/// Process-wide cached `bundle_id` → `app bundle path` lookups. Each miss
/// hits LaunchServices via `URLForApplicationWithBundleIdentifier` (an
/// XPC round-trip to `lsd`, ~50–500 µs depending on warmth); the cache
/// turns subsequent clicks at the same browser into a HashMap probe.
///
/// Stored as `Option<String>` so a negative result ("browser not found")
/// is also remembered — re-querying for a missing bundle ID on every
/// click would otherwise burn the same XPC roundtrip indefinitely.
///
/// Invalidated alongside `RUNNING_APPS_CACHE` by the NSWorkspace
/// launch/terminate observer. Strictly speaking the bundle URL only
/// changes when an app is moved/installed/uninstalled, but the
/// launch/terminate signal catches "newly installed and launched"
/// without extra observers — the rarer move/uninstall cases will fix
/// themselves on the next NSWorkspace event.
static BUNDLE_URL_CACHE: Mutex<Option<HashMap<String, Option<String>>>> = Mutex::new(None);

pub fn running_apps_cached() -> Arc<HashSet<String>> {
    if let Some(c) = RUNNING_APPS_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        return c.clone();
    }
    // Fetch outside the lock — runningApplications() can stall briefly under
    // memory pressure and we don't want to serialise other readers behind it.
    let fresh = Arc::new(running_app_bundle_ids());
    let mut g = RUNNING_APPS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = g.as_ref() {
        return c.clone();
    }
    *g = Some(fresh.clone());
    fresh
}

/// Look up the on-disk URL of an app bundle by ID, hitting LaunchServices
/// only on a cache miss. Returns `None` when no app with that bundle ID
/// is installed (cached as well, so we don't re-query for missing apps).
///
/// The cached value is the URL's `absoluteString` (a percent-encoded
/// `file://…` URL), not the decoded path. Using `path()` + `fileURLWithPath`
/// re-encoded paths containing literal `%` or `#` differently from the
/// original NSURL — round-tripping via the canonical URL form preserves
/// whatever LaunchServices originally returned.
fn resolved_app_url(bundle_id: &str) -> Option<Retained<NSURL>> {
    {
        let cache = BUNDLE_URL_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(map) = cache.as_ref()
            && let Some(hit) = map.get(bundle_id)
        {
            return hit
                .as_ref()
                .and_then(|s| NSURL::URLWithString(&NSString::from_str(s)));
        }
    }
    let workspace = NSWorkspace::sharedWorkspace();
    let bundle_ns = NSString::from_str(bundle_id);
    let url = workspace.URLForApplicationWithBundleIdentifier(&bundle_ns);
    let abs = url
        .as_ref()
        .and_then(|u| u.absoluteString())
        .map(|s| s.to_string());
    {
        let mut cache = BUNDLE_URL_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let map = cache.get_or_insert_with(HashMap::new);
        // Insertion-guard: a config whose dynamic `open` fn returns
        // unbounded distinct bundle IDs per click would otherwise grow
        // this cache without bound. Past the cap, hot entries keep
        // returning quickly; cold entries pay the LS lookup each time.
        if map.len() < CACHE_SOFT_CAP {
            map.insert(bundle_id.to_string(), abs);
        }
    }
    url
}

fn invalidate_caches() {
    // unwrap_or_else(|e| e.into_inner()) so a panic that poisoned a cache
    // doesn't permanently brick all subsequent clicks. The cached data
    // (HashMap/HashSet of strings) is safe to read after a panic; worst
    // case we re-fetch from LaunchServices on the next access.
    *RUNNING_APPS_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *BUNDLE_URL_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *IDENTIFIER_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Register a process-lifetime "user-initiated" activity with
/// NSProcessInfo so AppNap doesn't suspend Grinch when it's been idle.
/// LSUIElement apps (no Dock tile, no key window) are AppNap's prime
/// target; without this, a long-idle Grinch can pay an extra 20–100 ms
/// of resume latency on the first click after suspension.
///
/// Uses `UserInitiatedAllowingIdleSystemSleep` — keeps the process
/// schedulable, but doesn't prevent the user's display/system from
/// sleeping. The returned activity token must outlive the process; we
/// leak it intentionally.
///
/// Idempotent: repeated calls are no-ops.
pub fn defeat_app_nap() {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    let info = NSProcessInfo::processInfo();
    let reason = NSString::from_str("Grinch routes URLs on demand and must respond to clicks");
    let token = info.beginActivityWithOptions_reason(
        NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
        &reason,
    );
    std::mem::forget(token);
}

/// Install NSWorkspace launch/terminate observers that invalidate the
/// `running_apps_cached` snapshot. Idempotent — repeated calls are no-ops.
/// The observer tokens and block are leaked intentionally; the observers
/// must live for the duration of the process.
pub fn install_running_apps_observer() {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    let workspace = NSWorkspace::sharedWorkspace();
    let nc = workspace.notificationCenter();
    let block = RcBlock::new(|_n: NonNull<NSNotification>| {
        invalidate_caches();
    });
    unsafe {
        // NSNotificationCenter copies the block on each
        // addObserverForName_...; the local `block` here doesn't need
        // to outlive the registration calls. Dropping it at end of
        // scope releases one retain — the NC's two internal copies
        // remain valid and keep firing the observer. Previously this
        // function called `mem::forget(block)`, which leaked one
        // RcBlock for process lifetime with no upside.
        let t1 = nc.addObserverForName_object_queue_usingBlock(
            Some(NSWorkspaceDidLaunchApplicationNotification),
            None,
            None,
            &block,
        );
        let t2 = nc.addObserverForName_object_queue_usingBlock(
            Some(NSWorkspaceDidTerminateApplicationNotification),
            None,
            None,
            &block,
        );
        // Observation tokens are retained by the NC internally; we
        // forget the Rust handles because we never unregister
        // (LSUIElement app lives until terminate). Without forget,
        // their Drop would call removeObserver: and stop firing.
        std::mem::forget(t1);
        std::mem::forget(t2);
        // `block` released normally on scope exit.
    }
}

/// True if any running app's bundle identifier OR localized name matches
/// `id`. Matches Finicky's `finicky.isAppRunning` semantics where
/// `isAppRunning("Slack")` works as well as
/// `isAppRunning("com.tinyspeck.slackmacgap")`.
///
/// The bundle-ID + display-name dual-check makes this slightly more
/// expensive than the bundle-only `running_app_bundle_ids` walk used by
/// the declarative `running()` matcher — we read both fields per app
/// rather than collecting one and intersecting. Worth it: most users
/// reach for the friendlier display-name form.
pub fn is_app_running(id: &str) -> bool {
    // Fast path: bundle-ID match via the process-wide cache, which the
    // launch/terminate observer keeps current. This covers the common
    // form `isAppRunning("com.tinyspeck.slackmacgap")` without a fresh
    // NSWorkspace.runningApplications snapshot. If the id isn't a bundle
    // id (e.g. `isAppRunning("Slack")`), fall through to the full walk
    // below which also checks `localizedName`.
    if running_apps_cached().contains(id) {
        return true;
    }
    let workspace = NSWorkspace::sharedWorkspace();
    let apps = workspace.runningApplications();
    let count = apps.count();
    for i in 0..count {
        let app = apps.objectAtIndex(i);
        if let Some(bundle) = app.bundleIdentifier()
            && bundle.to_string() == id
        {
            return true;
        }
        if let Some(name) = app.localizedName()
            && name.to_string() == id
        {
            return true;
        }
    }
    false
}

/// Build an [`Opener`] from a process ID by looking up the corresponding
/// `NSRunningApplication`. Used by the GURL Apple Event handler to identify
/// the app that *sent* the URL, since `frontmostApplication()` is wrong
/// once LaunchServices activates Grinch itself ahead of our open-URL
/// callback. Returns `None` when no running app has that pid (process
/// exited, or the event lacked the `keySenderPIDAttr` and we got 0), or
/// when that app is Grinch itself.
pub fn opener_from_pid(pid: i32) -> Option<Opener> {
    if pid <= 0 {
        return None;
    }
    let app = running_app_for_pid(pid)?;
    let bundle_id = opener_bundle_id(&app)?;
    let name = app
        .localizedName()
        .map(|s| s.to_string())
        .unwrap_or_default();
    let path = app
        .executableURL()
        .and_then(|u| u.path())
        .map(|s| s.to_string())
        .unwrap_or_default();
    Some(Opener {
        bundle_id,
        name,
        path,
        pid,
    })
}

/// Sender lookup for declarative from() rules; skip unused name and path metadata.
pub fn opener_id_from_pid(pid: i32) -> Option<Opener> {
    if pid <= 0 {
        return None;
    }
    let app = running_app_for_pid(pid)?;
    Some(Opener {
        bundle_id: opener_bundle_id(&app)?,
        ..Opener::default()
    })
}

fn running_app_for_pid(pid: i32) -> Option<Retained<NSRunningApplication>> {
    let apps = NSWorkspace::sharedWorkspace().runningApplications();
    for i in 0..apps.count() {
        let app = apps.objectAtIndex(i);
        if app.processIdentifier() == pid && !app.isTerminated() {
            return Some(app);
        }
    }
    NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
}

/// Terminate any other running instances of Grinch with the same bundle
/// identifier so we're the only one left when the menu bar item gets
/// installed. Macos `Launch Services` is *supposed* to route GetURL events
/// to an existing process rather than spawn a duplicate, but that routing
/// can fail in real-world scenarios (stale `LSpref` registration after the
/// app bundle moves, a developer build vs an installed build with the same
/// bundle ID, SSO/enterprise-auth agents launching the helper out of a
/// different context). Without this guard, duplicates accumulate menu-bar
/// icons that never get reaped — see Finicky issue #515 / PR #516, where
/// users hit 16 status items on a single machine.
///
/// Serialize duplicate cleanup so simultaneous launches cannot terminate one
/// another. Then enumerate
/// `runningApplicationsWithBundleIdentifier:`, send `terminate` to every
/// non-self instance, share a single deadline across the poll loop so N
/// hung duplicates don't cost N× the wait budget, then `forceTerminate`
/// anything still alive at the deadline.
///
/// Returns the number of duplicates that were asked to terminate (0 in the
/// normal case) so the caller can log a one-liner when something was found.
pub fn terminate_duplicate_instances() -> usize {
    let lock_dir = std::path::PathBuf::from(format!("/tmp/grinch-startup-{}", unsafe {
        libc::geteuid()
    }));
    terminate_duplicate_instances_at(&lock_dir)
}

pub(crate) fn terminate_duplicate_instances_at(lock_dir: &std::path::Path) -> usize {
    let Some(bundle_id) = NSBundle::mainBundle().bundleIdentifier() else {
        return 0;
    };
    let (_lock, waited) = match lock_duplicate_cleanup(lock_dir, std::time::Duration::from_secs(3))
    {
        Ok(lock) => lock,
        Err(error) => {
            eprintln!("grinch: cannot coordinate duplicate cleanup: {error}");
            return 0;
        }
    };
    if waited {
        // The preceding cleanup may already have requested this process to quit.
        return 0;
    }
    let self_pid = NSRunningApplication::currentApplication().processIdentifier();
    let instances = NSRunningApplication::runningApplicationsWithBundleIdentifier(&bundle_id);

    let mut duplicates: Vec<Retained<NSRunningApplication>> = Vec::new();
    for i in 0..instances.count() {
        let app = instances.objectAtIndex(i);
        if app.processIdentifier() == self_pid {
            continue;
        }
        if app.isTerminated() {
            continue;
        }
        duplicates.push(app);
    }

    if duplicates.is_empty() {
        return 0;
    }

    for app in &duplicates {
        let pid = app.processIdentifier();
        // `-[NSRunningApplication terminate]` returns NO when the request
        // couldn't be sent at all (sandboxed context, target already gone,
        // entitlement-denied). Surface that immediately instead of waiting
        // a full second only to log the same pid again on the force path —
        // the user sees a startup stall otherwise with no diagnostic.
        if app.terminate() {
            eprintln!("grinch: terminating duplicate instance (pid {pid})");
        } else {
            eprintln!(
                "grinch: terminate request for duplicate instance (pid {pid}) was refused \
                 (sandbox / entitlement / process already gone); will retry with forceTerminate"
            );
        }
    }

    // Share a single deadline so 16 hung duplicates don't cost 16× the wait.
    // Poll cheaply — `terminate` is a request, not a sync call; `isTerminated`
    // flips when the target's run loop processes it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while std::time::Instant::now() < deadline {
        if duplicates.iter().all(|a| a.isTerminated()) {
            return duplicates.len();
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    for app in &duplicates {
        if app.isTerminated() {
            continue;
        }
        let pid = app.processIdentifier();
        if app.forceTerminate() {
            eprintln!(
                "grinch: duplicate instance (pid {pid}) did not exit within 1s; force-terminating"
            );
        } else {
            eprintln!(
                "grinch: forceTerminate also refused for duplicate instance (pid {pid}); \
                 the duplicate menu bar icon may persist until that process exits naturally"
            );
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while std::time::Instant::now() < deadline && duplicates.iter().any(|app| !app.isTerminated()) {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    duplicates.len()
}

fn lock_duplicate_cleanup(
    directory: &std::path::Path,
    timeout: std::time::Duration,
) -> std::io::Result<(std::fs::File, bool)> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let metadata = std::fs::symlink_metadata(directory)?;
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "unsafe startup lock directory",
        ));
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join("startup.lock"))?;
    let deadline = std::time::Instant::now() + timeout;
    let mut waited = false;
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok((file, waited));
        }
        let error = std::io::Error::last_os_error();
        match error.kind() {
            std::io::ErrorKind::Interrupted => {}
            std::io::ErrorKind::WouldBlock if std::time::Instant::now() < deadline => {
                waited = true;
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            std::io::ErrorKind::WouldBlock => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "startup lock timed out",
                ));
            }
            _ => return Err(error),
        }
    }
}

/// One row of `list_http_browsers()` output — the bundle ID a user would
/// write in their config plus the display name the OS shows.
pub struct BrowserListing {
    pub bundle_id: String,
    pub name: String,
}

/// List every app registered to handle `https://` URLs, deduplicated by
/// bundle ID in LaunchServices preference order. Backs the
/// `Grinch --list-browsers` CLI: the bundle ID is the value a user writes
/// in a config (`open: "com.brave.Browser"`), the display name is what
/// the OS shows in the Default Browser picker.
///
/// LaunchServices returns one entry per installed `.app` bundle, so the
/// same browser can appear multiple times if the user has it in both
/// `/Applications` and `~/Downloads` (or both an installer copy and a
/// translocated copy under `/private/var/folders/.../AppTranslocation`).
/// We collapse to the first occurrence per bundle ID — the LSpref-ordered
/// first entry is the one macOS would actually launch.
///
/// Returns an empty vector if the LaunchServices probe URL fails to parse
/// (shouldn't happen — the URL is a constant) or if no http handlers are
/// registered (vanishingly rare; even a fresh macOS install has Safari).
pub fn list_http_browsers() -> Vec<BrowserListing> {
    let probe = NSURL::URLWithString(&NSString::from_str("https://example.com/"));
    let Some(probe) = probe else {
        return Vec::new();
    };
    let workspace = NSWorkspace::sharedWorkspace();
    let urls = workspace.URLsForApplicationsToOpenURL(&probe);
    let count = urls.count();
    let mut out = Vec::with_capacity(count);
    let mut seen: HashSet<String> = HashSet::with_capacity(count);
    for i in 0..count {
        let url = urls.objectAtIndex(i);
        let Some(bundle) = NSBundle::bundleWithURL(&url) else {
            continue;
        };
        let bundle_id = bundle
            .bundleIdentifier()
            .map(|s| s.to_string())
            .unwrap_or_default();
        if bundle_id.is_empty() || !seen.insert(bundle_id.clone()) {
            continue;
        }
        // Display-name resolution prefers CFBundleDisplayName (what the
        // user sees in Finder, may be localised), falls back to
        // CFBundleName, then to the URL's basename without `.app`.
        let display_name = bundle_string(&bundle, "CFBundleDisplayName")
            .or_else(|| bundle_string(&bundle, "CFBundleName"))
            .unwrap_or_else(|| {
                url.lastPathComponent()
                    .map(|s| s.to_string().trim_end_matches(".app").to_string())
                    .unwrap_or_default()
            });
        out.push(BrowserListing {
            bundle_id,
            name: display_name,
        });
    }
    out
}

fn bundle_string(bundle: &NSBundle, key: &str) -> Option<String> {
    let key_ns = NSString::from_str(key);
    let value = bundle.objectForInfoDictionaryKey(&key_ns)?;
    // Info-plist strings ARE NSString at runtime, but defensive downcast
    // beats transmute-style casts if a vendored bundle hands us something
    // exotic (CFAttributedString from a buggy localisation).
    let s: Retained<NSString> = value.downcast().ok()?;
    Some(s.to_string())
}

fn is_self_opener(pid: i32, bundle_id: &str, self_pid: i32, self_bundle_id: Option<&str>) -> bool {
    pid == self_pid || (!bundle_id.is_empty() && Some(bundle_id) == self_bundle_id)
}

/// Reject Grinch before fetching opener metadata, including other running copies.
fn opener_bundle_id(app: &NSRunningApplication) -> Option<String> {
    let bundle_id = app
        .bundleIdentifier()
        .map(|s| s.to_string())
        .unwrap_or_default();
    let self_bundle_id = NSBundle::mainBundle()
        .bundleIdentifier()
        .map(|s| s.to_string());
    if is_self_opener(
        app.processIdentifier(),
        &bundle_id,
        NSProcessInfo::processInfo().processIdentifier(),
        self_bundle_id.as_deref(),
    ) {
        return None;
    }
    Some(bundle_id)
}

pub fn frontmost_opener() -> Opener {
    let workspace = NSWorkspace::sharedWorkspace();
    let Some(app) = workspace.frontmostApplication() else {
        return Opener::default();
    };
    let Some(bundle_id) = opener_bundle_id(&app) else {
        return Opener::default();
    };
    let name = app
        .localizedName()
        .map(|s| s.to_string())
        .unwrap_or_default();
    let path = app
        .executableURL()
        .and_then(|u| u.path())
        .map(|s| s.to_string())
        .unwrap_or_default();
    let pid = app.processIdentifier();
    Opener {
        bundle_id,
        name,
        path,
        pid,
    }
}

/// Bundle-id-only variant of [`frontmost_opener`]. Used when the config
/// has `from()` matchers but no fn matchers/rewrites/targets that read
/// `ctx.opener` — skips `localizedName` and `executableURL` IPC entirely
/// (each is a LaunchServices round-trip). pid stays 0 since the AX-based
/// `windowTitle` block can't fire from a config that doesn't read ctx.
pub fn frontmost_opener_id() -> Opener {
    let workspace = NSWorkspace::sharedWorkspace();
    let Some(app) = workspace.frontmostApplication() else {
        return Opener::default();
    };
    let Some(bundle_id) = opener_bundle_id(&app) else {
        return Opener::default();
    };
    Opener {
        bundle_id,
        ..Opener::default()
    }
}

/// Check whether Grinch.app has been granted Accessibility permission, and
/// if not, ask the system to show its standard prompt to the user. Returns
/// the trusted state at the time of the call (which is unaffected by the
/// prompt — granting takes effect only after the user enables it in System
/// Settings, and Grinch sees the change only on its next AX call).
///
/// Safe to call at every launch. The OS only shows the prompt the first
/// time per app per session; subsequent calls with the prompt option are
/// no-ops if the user has already been asked. Granting is persistent.
pub fn ensure_accessibility_permission() -> bool {
    if unsafe { AXIsProcessTrusted() } {
        return true;
    }
    // Build options = { "AXTrustedCheckOptionPrompt": kCFBooleanTrue }.
    let key: &CFString = unsafe { kAXTrustedCheckOptionPrompt };
    let value = unsafe { kCFBooleanTrue }.expect("kCFBooleanTrue");
    let mut keys: [*const std::ffi::c_void; 1] = [key as *const _ as *const _];
    let mut values: [*const std::ffi::c_void; 1] = [value as *const _ as *const _];
    let dict = unsafe {
        CFDictionary::new(
            None,
            keys.as_mut_ptr(),
            values.as_mut_ptr(),
            1,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    let dict = dict.expect("CFDictionary::new returned NULL");
    unsafe { AXIsProcessTrustedWithOptions(Some(&dict)) }
}

/// Fetch the focused window title for a given pid via the Accessibility API.
/// Returns an empty string on any failure (no permission, app dead, no window).
/// First failure with permission-denied semantics emits a one-time stderr hint.
pub fn frontmost_window_title(pid: i32) -> String {
    static WARNED: AtomicBool = AtomicBool::new(false);

    if pid == 0 {
        return String::new();
    }

    // SAFETY: AXUIElement::new_application is documented to handle invalid
    // pids by returning a valid element that fails subsequent calls.
    let app = unsafe { AXUIElement::new_application(pid) };

    let focused_attr = CFString::from_str("AXFocusedWindow");
    let title_attr = CFString::from_str("AXTitle");

    let window = match copy_attribute(&app, &focused_attr) {
        Ok(v) => v,
        Err(err) => {
            if (err == AXError::APIDisabled || err == AXError::NotImplemented)
                && !WARNED.swap(true, Ordering::Relaxed)
            {
                eprintln!(
                    "grinch: opener.windowTitle requires Accessibility permission. \
                     Grant it in System Settings → Privacy & Security → Accessibility, \
                     then add Grinch.app to the list."
                );
            }
            return String::new();
        }
    };

    // AXFocusedWindow is documented to return an AXUIElement, but a misbehaving
    // app's AX implementation can hand us back any CFType. Downcast checks
    // CFGetTypeID first; on mismatch we return "" rather than transmuting and
    // walking off into UB.
    let Ok(window_ax) = window.downcast::<AXUIElement>() else {
        return String::new();
    };

    let title = match copy_attribute(&window_ax, &title_attr) {
        Ok(v) => v,
        Err(_) => return String::new(),
    };

    // Same defensive downcast for AXTitle. Some apps return localized
    // CFAttributedString; we only handle plain CFString.
    let Ok(cf_str) = title.downcast::<CFString>() else {
        return String::new();
    };
    cf_str.to_string()
}

/// Wrapper around AXUIElementCopyAttributeValue that returns Result.
fn copy_attribute(
    element: &AXUIElement,
    attribute: &CFString,
) -> Result<CFRetained<CFType>, AXError> {
    let mut out: *const CFType = std::ptr::null();
    let err = unsafe {
        element.copy_attribute_value(
            attribute,
            NonNull::new_unchecked(&mut out as *mut *const CFType),
        )
    };
    if err != AXError::Success {
        return Err(err);
    }
    let Some(non_null) = NonNull::new(out as *mut CFType) else {
        return Err(AXError::Failure);
    };
    Ok(unsafe { CFRetained::from_raw(non_null) })
}

/// Read the current modifier-key state. We use CGEventSourceFlagsState rather
/// than [NSEvent modifierFlags] because Grinch is `LSUIElement` (background,
/// no Dock icon, never activated) — its NSEvent queue is never populated, so
/// `[NSEvent modifierFlags]` reliably returns 0 regardless of what the user
/// is holding. CGEventSourceFlagsState reads global session-wide state, which
/// works in any process.
pub fn current_modifier_flags() -> ModifierFlags {
    let flags = unsafe { CGEventSourceFlagsState(KCG_EVENT_SOURCE_STATE_COMBINED_SESSION_STATE) };
    flags_from_mask(flags)
}

/// Pure decoder for CG event flag bitmasks. Pulled out of
/// `current_modifier_flags` so the bit-position mapping is testable —
/// transposing Option ↔ Alternate is the kind of mistake that's invisible
/// in code review but routes URLs to the wrong browser when held.
fn flags_from_mask(flags: u64) -> ModifierFlags {
    ModifierFlags {
        shift: flags & KCG_EVENT_FLAG_MASK_SHIFT != 0,
        option: flags & KCG_EVENT_FLAG_MASK_ALTERNATE != 0,
        command: flags & KCG_EVENT_FLAG_MASK_COMMAND != 0,
        control: flags & KCG_EVENT_FLAG_MASK_CONTROL != 0,
        caps_lock: flags & KCG_EVENT_FLAG_MASK_ALPHA_SHIFT != 0,
        function: flags & KCG_EVENT_FLAG_MASK_SECONDARY_FN != 0,
    }
}

/// Resolve a user-provided browser identifier (which may be an app display
/// name like "Google Chrome" or a reverse-DNS bundle ID like "com.google.Chrome")
/// to a canonical bundle ID. Returns the input unchanged if no app is found —
/// the caller decides whether to warn or fall back.
///
/// Result is cached: LaunchServices calls
/// (URLForApplicationWithBundleIdentifier + fullPathForApplication) are
/// ~50µs each and dominate the slow path when dynamic `open` fns return
/// browser identifiers per click. Cache lookup is a single HashMap probe
/// under a Mutex. Invalidated alongside the other caches by
/// `invalidate_caches` (NSWorkspace launch/terminate observer), so a
/// browser moved/installed/uninstalled doesn't leave stale entries.
static IDENTIFIER_CACHE: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

pub fn resolve_browser_identifier(name: &str) -> String {
    {
        let cache = IDENTIFIER_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(map) = cache.as_ref()
            && let Some(hit) = map.get(name)
        {
            return hit.clone();
        }
    }
    let resolved = resolve_browser_identifier_uncached(name);
    {
        let mut cache = IDENTIFIER_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let map = cache.get_or_insert_with(HashMap::new);
        // Same insertion-guard as BUNDLE_URL_CACHE — bounded growth even
        // under a config that produces unbounded distinct identifiers.
        if map.len() < CACHE_SOFT_CAP {
            map.insert(name.to_string(), resolved.clone());
        }
    }
    resolved
}

fn resolve_browser_identifier_uncached(name: &str) -> String {
    let workspace = NSWorkspace::sharedWorkspace();
    let name_ns = NSString::from_str(name);

    // Already a bundle ID? URLForApplicationWithBundleIdentifier returns Some
    // when an app with that ID is installed.
    if workspace
        .URLForApplicationWithBundleIdentifier(&name_ns)
        .is_some()
    {
        return name.to_string();
    }

    // Try as an app display name. fullPathForApplication is deprecated since
    // 10.15 but is the only API that resolves a name without LaunchServices
    // gymnastics; it still works on macOS 13+.
    #[allow(deprecated)]
    if let Some(path) = workspace.fullPathForApplication(&name_ns) {
        let url = NSURL::fileURLWithPath(&path);
        if let Some(bundle) = NSBundle::bundleWithURL(&url)
            && let Some(id) = bundle.bundleIdentifier()
        {
            return id.to_string();
        }
    }

    // Couldn't resolve — fall back to the input string. NSWorkspace.open will
    // emit a "browser not found" warning if it really doesn't exist.
    name.to_string()
}

/// Read NSHost's user-friendly + canonical machine identity.
/// Returns `(localized_name, name)` — equivalent to
/// `[[NSHost currentHost] localizedName]` and `[currentHost name]`.
///
/// The two values differ when the user has set a "Computer Name" in
/// System Settings → General → About: localizedName follows that
/// (e.g. "James's MacBook Pro"), while `name` is the canonical
/// hostname (e.g. "jamtur01-mbp"). On a fresh install both are the
/// same. Empty strings if NSHost yields nil for either field.
pub fn host_info() -> (String, String) {
    unsafe {
        let cls = class!(NSHost);
        let host: *mut AnyObject = msg_send![cls, currentHost];
        if host.is_null() {
            return (String::new(), String::new());
        }
        let localized: *mut NSString = msg_send![&*host, localizedName];
        let canonical: *mut NSString = msg_send![&*host, name];
        let l = if localized.is_null() {
            String::new()
        } else {
            (*localized).to_string()
        };
        let c = if canonical.is_null() {
            String::new()
        } else {
            (*canonical).to_string()
        };
        (l, c)
    }
}

/// Read an explicit app bundle's ID for browser-family metadata. Keep the
/// path in BrowserSpec so launching does not substitute another installed copy.
pub fn resolve_browser_path(path: &str) -> Option<String> {
    let path_ns = NSString::from_str(path);
    let url = NSURL::fileURLWithPath(&path_ns);
    if std::path::Path::new(path).exists()
        && let Some(bundle) = NSBundle::bundleWithURL(&url)
        && let Some(id) = bundle.bundleIdentifier()
    {
        return Some(id.to_string());
    }
    eprintln!("grinch: couldn't load bundle at path {path}");
    None
}

pub(crate) fn browser_app_url(spec: &BrowserSpec) -> Option<Retained<NSURL>> {
    if let Some(path) = &spec.app_path {
        if !std::path::Path::new(path).exists() {
            return None;
        }
        return Some(NSURL::fileURLWithPath(&NSString::from_str(path)));
    }
    let url = resolved_app_url(&spec.bundle_id)?;
    if url.isFileURL() && url.checkResourceIsReachableAndReturnError().is_ok() {
        return Some(url);
    }
    if let Some(cache) = BUNDLE_URL_CACHE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_mut()
    {
        cache.remove(&spec.bundle_id);
    }
    let refreshed = resolved_app_url(&spec.bundle_id)?;
    if refreshed.isFileURL() && refreshed.checkResourceIsReachableAndReturnError().is_ok() {
        Some(refreshed)
    } else {
        None
    }
}

pub(crate) const BROWSER_NOT_FOUND: &str =
    "Browser not found; update your config to reference an installed browser";
pub(crate) const BROWSER_IS_GRINCH: &str =
    "Grinch cannot open links in itself; choose another app in your config";
const GRINCH_BUNDLE_ID: &str = "com.grinch.browser";

/// Resolve launch inputs without opening anything, recording unexpected drops.
fn prepare_launch(
    url: &str,
    spec: &BrowserSpec,
    diagnostics: &DiagnosticLog,
) -> Result<(LaunchPlan, Retained<NSURL>, Retained<NSURL>), &'static str> {
    // Decide the launch strategy before native validation. The pure `LaunchPlan`
    // boundary also lets routing diagnostics report the chosen strategy.
    let plan = LaunchPlan::from_spec(spec, url);
    if let LaunchPlan::Suppress = plan {
        if spec.bundle_id.is_empty() {
            return Err(
                "URL suppressed by configuration; check your routing rules and browser profile",
            );
        }
        let message = "Invalid URL; expected an absolute URL with a scheme";
        eprintln!("grinch: {message}: {url:?}");
        diagnostics.write_event(launch_error_event(
            url,
            &spec.bundle_id,
            plan.strategy(),
            message,
        ));
        return Err(message);
    }
    let Some(url_ns) = NSURL::URLWithString(&NSString::from_str(url)) else {
        eprintln!("grinch: invalid URL: {url}");
        diagnostics.write_event(launch_error_event(
            url,
            &spec.bundle_id,
            plan.strategy(),
            "Invalid URL",
        ));
        return Err("Invalid URL");
    };

    if spec.bundle_id.eq_ignore_ascii_case(GRINCH_BUNDLE_ID) {
        eprintln!("grinch: {BROWSER_IS_GRINCH}");
        diagnostics.write_event(launch_error_event(
            url,
            &spec.bundle_id,
            plan.strategy(),
            BROWSER_IS_GRINCH,
        ));
        return Err(BROWSER_IS_GRINCH);
    }

    let Some(app_url) = browser_app_url(spec) else {
        // Suppress instead of falling back to NSWorkspace.openURL with no
        // app: when Grinch is the system default browser (the expected
        // setup), that call dispatches the URL right back to Grinch via
        // Apple Events, the same routing fires, and we loop indefinitely
        // through the OS until something kills the process. A clear
        // error + dropped URL is strictly safer than a runaway loop —
        // the user can fix their config and click again.
        warn_browser_not_found(&spec.bundle_id);
        diagnostics.write_event(launch_error_event(
            url,
            &spec.bundle_id,
            plan.strategy(),
            BROWSER_NOT_FOUND,
        ));
        return Err(BROWSER_NOT_FOUND);
    };
    Ok((plan, url_ns, app_url))
}

/// Open `url` in the given browser app. If the bundle ID is empty (suppress),
/// report suppression without launching. If no installed app matches the ID,
/// the URL is dropped with a one-time warning — NOT routed to the system
/// default browser. Falling back to `NSWorkspace.openURL` with no app would
/// bounce the URL straight back to Grinch (the usual default browser) and
/// loop forever; `prepare_launch` records the failure instead.
/// An explicit target of Grinch also fails before requesting a launch.
/// `on_failure` receives suppression, validation, or native launch errors. Native
/// completions can run on a worker queue and outlive the current engine.
pub fn open_url(
    url: &str,
    spec: &BrowserSpec,
    diagnostics: &DiagnosticLog,
    mtm: MainThreadMarker,
    on_failure: impl Fn(&str) + Send + Sync + 'static,
) -> Result<(), &'static str> {
    let _ = mtm;
    let (plan, url_ns, app_url) = match prepare_launch(url, spec, diagnostics) {
        Ok(prepared) => prepared,
        Err(message) => {
            on_failure(message);
            return Err(message);
        }
    };
    let workspace = NSWorkspace::sharedWorkspace();
    let cfg = NSWorkspaceOpenConfiguration::configuration();
    // Native failure tests must not wait for a user to dismiss macOS alerts.
    #[cfg(test)]
    cfg.setPromptsUserIfNeeded(false);
    // macOS Recent Items defaults to *adding* every URL Grinch routes,
    // which clogs the system menu with one entry per routed click.
    // Browsers maintain their own history; the OS-wide Recent list is
    // for user-initiated document opens, not a router's pass-through.
    cfg.setAddsToRecentItems(false);

    // Launch-completion diagnostic: NSWorkspace copies the block, so it
    // outlives this scope and fires on an arbitrary queue when the launch
    // resolves. Logs failures always (successes only under GRINCH_DEBUG),
    // tagged with the strategy — the async outcome the JSONL resolve event
    // (which records the strategy at resolve time) can't capture.
    let handler = launch_completion_handler(
        plan.strategy(),
        spec.bundle_id.clone(),
        url.to_string(),
        diagnostics.event_sink(),
        on_failure,
    );

    match plan {
        // Handled by the early return above; kept exhaustive so adding a
        // variant is a compile error rather than a silent fall-through.
        LaunchPlan::Suppress => {}
        // No custom args: hand the URL to the app via openURLs. LaunchServices
        // routes it into a running instance — the simple, window-reusing path.
        LaunchPlan::OpenUrls { activates } => {
            if !activates {
                cfg.setActivates(false);
            }
            let urls = NSArray::from_retained_slice(&[url_ns]);
            workspace.openURLs_withApplicationAtURL_configuration_completionHandler(
                &urls,
                &app_url,
                &cfg,
                Some(&handler),
            );
        }
        // Custom args (profile / incognito / new-window): pass them plus the
        // URL as the launch command line via openApplicationAtURL. This is a
        // *launch* call, so the flags reach the browser's argv. `new_instance`
        // is required because macOS drops `configuration.arguments` when it
        // delivers to an already-running instance — that was the bug behind
        // held-shift not routing to the Convergint profile (the URL arrived
        // via Apple Event GURL, where --profile-directory is ignored).
        LaunchPlan::LaunchApplication {
            args,
            new_instance,
            activates,
        } => {
            if !activates {
                cfg.setActivates(false);
            }
            if new_instance {
                cfg.setCreatesNewApplicationInstance(true);
            }
            let args_ns: Vec<Retained<NSString>> =
                args.iter().map(|s| NSString::from_str(s)).collect();
            let arr = NSArray::from_retained_slice(&args_ns);
            cfg.setArguments(&arr);
            workspace.openApplicationAtURL_configuration_completionHandler(
                &app_url,
                &cfg,
                Some(&handler),
            );
        }
    }
    Ok(())
}

/// Log the "browser not found" drop. Verbose (with a fix hint) on the first
/// occurrence per process; terse thereafter so a misconfigured rule that
/// fires on every click doesn't spam stderr.
fn warn_browser_not_found(bundle_id: &str) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        eprintln!(
            "grinch: browser not found ({bundle_id}); URL dropped. Edit your config \
             to reference an installed browser (bundle ID or app name)."
        );
    } else {
        eprintln!("grinch: browser not found ({bundle_id}); URL dropped");
    }
}

/// GRINCH_DEBUG=1 makes [`launch_completion_handler`] also log *successful*
/// launches (failures are always logged). Read once.
fn launch_debug() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("GRINCH_DEBUG")
            .map(|v| v == "1")
            .unwrap_or(false)
    })
}

/// Build the completion handler handed to NSWorkspace's launch APIs. On
/// failure (non-null `NSError`) it records JSONL and stderr diagnostics with
/// the URL, launch strategy, bundle ID, and native error. Success stays silent
/// unless GRINCH_DEBUG is set. Returned as an `RcBlock` — NSWorkspace copies the
/// block, so the caller may drop its handle once the launch call returns.
fn launch_completion_handler(
    strategy: &'static str,
    bundle: String,
    url: String,
    record_event: impl Fn(serde_json::Value) + Send + Sync + 'static,
    on_failure: impl Fn(&str) + Send + Sync + 'static,
) -> RcBlock<dyn Fn(*mut NSRunningApplication, *mut NSError)> {
    RcBlock::new(
        move |_app: *mut NSRunningApplication, error: *mut NSError| {
            if error.is_null() {
                if launch_debug() {
                    eprintln!("grinch: launch ok (strategy={strategy}, bundle={bundle})");
                }
            } else {
                let err = unsafe { &*error };
                let message = err.localizedDescription().to_string();
                eprintln!(
                    "grinch: launch failed (strategy={strategy}, bundle={bundle}): {}",
                    message
                );
                let mut event = launch_error_event(&url, &bundle, strategy, &message);
                event["errorDomain"] = serde_json::json!(err.domain().to_string());
                event["errorCode"] = serde_json::json!(err.code());
                record_event(event);
                on_failure(&message);
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removed_cached_app_bundle_is_not_returned() {
        const CHILD: &str = "GRINCH_STALE_APP_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "workspace::tests::removed_cached_app_bundle_is_not_returned",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let id = format!("com.grinch.test.removed-{}", std::process::id());
        let path = std::env::temp_dir().join(format!("grinch stale # {}.app", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
        let encoded = url.absoluteString().unwrap().to_string();
        BUNDLE_URL_CACHE
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert(id.clone(), Some(encoded));
        let spec = BrowserSpec {
            bundle_id: id,
            app_path: None,
            args: Vec::new(),
            open_in_background: false,
            creates_new_instance: false,
        };
        assert!(browser_app_url(&spec).is_some());
        std::fs::remove_dir(&path).unwrap();
        assert!(browser_app_url(&spec).is_none());
    }

    #[test]
    fn duplicate_cleanup_lock_serializes_contenders() {
        const CHILD_DIR: &str = "GRINCH_STARTUP_LOCK_TEST_DIR";
        if let Some(directory) = std::env::var_os(CHILD_DIR) {
            let directory = std::path::PathBuf::from(directory);
            std::fs::write(directory.join("started"), "started").unwrap();
            let (_lock, waited) =
                lock_duplicate_cleanup(&directory, std::time::Duration::from_secs(3)).unwrap();
            assert!(waited);
            std::fs::write(directory.join("acquired"), "acquired").unwrap();
            return;
        }
        let directory =
            std::env::temp_dir().join(format!("grinch-startup-lock-{}", std::process::id()));
        let first = lock_duplicate_cleanup(&directory, std::time::Duration::from_secs(3)).unwrap();
        assert!(!first.1);
        assert_eq!(
            lock_duplicate_cleanup(&directory, std::time::Duration::from_millis(50))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::TimedOut
        );
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "workspace::tests::duplicate_cleanup_lock_serializes_contenders",
            ])
            .env(CHILD_DIR, &directory)
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !directory.join("started").exists() {
            assert!(std::time::Instant::now() < deadline, "child did not start");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!directory.join("acquired").exists());
        drop(first);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child did not acquire the released lock");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(status.success());
        assert!(directory.join("acquired").exists());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn launch_completion_errors_are_durable() {
        let diagnostics = crate::engine::integration_tests::isolated_diagnostics();
        let path = diagnostics.ensure_file().unwrap();
        for strategy in ["open_urls", "launch_new_instance"] {
            let record_event = diagnostics.event_sink();
            std::thread::spawn(move || {
                let failures = Arc::new(Mutex::new(Vec::new()));
                let observed = Arc::clone(&failures);
                let handler = launch_completion_handler(
                    strategy,
                    "missing.browser".to_string(),
                    "https://example.com/".to_string(),
                    record_event,
                    move |message| observed.lock().unwrap().push(message.to_string()),
                );
                let error = unsafe {
                    NSError::errorWithDomain_code_userInfo(
                        &NSString::from_str("GrinchTestLaunchError"),
                        42,
                        None,
                    )
                };
                handler.call((std::ptr::null_mut(), Retained::as_ptr(&error).cast_mut()));
                handler.call((std::ptr::null_mut(), std::ptr::null_mut()));
                assert_eq!(
                    *failures.lock().unwrap(),
                    [error.localizedDescription().to_string()],
                    "only native errors should invoke the failure callback"
                );
            })
            .join()
            .unwrap();
        }
        let rows: Vec<serde_json::Value> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            rows.len(),
            2,
            "both failures must be logged; successes stay quiet"
        );
        for (row, strategy) in rows.iter().zip(["open_urls", "launch_new_instance"]) {
            assert_eq!(row["event"], "launch_error");
            assert_eq!(row["browser"], "missing.browser");
            assert_eq!(row["url"], "https://example.com/");
            assert_eq!(row["strategy"], strategy);
            assert_eq!(row["errorDomain"], "GrinchTestLaunchError");
            assert_eq!(row["errorCode"], 42);
            assert!(!row["message"].as_str().unwrap().is_empty());
            assert!(row["ts"].is_number());
        }
    }

    #[test]
    fn launch_preflight_logs_drops_but_not_deliberate_suppression() {
        let engine = crate::engine::integration_tests::build_engine(
            "module.exports = { default: 'com.grinch.test.missing-browser' };",
        );
        let diagnostics = engine.diagnostics();
        let path = diagnostics.ensure_file().unwrap();
        let result = engine.resolve(
            "https://example.com/",
            &Opener::default(),
            ModifierFlags::default(),
        );
        assert!(prepare_launch("--incognito", &result.browser, diagnostics).is_err());
        assert!(prepare_launch("https://[invalid", &result.browser, diagnostics).is_err());
        assert!(prepare_launch("https://example.com/", &result.browser, diagnostics).is_err());
        let mut missing_path = (*result.browser).clone();
        missing_path.app_path = Some(
            std::env::temp_dir()
                .join(format!("grinch-missing-{}.app", std::process::id()))
                .to_string_lossy()
                .into_owned(),
        );
        for args in [vec![], vec!["--test".to_string()]] {
            missing_path.args = args;
            missing_path.creates_new_instance = !missing_path.args.is_empty();
            assert!(prepare_launch("https://example.com/", &missing_path, diagnostics).is_err());
        }
        let mut suppressed = (*result.browser).clone();
        suppressed.bundle_id.clear();
        assert!(prepare_launch("https://example.com/", &suppressed, diagnostics).is_err());
        let rows: Vec<serde_json::Value> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 5);
        assert!(rows.iter().all(|row| row["event"] == "launch_error"));
        assert_eq!(rows[0]["strategy"], "suppress");
        assert_eq!(rows[0]["url"], "--incognito");
        assert_eq!(rows[1]["message"], "Invalid URL");
        assert_eq!(rows[2]["strategy"], "open_urls");
        assert_eq!(rows[2]["browser"], "com.grinch.test.missing-browser");
        assert!(
            rows[2]["message"]
                .as_str()
                .unwrap()
                .contains("Browser not found")
        );
        assert_eq!(rows[3]["strategy"], "open_urls");
        assert_eq!(rows[4]["strategy"], "launch_new_instance");
    }

    #[test]
    fn launch_preflight_rejects_grinch_targets() {
        let path = std::env::temp_dir().join(format!(
            "grinch-self-target-{}.app",
            objc2_foundation::NSUUID::new().UUIDString()
        ));
        std::fs::create_dir_all(path.join("Contents")).unwrap();
        std::fs::write(
            path.join("Contents/Info.plist"),
            include_str!("../Info.plist"),
        )
        .unwrap();

        let quoted_path = serde_json::to_string(&path).unwrap();
        let engine = crate::engine::integration_tests::build_engine(&format!(
            "module.exports = {{ default: 'com.grinch.browser', rules: [
                {{ match: 'case.example', open: 'COM.GRINCH.BROWSER' }},
                {{ match: 'path.example', open: {{ name: {quoted_path}, args: ['--test'] }} }},
            ] }};"
        ));
        let diagnostics = engine.diagnostics();
        let log_path = diagnostics.ensure_file().unwrap();
        let mut outcomes = Vec::new();
        for url in [
            "https://example.com/",
            "https://case.example/",
            "https://path.example/",
        ] {
            let result = engine.resolve(url, &Opener::default(), ModifierFlags::default());
            outcomes.push(prepare_launch(&result.url, &result.browser, diagnostics).err());
        }
        std::fs::remove_dir_all(path).unwrap();

        assert_eq!(outcomes, [Some(BROWSER_IS_GRINCH); 3]);
        let log = std::fs::read_to_string(log_path).unwrap();
        let events: Vec<serde_json::Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.len(), 3);
        assert!(events.iter().all(|event| event["event"] == "launch_error"));
        assert_eq!(events[2]["strategy"], "launch_new_instance");
    }

    #[test]
    fn sender_lookups_reject_invalid_missing_and_self_pids() {
        let self_pid = NSProcessInfo::processInfo().processIdentifier();
        for pid in [-1, 0, i32::MAX, self_pid] {
            assert!(opener_from_pid(pid).is_none(), "full lookup for {pid}");
            assert!(opener_id_from_pid(pid).is_none(), "ID lookup for {pid}");
        }
    }

    #[test]
    fn opener_identity_excludes_self_and_preserves_other_callers() {
        let cases = [
            (41, "com.grinch.browser", Some("com.grinch.browser"), true),
            (42, "com.grinch.browser", Some("com.grinch.browser"), true),
            (41, "", Some("com.grinch.browser"), true),
            (41, "", None, true),
            (42, "com.apple.Safari", Some("com.grinch.browser"), false),
            (42, "", Some("com.grinch.browser"), false),
            (42, "com.apple.Safari", None, false),
            (42, "", None, false),
            (42, "", Some(""), false),
        ];
        for (pid, bundle_id, self_bundle_id, expected) in cases {
            assert_eq!(
                is_self_opener(pid, bundle_id, 41, self_bundle_id),
                expected,
                "pid={pid}, bundle_id={bundle_id:?}, self_bundle_id={self_bundle_id:?}"
            );
        }
    }

    #[test]
    fn flags_from_mask_zero_means_no_modifiers() {
        let m = flags_from_mask(0);
        assert!(!m.shift && !m.option && !m.command && !m.control);
        assert!(!m.caps_lock && !m.function);
    }

    #[test]
    fn flags_from_mask_decodes_each_bit_individually() {
        let m = flags_from_mask(KCG_EVENT_FLAG_MASK_SHIFT);
        assert!(m.shift && !m.option && !m.command && !m.control);

        let m = flags_from_mask(KCG_EVENT_FLAG_MASK_ALTERNATE);
        assert!(!m.shift && m.option && !m.command && !m.control);

        let m = flags_from_mask(KCG_EVENT_FLAG_MASK_COMMAND);
        assert!(!m.shift && !m.option && m.command && !m.control);

        let m = flags_from_mask(KCG_EVENT_FLAG_MASK_CONTROL);
        assert!(!m.shift && !m.option && !m.command && m.control);

        let m = flags_from_mask(KCG_EVENT_FLAG_MASK_ALPHA_SHIFT);
        assert!(m.caps_lock && !m.shift && !m.function);

        let m = flags_from_mask(KCG_EVENT_FLAG_MASK_SECONDARY_FN);
        assert!(m.function && !m.caps_lock && !m.shift);
    }

    #[test]
    fn flags_from_mask_decodes_combinations() {
        let m = flags_from_mask(KCG_EVENT_FLAG_MASK_SHIFT | KCG_EVENT_FLAG_MASK_COMMAND);
        assert!(m.shift && m.command);
        assert!(!m.option && !m.control);
    }

    #[test]
    fn flags_from_mask_ignores_irrelevant_high_bits() {
        // CG events carry other flag bits we don't surface — bit 21 is the
        // help-key mask, bit 24+ are device-specific. They shouldn't flip
        // our fields.
        let unrelated = (1u64 << 21) | (1u64 << 24);
        let m = flags_from_mask(unrelated);
        assert!(!m.shift && !m.option && !m.command && !m.control);
        assert!(!m.caps_lock && !m.function);
    }

    #[test]
    fn flags_from_mask_alternate_is_option_not_some_other_thing() {
        // Regression guard against transposing Option (kCGEventFlagMaskAlternate,
        // bit 19) with Control (bit 18) or Command (bit 20).
        assert_eq!(KCG_EVENT_FLAG_MASK_ALTERNATE, 1u64 << 19);
        assert_eq!(KCG_EVENT_FLAG_MASK_CONTROL, 1u64 << 18);
        assert_eq!(KCG_EVENT_FLAG_MASK_COMMAND, 1u64 << 20);
        assert_eq!(KCG_EVENT_FLAG_MASK_SHIFT, 1u64 << 17);
    }

    #[test]
    fn running_apps_cached_returns_same_arc_until_invalidated() {
        // Reset cache state so we don't depend on test ordering. Other
        // tests may have populated it via direct calls or via engine
        // resolves that touched a `running()` matcher.
        invalidate_caches();
        let a = running_apps_cached();
        let b = running_apps_cached();
        // Same Arc means subsequent reads avoid re-fetching the
        // NSWorkspace snapshot — the win this cache exists to give us.
        assert!(Arc::ptr_eq(&a, &b));
        invalidate_caches();
        let c = running_apps_cached();
        assert!(!Arc::ptr_eq(&a, &c));
    }
}
