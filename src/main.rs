//! HALp - Hold Fn key, speak, paste transcribed text
//!
//! Uses local Whisper (large-v3-turbo) for transcription via whisper.cpp.
//! No cloud APIs, no API keys, no costs.
//!
//! Config files (~/.config/haalp/):
//!   auto_return  - Auto-press Return after paste ("1" to enable)
//!   keywords     - Custom vocabulary (one per line)
//!   models/ggml-large-v3-turbo.bin - Whisper model file

use std::collections::HashMap;
use std::env;
use std::ffi::c_void;
use std::io::Read;
use std::io::Write as IoWrite;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use arboard::Clipboard;
use cocoa::appkit::{NSApp, NSApplication, NSApplicationActivationPolicyAccessory, NSMenu};
use cocoa::base::{id, nil};
use cocoa::foundation::{NSAutoreleasePool, NSString};
use core_foundation::runloop::{kCFRunLoopCommonModes, CFRunLoop};
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventType,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::Stream;
use objc::declare::ClassDecl;
use objc::runtime::{Class, Object, Sel};
use objc::{class, msg_send, sel, sel_impl};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

// ============================================================================
// Keyboard layout detection (for non-Latin layouts like Russian)
// ============================================================================

static KEYCODE_MAP: OnceLock<HashMap<char, u16>> = OnceLock::new();

#[repr(C)]
struct UCKeyboardLayout {
    _opaque: [u8; 0],
}

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> *const c_void;
    fn TISGetInputSourceProperty(input_source: *const c_void, property_key: *const c_void) -> *const c_void;
    fn LMGetKbdType() -> u32;
    static kTISPropertyUnicodeKeyLayoutData: *const c_void;
}

#[link(name = "CoreServices", kind = "framework")]
extern "C" {
    fn UCKeyTranslate(
        key_layout_ptr: *const UCKeyboardLayout,
        virtual_key_code: u16,
        key_action: u16,
        modifier_key_state: u32,
        keyboard_type: u32,
        key_translate_options: u32,
        dead_key_state: *mut u32,
        max_string_length: usize,
        actual_string_length: *mut usize,
        unicode_string: *mut u16,
    ) -> i32;
}

const KUC_KEY_ACTION_DISPLAY: u16 = 3;
const QWERTY_V_KEYCODE: u16 = 9;

fn build_char_to_keycode_map() -> HashMap<char, u16> {
    let mut map = HashMap::new();
    unsafe {
        let input_source = TISCopyCurrentASCIICapableKeyboardLayoutInputSource();
        if input_source.is_null() {
            return map;
        }
        let layout_data_ref = TISGetInputSourceProperty(input_source, kTISPropertyUnicodeKeyLayoutData);
        if layout_data_ref.is_null() {
            core_foundation::base::CFRelease(input_source);
            return map;
        }
        let layout_data: core_foundation::data::CFData =
            core_foundation::base::TCFType::wrap_under_get_rule(layout_data_ref as *const _);
        let layout_ptr = layout_data.bytes().as_ptr() as *const UCKeyboardLayout;
        let kbd_type = LMGetKbdType();
        for keycode in 0u16..128 {
            let mut dead_key_state: u32 = 0;
            let mut char_buf: [u16; 4] = [0; 4];
            let mut actual_len: usize = 0;
            let result = UCKeyTranslate(
                layout_ptr, keycode, KUC_KEY_ACTION_DISPLAY, 0, kbd_type, 0,
                &mut dead_key_state, char_buf.len(), &mut actual_len, char_buf.as_mut_ptr(),
            );
            if result == 0 && actual_len == 1 {
                if let Some(ch) = char::from_u32(u32::from(char_buf[0])) {
                    map.entry(ch.to_ascii_lowercase()).or_insert(keycode);
                }
            }
        }
        core_foundation::base::CFRelease(input_source);
    }
    map
}

fn get_paste_keycode() -> u16 {
    let map = KEYCODE_MAP.get_or_init(build_char_to_keycode_map);
    map.get(&'v').copied().unwrap_or(QWERTY_V_KEYCODE)
}

// ============================================================================
// Main application
// ============================================================================

const FN_KEY_FLAG: u64 = 0x800000;
const OPTION_KEY_FLAG: u64 = 0x80000;
const SHIFT_KEY_FLAG: u64 = 0x20000;
const WHISPER_SAMPLE_RATE: u32 = 16000;

struct AppState {
    audio_buffer: Arc<Mutex<Vec<f32>>>,
    sample_rate: std::sync::atomic::AtomicU32,
    whisper_ctx: Arc<WhisperContext>,
}

static mut STATUS_ITEM: *mut Object = std::ptr::null_mut();
// Whether a recording is in progress (drives the menu-bar icon).
static RECORDING: AtomicBool = AtomicBool::new(false);
static AUTO_RETURN: AtomicBool = AtomicBool::new(false);
static mut AUTO_RETURN_ITEM: *mut Object = std::ptr::null_mut();

// Language mode: 0 = English, 1 = Spanish, 2 = Bilingual (auto-detect)
static LANGUAGE_MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static mut LANGUAGE_ITEM: *mut Object = std::ptr::null_mut();

// Shift brake: if Shift is pressed during recording, suppress auto-return
static SHIFT_BRAKE: AtomicBool = AtomicBool::new(false);

// Overlay: highlight focused text field (on by default)
static HIGHLIGHT_MODE: AtomicBool = AtomicBool::new(true);
static mut HIGHLIGHT_ITEM: *mut Object = std::ptr::null_mut();
static mut OVERLAY_WINDOW: *mut Object = std::ptr::null_mut();

// AI Watcher state
static WATCHER_ENABLED: AtomicBool = AtomicBool::new(true);
static WATCHER_SOUND: AtomicBool = AtomicBool::new(true);
static WATCHER_DESKTOP: AtomicBool = AtomicBool::new(true);
static WATCHER_FLASH: AtomicBool = AtomicBool::new(true);
static WATCHER_BOUNCE: AtomicBool = AtomicBool::new(true);
static mut WATCHER_ENABLED_ITEM: *mut Object = std::ptr::null_mut();
static mut WATCHER_SOUND_ITEM: *mut Object = std::ptr::null_mut();
static mut WATCHER_DESKTOP_ITEM: *mut Object = std::ptr::null_mut();
static mut WATCHER_FLASH_ITEM: *mut Object = std::ptr::null_mut();
static mut WATCHER_BOUNCE_ITEM: *mut Object = std::ptr::null_mut();
static mut WATCHER_APP_CLAUDE_ITEM: *mut Object = std::ptr::null_mut();
static mut WATCHER_APP_CHATGPT_ITEM: *mut Object = std::ptr::null_mut();
static mut WATCHER_SRC_NOTIFDB_ITEM: *mut Object = std::ptr::null_mut();
static mut WATCHER_SRC_NETWORK_ITEM: *mut Object = std::ptr::null_mut();
static mut WATCHER_SRC_AX_ITEM: *mut Object = std::ptr::null_mut();
static mut WATCHER_SRC_BROWSER_ITEM: *mut Object = std::ptr::null_mut();
static mut WATCHER_SRC_TITLE_ITEM: *mut Object = std::ptr::null_mut();

// Onboarding wizard
static mut ONBOARDING_WINDOW: *mut Object = std::ptr::null_mut();
static mut ONBOARDING_STEP: u8 = 0;
static mut ONBOARDING_VIEWS: [*mut Object; 4] = [std::ptr::null_mut(); 4];
static mut STEP_LABEL: *mut Object = std::ptr::null_mut();
static mut NEXT_BUTTON: *mut Object = std::ptr::null_mut();
static mut BACK_BUTTON: *mut Object = std::ptr::null_mut();
static mut ONBOARDING_HANDLER: *mut Object = std::ptr::null_mut();
static mut MENU_HANDLER: *mut Object = std::ptr::null_mut();
static SHOW_ONBOARDING_ON_LAUNCH: AtomicBool = AtomicBool::new(false);
static EVENT_TAP_REGISTERED: AtomicBool = AtomicBool::new(false);
static FIRST_LAUNCH_SESSION: AtomicBool = AtomicBool::new(false);
static POLLING_PERMISSIONS: AtomicBool = AtomicBool::new(false);
static mut PERM_GRANT_BTNS: [*mut Object; 3] = [std::ptr::null_mut(); 3];
static mut PERM_STATUS_LABELS: [*mut Object; 3] = [std::ptr::null_mut(); 3];
static mut RELAUNCH_BTN: *mut Object = std::ptr::null_mut();

fn is_first_launch() -> bool {
    if let Some(home) = home_dir() {
        let path = std::path::Path::new(&home)
            .join(".config")
            .join("haalp")
            .join("onboarded");
        return !path.exists();
    }
    false
}

fn mark_onboarded() {
    if let Some(home) = home_dir() {
        let path = std::path::Path::new(&home)
            .join(".config")
            .join("haalp")
            .join("onboarded");
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        let _ = std::fs::write(&path, "1");
    }
}

fn open_system_settings(privacy_pane: &str) {
    let url = format!(
        "x-apple.systempreferences:com.apple.preference.security?Privacy_{}",
        privacy_pane
    );
    let _ = std::process::Command::new("open").arg(&url).spawn();
}

fn parse_corrections(content: &str) -> Vec<(String, String)> {
    content
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let mut parts = l.splitn(2, '=');
            let from = parts.next()?.trim().to_string();
            let to = parts.next()?.trim().to_string();
            if from.is_empty() { None } else { Some((from, to)) }
        })
        .collect()
}

fn load_corrections() -> Vec<(String, String)> {
    read_config_file("corrections")
        .map(|content| parse_corrections(&content))
        .unwrap_or_default()
}

/// Apply corrections in file order: plain, case-sensitive substring replacement.
fn apply_corrections(text: &str, corrections: &[(String, String)]) -> String {
    corrections
        .iter()
        .fold(text.to_string(), |acc, (from, to)| acc.replace(from.as_str(), to.as_str()))
}

fn parse_keywords(content: &str) -> Vec<String> {
    content
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

fn load_keywords() -> Vec<String> {
    read_config_file("keywords")
        .map(|content| parse_keywords(&content))
        .unwrap_or_default()
}

fn ensure_corrections_file() {
    if let Some(home) = home_dir() {
        let path = std::path::Path::new(&home)
            .join(".config")
            .join("haalp")
            .join("corrections");
        if !path.exists() {
            let _ = std::fs::create_dir_all(path.parent().unwrap());
            let _ = std::fs::write(
                &path,
                "# Post-processing corrections (one per line)\n\
                 # Format: misspelling=correction\n\
                 # Add corrections here, e.g.:\n\
                 # Halp=HALp\n",
            );
        }
    }
}

/// Resolve the user's home directory.
///
/// Prefers `$HOME`, but falls back to `NSHomeDirectory()` (which reads the
/// user record rather than the environment). macOS does not reliably set
/// `$HOME` when it relaunches the app after a permission change, and relying on
/// the env var alone made every path (model, config, even error.log) resolve to
/// nothing — surfacing as a spurious "Whisper model not found" alert on relaunch.
fn home_dir() -> Option<std::ffi::OsString> {
    if let Some(h) = env::var_os("HOME") {
        if !h.is_empty() {
            return Some(h);
        }
    }
    unsafe {
        #[link(name = "Foundation", kind = "framework")]
        extern "C" {
            fn NSHomeDirectory() -> id;
        }
        let _pool = NSAutoreleasePool::new(nil);
        let ns: id = NSHomeDirectory();
        if ns == nil {
            return None;
        }
        let c_str: *const std::os::raw::c_char = msg_send![ns, UTF8String];
        if c_str.is_null() {
            return None;
        }
        let s = std::ffi::CStr::from_ptr(c_str).to_string_lossy().into_owned();
        if s.is_empty() { None } else { Some(std::ffi::OsString::from(s)) }
    }
}

// ============================================================================
// Pure decision helpers (extracted from UI/side-effecting code for unit tests)
// ============================================================================

/// The `~/.config/haalp` directory.
fn config_dir() -> Option<std::path::PathBuf> {
    home_dir().map(|h| std::path::Path::new(&h).join(".config").join("haalp"))
}

/// Path to a file inside `~/.config/haalp`.
fn config_path(name: &str) -> Option<std::path::PathBuf> {
    config_dir().map(|d| d.join(name))
}

/// Whisper language code for a language mode (0=English, 1=Spanish, 2=auto).
fn whisper_language(mode: u8) -> Option<&'static str> {
    match mode {
        1 => Some("es"),
        2 => None, // auto-detect
        _ => Some("en"),
    }
}

/// Build Whisper's initial prompt from custom keywords (empty string if none).
fn build_initial_prompt(keywords: &[String]) -> String {
    if keywords.is_empty() {
        String::new()
    } else {
        keywords.join(", ")
    }
}

/// Whether a Claude window title signals a finished response (🔔 bell icon).
fn title_indicates_done(title: &str) -> bool {
    title.contains('\u{1F514}')
}

/// What to do with the microphone for a given AVAuthorizationStatus
/// (0=notDetermined, 1=restricted, 2=denied, 3=authorized).
#[derive(Debug, PartialEq, Eq)]
enum MicGate {
    Proceed,
    Request,
    Denied,
}

fn mic_gate(status: i64) -> MicGate {
    match status {
        0 => MicGate::Request,
        1 | 2 => MicGate::Denied,
        _ => MicGate::Proceed,
    }
}

/// Next language mode when toggling bilingual (2 = bilingual, 0 = English).
fn next_language_mode(current: u8) -> u8 {
    if current == 2 { 0 } else { 2 }
}

/// Menu-bar icon for the current recording state.
fn status_icon(recording: bool) -> &'static str {
    if recording { "🔴" } else { "🟠" }
}

/// Previous onboarding step, or None if already at the first.
fn prev_onboarding_step(step: u8) -> Option<u8> {
    if step > 0 { Some(step - 1) } else { None }
}

/// Next onboarding step, or None if the wizard should finish.
fn next_onboarding_step(step: u8) -> Option<u8> {
    if step < 3 { Some(step + 1) } else { None }
}

/// Whether to auto-press Return after pasting (Shift acts as a one-shot brake).
fn should_press_return(auto_return: bool, shift_brake: bool) -> bool {
    auto_return && !shift_brake
}

/// Whether a modifier-flags bitfield has a given key flag set.
fn flag_set(flags: u64, mask: u64) -> bool {
    (flags & mask) != 0
}

/// Whether the configured push-to-talk key is down: Fn, or Option as fallback.
fn key_pressed_from_flags(flags: u64, use_fn: bool) -> bool {
    flag_set(flags, if use_fn { FN_KEY_FLAG } else { OPTION_KEY_FLAG })
}

/// Whether the Shift "brake" should engage (Shift held while already recording).
fn should_engage_brake(prev_pressed: bool, shift_pressed: bool) -> bool {
    prev_pressed && shift_pressed
}

/// Start/stop transition implied by the key state vs. the previous event.
#[derive(Debug, PartialEq, Eq)]
enum RecordingTransition {
    Start,
    Stop,
    None,
}

fn recording_transition(key_pressed: bool, prev_pressed: bool) -> RecordingTransition {
    match (key_pressed, prev_pressed) {
        (true, false) => RecordingTransition::Start,
        (false, true) => RecordingTransition::Stop,
        _ => RecordingTransition::None,
    }
}

fn read_config_file(name: &str) -> Option<String> {
    let path = config_path(name)?;
    let key = std::fs::read_to_string(&path).ok()?;
    let key = key.trim();
    if key.is_empty() { None } else { Some(key.to_string()) }
}

const MAX_LOG_BYTES: u64 = 1_000_000;

fn log_error(msg: &str) {
    if let Some(home) = home_dir() {
        let dir = std::path::Path::new(&home).join(".config").join("haalp");
        // Ensure the config dir exists so logging works even on a fresh install
        // or before other setup has run.
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("error.log");
        // Cap the log: once it passes MAX_LOG_BYTES, keep only the most recent
        // half (trimmed to a line boundary) so it can't grow unbounded.
        if std::fs::metadata(&path).map_or(false, |m| m.len() > MAX_LOG_BYTES) {
            if let Ok(bytes) = std::fs::read(&path) {
                let cut = bytes.len().saturating_sub((MAX_LOG_BYTES / 2) as usize);
                let start = bytes[cut..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(cut, |i| cut + i + 1);
                let _ = std::fs::write(&path, &bytes[start..]);
            }
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
            let _ = writeln!(f, "[{}] {}", now, msg);
        }
    }
    eprintln!("[haalp] {}", msg);
}

/// The .app bundle the running executable lives in (`<X>.app/Contents/MacOS/haalp`),
/// or None for a bare `cargo run` binary. Used instead of a hard-coded
/// /Applications path so the app works from ~/Applications or a renamed bundle.
fn app_bundle_path() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let contents = exe.parent()?.parent()?;
    if contents.file_name()? != "Contents" {
        return None;
    }
    Some(contents.parent()?.to_path_buf())
}

fn get_sound_path(name: &str) -> Option<std::path::PathBuf> {
    // 1. Check bundled sounds in the running app bundle's Resources
    if let Some(bundle) = app_bundle_path() {
        let bundle_path = bundle
            .join("Contents/Resources/sounds")
            .join(format!("{}.wav", name));
        if bundle_path.exists() {
            return Some(bundle_path);
        }
    }
    // 2. Check sounds dir next to binary (dev mode)
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            // cargo build: target/release/haalp → ../../sounds/
            let dev_path = parent.join("../../sounds").join(format!("{}.wav", name));
            if dev_path.exists() {
                return Some(dev_path.canonicalize().unwrap_or(dev_path));
            }
        }
    }
    // 3. Check system sounds (macOS)
    for ext in &["aiff", "wav", "mp3"] {
        let sys_path = std::path::Path::new("/System/Library/Sounds")
            .join(format!("{}.{}", name, ext));
        if sys_path.exists() {
            return Some(sys_path);
        }
    }
    None
}

fn play_sound(name: &str, volume: f32) {
    if let Some(path) = get_sound_path(name) {
        let vol_str = format!("{:.2}", volume.clamp(0.0, 1.0));
        let _ = std::process::Command::new("afplay")
            .arg("-v")
            .arg(&vol_str)
            .arg(&path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

fn show_notification(msg: &str) {
    unsafe {
        let _pool = NSAutoreleasePool::new(nil);
        let center: id = msg_send![class!(NSUserNotificationCenter), defaultUserNotificationCenter];
        let notification: id = msg_send![class!(NSUserNotification), new];
        let title = NSString::alloc(nil).init_str("HALp");
        let body = NSString::alloc(nil).init_str(msg);
        let _: () = msg_send![notification, setTitle: title];
        let _: () = msg_send![notification, setInformativeText: body];
        let _: () = msg_send![center, deliverNotification: notification];
    }
}

// ============================================================================
// AI Watcher — idle detector and notification
// ============================================================================

const WATCHER_IDLE_TIMEOUT_MS: u64 = 2000;
const WATCHER_MIN_ACTIVITY_MS: u64 = 1000;
const WATCHER_COOLDOWN_MS: u64 = 12_000;
/// The AI desktop apps the watcher can monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum AiApp {
    Claude,
    ChatGpt,
}

impl AiApp {
    const ALL: [AiApp; 2] = [AiApp::Claude, AiApp::ChatGpt];

    fn bundle_id(self) -> &'static str {
        match self {
            AiApp::Claude => "com.anthropic.claudefordesktop",
            AiApp::ChatGpt => "com.openai.chat",
        }
    }

    fn label(self) -> &'static str {
        match self {
            AiApp::Claude => "Claude",
            AiApp::ChatGpt => "ChatGPT",
        }
    }

    fn from_bundle_id(bid: &str) -> Option<AiApp> {
        AiApp::ALL.into_iter().find(|a| a.bundle_id() == bid)
    }

    /// Whether the user has enabled watching this app.
    fn enabled(self) -> bool {
        match self {
            AiApp::Claude => WATCHER_APP_CLAUDE.load(Ordering::SeqCst),
            AiApp::ChatGpt => WATCHER_APP_CHATGPT.load(Ordering::SeqCst),
        }
    }
}

// Per-app and per-detector-source watcher toggles (all default on).
static WATCHER_APP_CLAUDE: AtomicBool = AtomicBool::new(true);
static WATCHER_APP_CHATGPT: AtomicBool = AtomicBool::new(true);
static WATCHER_SRC_NOTIFDB: AtomicBool = AtomicBool::new(true);
static WATCHER_SRC_NETWORK: AtomicBool = AtomicBool::new(false); // heuristic/noisy — opt-in
static WATCHER_SRC_AX: AtomicBool = AtomicBool::new(true);
static WATCHER_SRC_BROWSER: AtomicBool = AtomicBool::new(true);
static WATCHER_SRC_TITLE: AtomicBool = AtomicBool::new(true);

#[derive(Debug, Clone, Copy, PartialEq)]
enum WatcherState {
    Idle,
    Active,
}

struct WatcherIdleDetector {
    state: WatcherState,
    active_start: std::time::Instant,
    last_event: std::time::Instant,
}

impl WatcherIdleDetector {
    fn new() -> Self {
        let now = std::time::Instant::now();
        Self {
            state: WatcherState::Idle,
            active_start: now,
            last_event: now,
        }
    }

    /// Record a UI change event. Returns true if this is the first activity.
    fn on_event(&mut self) -> bool {
        let first = self.state == WatcherState::Idle;
        if first {
            self.state = WatcherState::Active;
            self.active_start = std::time::Instant::now();
        }
        self.last_event = std::time::Instant::now();
        first
    }

    /// Check if idle timeout has elapsed since last event.
    /// Returns true if we should fire a completion notification.
    fn check_idle(&mut self) -> bool {
        if self.state != WatcherState::Active {
            return false;
        }
        let elapsed_since_event = self.last_event.elapsed().as_millis() as u64;
        if elapsed_since_event >= WATCHER_IDLE_TIMEOUT_MS {
            let active_duration = self.active_start.elapsed().as_millis() as u64;
            self.state = WatcherState::Idle;
            return active_duration >= WATCHER_MIN_ACTIVITY_MS;
        }
        false
    }

    fn reset(&mut self) {
        self.state = WatcherState::Idle;
    }
}

/// Fire all enabled notification channels for an AI completion.
fn notify_ai_complete(app: AiApp) {
    if WATCHER_SOUND.load(Ordering::SeqCst) {
        play_sound("tone", 0.8);
    }
    if WATCHER_DESKTOP.load(Ordering::SeqCst) {
        show_notification(&format!("{} is done", app.label()));
    }
    // AppKit is main-thread-only and this runs on the watcher thread, so the
    // status-item flash and dock bounce are dispatched to the main run loop.
    if WATCHER_FLASH.load(Ordering::SeqCst) {
        run_on_main(sel!(statusFlashOn));
    }
    if WATCHER_BOUNCE.load(Ordering::SeqCst) {
        run_on_main(sel!(bounceDock));
    }
}

/// Invoke a zero-argument HALpMenuHandler selector on the main thread.
fn run_on_main(selector: Sel) {
    unsafe {
        if MENU_HANDLER.is_null() {
            return;
        }
        let _: () = msg_send![
            MENU_HANDLER as id,
            performSelectorOnMainThread: selector
            withObject: nil
            waitUntilDone: false
        ];
    }
}

/// Set the menu-bar icon text. Main thread only.
unsafe fn set_status_title(title: &str) {
    if STATUS_ITEM.is_null() {
        return;
    }
    let title_str = NSString::alloc(nil).init_str(title);
    let button: id = msg_send![STATUS_ITEM as id, button];
    let _: () = msg_send![button, setTitle: title_str];
    let _: () = msg_send![title_str, release]; // setTitle keeps its own retain
}

/// Flash 🟢 for 5 seconds, then restore whatever the recording state calls for.
extern "C" fn status_flash_on(_this: &Object, _cmd: Sel) {
    unsafe {
        set_status_title("🟢");
        if !MENU_HANDLER.is_null() {
            let _: () = msg_send![
                MENU_HANDLER as id,
                performSelector: sel!(statusFlashOff)
                withObject: nil
                afterDelay: 5.0_f64
            ];
        }
    }
}

extern "C" fn status_flash_off(_this: &Object, _cmd: Sel) {
    unsafe {
        set_status_title(status_icon(RECORDING.load(Ordering::SeqCst)));
    }
}

extern "C" fn bounce_dock(_this: &Object, _cmd: Sel) {
    unsafe {
        let _: () = msg_send![NSApp(), requestUserAttention: 0_i64]; // NSInformationalRequest
    }
}

/// Path to the macOS Notification Center SQLite store.
fn notif_db_path() -> Option<std::path::PathBuf> {
    home_dir().map(|h| {
        std::path::Path::new(&h)
            .join("Library/Group Containers/group.com.apple.usernoted/db2/db")
    })
}

/// Whether HALp can read the Notification Center DB — i.e. Full Disk Access is
/// granted (required for the notification detector).
fn has_full_disk_access() -> bool {
    use std::io::Read;
    notif_db_path()
        .and_then(|p| std::fs::File::open(p).ok())
        .map(|mut f| f.read(&mut [0u8; 1]).is_ok())
        .unwrap_or(false)
}

/// PID of a running AI app (None if not running). Generalizes the old
/// `is_claude_running` to any watched app and also yields the pid (for the
/// network detector).
fn ai_app_pid(app: AiApp) -> Option<i32> {
    unsafe {
        let _pool = NSAutoreleasePool::new(nil);
        let workspace: id = msg_send![class!(NSWorkspace), sharedWorkspace];
        let apps: id = msg_send![workspace, runningApplications];
        let count: usize = msg_send![apps, count];
        let target = app.bundle_id();
        for i in 0..count {
            let a: id = msg_send![apps, objectAtIndex: i];
            let bundle_id: id = msg_send![a, bundleIdentifier];
            if bundle_id == nil {
                continue;
            }
            let c_str: *const std::os::raw::c_char = msg_send![bundle_id, UTF8String];
            if c_str.is_null() {
                continue;
            }
            let bid = std::ffi::CStr::from_ptr(c_str).to_string_lossy();
            if bid == target {
                let pid: i32 = msg_send![a, processIdentifier];
                return Some(pid);
            }
        }
        None
    }
}

fn is_ai_app_running(app: AiApp) -> bool {
    ai_app_pid(app).is_some()
}

/// Run a command with a hard timeout, returning its stdout on success.
///
/// `Command::output()` blocks forever if the child hangs (e.g. `osascript`
/// driving an unresponsive System Events — which the watcher invokes every
/// tick), silently freezing detection. Read stdout on a helper thread so a full
/// pipe can't deadlock, and kill the child if it overruns the deadline.
fn run_with_timeout(mut cmd: std::process::Command, timeout: Duration) -> Option<String> {
    use std::io::Read;
    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        let _ = tx.send(s);
    });
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = rx.recv().unwrap_or_default();
                return if status.success() { Some(out) } else { None };
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return None,
        }
    }
}

/// Front-window title of an AI app via osascript (no extra permissions).
fn get_ai_title(app: AiApp) -> Option<String> {
    let script = format!(
        r#"tell application "System Events"
    set appList to every process whose bundle identifier is "{}"
    if (count of appList) > 0 then
        tell (first item of appList)
            if (count of windows) > 0 then
                return name of front window
            end if
        end tell
    end if
    return ""
end tell"#,
        app.bundle_id()
    );
    let mut cmd = std::process::Command::new("osascript");
    cmd.arg("-e").arg(&script);
    let title = run_with_timeout(cmd, Duration::from_secs(3))?.trim().to_string();
    if title.is_empty() { None } else { Some(title) }
}

// ── Completion-detector ensemble ────────────────────────────────────────────

/// A detected "AI finished responding" signal from one detector.
struct DoneSignal {
    app: AiApp,
    source: &'static str,
}

/// A source of AI-completion signals, polled once per second by the watcher.
trait CompletionDetector {
    /// Whether this detector's source toggle is on.
    fn source_enabled(&self) -> bool;
    /// Clear baseline state so the next poll re-primes (called while disabled).
    fn reset(&mut self);
    /// Completions observed since the last poll.
    fn poll(&mut self) -> Vec<DoneSignal>;
}

const AI_BUNDLE_SQL_LIST: &str = "('com.anthropic.claudefordesktop','com.openai.chat')";

/// Parse `identifier|integer` lines into (AiApp, value) pairs, dropping
/// malformed lines and unknown bundle ids. Shared by the record/badge queries.
fn parse_id_int_rows(output: &str) -> Vec<(AiApp, i64)> {
    output
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(2, '|');
            let id = parts.next()?.trim();
            let val = parts.next()?.trim().parse::<i64>().ok()?;
            AiApp::from_bundle_id(id).map(|app| (app, val))
        })
        .collect()
}

/// A dock-badge change signals a (background) completion when it rises to a
/// non-zero value.
fn badge_is_completion(prev: i64, current: i64) -> bool {
    current > prev && current > 0
}

/// Consecutive sampling ticks an app must stream before a drop to idle counts
/// as a completed response — long enough to rule out brief background bursts.
const NET_MIN_STREAM_TICKS: u32 = 3;

/// A completion is a transition to idle after a *sustained* stream (avoids
/// false positives from background telemetry/sync blips).
fn network_completion(streak: u32, now_streaming: bool) -> bool {
    !now_streaming && streak >= NET_MIN_STREAM_TICKS
}

/// Whether a per-app notification cooldown is still active at `now`.
fn in_cooldown(until: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    matches!(until, Some(t) if now < t)
}

/// Primary detector: observe new rows the AI apps write to the macOS
/// Notification Center store (a delivered notification = a finished response),
/// plus dock-badge increments. Reads only metadata (app id, rec id, badge) —
/// never the notification body. Needs Full Disk Access; degrades to no-op.
struct NotificationDbDetector {
    last_rec_id: Option<i64>,
    badges: std::collections::HashMap<AiApp, i64>,
    fda_logged: bool,
}

impl NotificationDbDetector {
    fn new() -> Self {
        Self {
            last_rec_id: None,
            badges: std::collections::HashMap::new(),
            fda_logged: false,
        }
    }

    fn query(&self, sql: &str) -> Option<String> {
        let db = notif_db_path()?;
        let mut cmd = std::process::Command::new("sqlite3");
        cmd.arg("-readonly").arg(&db).arg(sql);
        run_with_timeout(cmd, Duration::from_secs(3))
    }
}

impl CompletionDetector for NotificationDbDetector {
    fn source_enabled(&self) -> bool {
        WATCHER_SRC_NOTIFDB.load(Ordering::SeqCst)
    }

    fn reset(&mut self) {
        self.last_rec_id = None;
        self.badges.clear();
    }

    fn poll(&mut self) -> Vec<DoneSignal> {
        let mut signals = Vec::new();

        // New delivered notifications (records).
        match self.last_rec_id {
            None => {
                // Prime: remember the current max rec id, emit nothing.
                match self.query(&format!(
                    "SELECT COALESCE(MAX(r.rec_id),0) FROM record r JOIN app a ON r.app_id=a.app_id WHERE a.identifier IN {};",
                    AI_BUNDLE_SQL_LIST
                )) {
                    Some(o) => self.last_rec_id = Some(o.trim().parse().unwrap_or(0)),
                    None => {
                        if !self.fda_logged {
                            log_error("AI Watcher: notification DB unreadable (grant Full Disk Access) — notif-db detector idle");
                            self.fda_logged = true;
                        }
                        return signals;
                    }
                }
            }
            Some(last) => {
                if let Some(o) = self.query(&format!(
                    "SELECT a.identifier, r.rec_id FROM record r JOIN app a ON r.app_id=a.app_id WHERE a.identifier IN {} AND r.rec_id > {} ORDER BY r.rec_id;",
                    AI_BUNDLE_SQL_LIST, last
                )) {
                    for (app, rec) in parse_id_int_rows(&o) {
                        signals.push(DoneSignal { app, source: "notif" });
                        self.last_rec_id = Some(self.last_rec_id.unwrap_or(last).max(rec));
                    }
                }
            }
        }

        // Dock-badge increments (0 -> N): a background-completion signal.
        if let Some(o) = self.query(&format!(
            "SELECT identifier, COALESCE(badge,0) FROM app WHERE identifier IN {};",
            AI_BUNDLE_SQL_LIST
        )) {
            for (app, badge) in parse_id_int_rows(&o) {
                if let Some(prev) = self.badges.insert(app, badge) {
                    if badge_is_completion(prev, badge) {
                        signals.push(DoneSignal { app, source: "badge" });
                    }
                }
            }
        }

        signals
    }
}

struct TitleBellState {
    last_title: Option<String>,
    idle: WatcherIdleDetector,
}

/// Fallback detector: the original window-title + 🔔 bell + idle heuristic,
/// generalized to every watched app.
struct TitleBellDetector {
    apps: std::collections::HashMap<AiApp, TitleBellState>,
}

impl TitleBellDetector {
    fn new() -> Self {
        Self { apps: std::collections::HashMap::new() }
    }
}

impl CompletionDetector for TitleBellDetector {
    fn source_enabled(&self) -> bool {
        WATCHER_SRC_TITLE.load(Ordering::SeqCst)
    }

    fn reset(&mut self) {
        self.apps.clear();
    }

    fn poll(&mut self) -> Vec<DoneSignal> {
        let mut signals = Vec::new();
        for app in AiApp::ALL {
            if !is_ai_app_running(app) {
                self.apps.remove(&app);
                continue;
            }
            let st = self.apps.entry(app).or_insert_with(|| TitleBellState {
                last_title: None,
                idle: WatcherIdleDetector::new(),
            });

            let current = get_ai_title(app);
            if current != st.last_title {
                if st.last_title.is_none() {
                    // Prime without firing for a pre-existing completion.
                    st.last_title = current;
                    continue;
                }
                st.idle.on_event();
                if let Some(ref t) = current {
                    if title_indicates_done(t) {
                        signals.push(DoneSignal { app, source: "title-bell" });
                        st.idle.reset();
                        st.last_title = current;
                        continue;
                    }
                }
                st.last_title = current;
            }
            // The "title went idle" heuristic was too noisy (false completions
            // from ordinary title churn); only the explicit 🔔 bell fires now.
            let _ = st.idle.check_idle();
        }
        signals
    }
}

/// Bytes/sec above which an app is considered actively streaming a response.
const NET_STREAM_THRESHOLD: u64 = 8192;

/// Parse one `nettop -J bytes_in` data row (`name.pid,bytes_in,`) into
/// (process_name, bytes_in). Returns None for header / blank / unparseable
/// lines. The streaming monitor calls this per line; bytes_in is cumulative
/// since nettop started, so the delta between two refreshes is a one-second rate.
fn parse_nettop_row(line: &str) -> Option<(String, u64)> {
    let line = line.trim_end();
    if line.is_empty() || line.starts_with(',') {
        return None;
    }
    let mut fields = line.split(',');
    let name_pid = fields.next().unwrap_or("");
    let b = fields.next().unwrap_or("").trim().parse::<u64>().ok()?;
    // Strip the ".pid" suffix to recover the process name.
    let name = match name_pid.rfind('.') {
        Some(dot) if name_pid[dot + 1..].chars().all(|c| c.is_ascii_digit()) => &name_pid[..dot],
        _ => name_pid,
    };
    Some((name.to_string(), b))
}

/// Total bytes for all of an app's processes (case-sensitive name prefix, so
/// the lowercase `claude` CLI is not counted as Claude Desktop).
fn app_bytes(sample: &[(String, u64)], app: AiApp) -> u64 {
    sample
        .iter()
        .filter(|(name, _)| name.starts_with(app.label()))
        .map(|(_, b)| *b)
        .sum()
}

/// Latest one-second byte rate per app, published by the background nettop
/// monitor and read by the network detector — so the detector never spawns a
/// (one-second-blocking) nettop itself. 0 when the monitor is off or idle.
static NET_RATE_CLAUDE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static NET_RATE_CHATGPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn net_rate_slot(app: AiApp) -> &'static std::sync::atomic::AtomicU64 {
    match app {
        AiApp::Claude => &NET_RATE_CLAUDE,
        AiApp::ChatGpt => &NET_RATE_CHATGPT,
    }
}

/// Background monitor: one long-lived `nettop -L 0` stream (CSV, one refresh per
/// second) feeds the per-app byte rates above. This replaces spawning a
/// one-second-blocking `nettop` on every watcher tick. nettop only runs while
/// the network source is enabled; on any failure the rates fall back to 0, so
/// the detector simply sees "idle" and never false-fires.
fn start_network_monitor() {
    thread::spawn(|| {
        let enabled = || {
            WATCHER_ENABLED.load(Ordering::SeqCst) && WATCHER_SRC_NETWORK.load(Ordering::SeqCst)
        };
        loop {
            if !enabled() {
                net_rate_slot(AiApp::Claude).store(0, Ordering::SeqCst);
                net_rate_slot(AiApp::ChatGpt).store(0, Ordering::SeqCst);
                thread::sleep(Duration::from_secs(2));
                continue;
            }
            let spawned = std::process::Command::new("nettop")
                .args(["-P", "-x", "-L", "0", "-s", "1", "-J", "bytes_in"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn();
            let mut child = match spawned {
                Ok(c) => c,
                Err(_) => {
                    thread::sleep(Duration::from_secs(5));
                    continue;
                }
            };
            if let Some(stdout) = child.stdout.take() {
                use std::io::BufRead;
                let mut prev: Option<Vec<(String, u64)>> = None;
                let mut current: Vec<(String, u64)> = Vec::new();
                for line in std::io::BufReader::new(stdout).lines() {
                    if !enabled() {
                        break; // source turned off — stop streaming
                    }
                    let Ok(line) = line else { break };
                    if line.trim_end().starts_with(',') {
                        // Header marks a refresh boundary: publish the completed
                        // refresh's rate (vs the prior one) and roll it forward.
                        if !current.is_empty() {
                            if let Some(ref p) = prev {
                                for app in AiApp::ALL {
                                    let rate = app_bytes(&current, app)
                                        .saturating_sub(app_bytes(p, app));
                                    net_rate_slot(app).store(rate, Ordering::SeqCst);
                                }
                            }
                            prev = Some(std::mem::take(&mut current));
                        }
                        continue;
                    }
                    if let Some(row) = parse_nettop_row(&line) {
                        current.push(row);
                    }
                }
            }
            let _ = child.kill();
            let _ = child.wait();
            net_rate_slot(AiApp::Claude).store(0, Ordering::SeqCst);
            net_rate_slot(AiApp::ChatGpt).store(0, Ordering::SeqCst);
            thread::sleep(Duration::from_secs(1));
        }
    });
}

/// Detector: an app streaming bytes from its API and then going idle marks the
/// end of a response. Content-blind (byte counts only); needs no permission.
/// Byte rates come from the background monitor, so polling never blocks.
struct NetworkIdleDetector {
    streak: std::collections::HashMap<AiApp, u32>,
}

impl NetworkIdleDetector {
    fn new() -> Self {
        Self { streak: std::collections::HashMap::new() }
    }
}

impl CompletionDetector for NetworkIdleDetector {
    fn source_enabled(&self) -> bool {
        WATCHER_SRC_NETWORK.load(Ordering::SeqCst)
    }

    fn reset(&mut self) {
        self.streak.clear();
    }

    fn poll(&mut self) -> Vec<DoneSignal> {
        // Byte rates come from the background nettop monitor, so this poll is
        // non-blocking — no per-tick subprocess.
        let mut signals = Vec::new();
        for app in AiApp::ALL {
            if !is_ai_app_running(app) {
                self.streak.remove(&app);
                continue;
            }
            let now_streaming = net_rate_slot(app).load(Ordering::SeqCst) >= NET_STREAM_THRESHOLD;
            let streak = self.streak.entry(app).or_insert(0);
            if network_completion(*streak, now_streaming) {
                signals.push(DoneSignal { app, source: "network-idle" });
            }
            *streak = next_streak(*streak, now_streaming);
        }
        signals
    }
}

// ── Accessibility (Send/Stop button) detector ───────────────────────────────

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFArrayGetCount(array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(array: *const c_void, idx: isize) -> *const c_void;
    static kCFBooleanTrue: *const c_void;
}

/// The frontmost app mapped to an AiApp (None if it isn't one).
fn frontmost_ai_app() -> Option<AiApp> {
    unsafe {
        let _pool = NSAutoreleasePool::new(nil);
        let workspace: id = msg_send![class!(NSWorkspace), sharedWorkspace];
        let front: id = msg_send![workspace, frontmostApplication];
        if front == nil {
            return None;
        }
        let bundle_id: id = msg_send![front, bundleIdentifier];
        if bundle_id == nil {
            return None;
        }
        let c_str: *const std::os::raw::c_char = msg_send![bundle_id, UTF8String];
        if c_str.is_null() {
            return None;
        }
        let bid = std::ffi::CStr::from_ptr(c_str).to_string_lossy();
        AiApp::from_bundle_id(&bid)
    }
}

/// Copy an AX attribute value (+1 reference; caller releases).
fn ax_copy_attr(elem: *const c_void, attr: &str) -> Option<*const c_void> {
    let a = cfstr(attr);
    let mut val: *const c_void = std::ptr::null();
    let err = unsafe { AXUIElementCopyAttributeValue(elem, a, &mut val) };
    unsafe { core_foundation::base::CFRelease(a) };
    if err == 0 && !val.is_null() { Some(val) } else { None }
}

/// Read a string-valued AX attribute.
fn ax_string(elem: *const c_void, attr: &str) -> Option<String> {
    let val = ax_copy_attr(elem, attr)?;
    use core_foundation::base::TCFType;
    let s = unsafe {
        core_foundation::string::CFString::wrap_under_create_rule(
            val as core_foundation::string::CFStringRef,
        )
        .to_string()
    };
    Some(s)
}

/// Children of an AX element (each +1; caller releases).
fn ax_children(elem: *const c_void) -> Vec<*const c_void> {
    let mut out = Vec::new();
    if let Some(val) = ax_copy_attr(elem, "AXChildren") {
        unsafe {
            let count = CFArrayGetCount(val);
            for i in 0..count {
                let child = CFArrayGetValueAtIndex(val, i);
                if !child.is_null() {
                    core_foundation::base::CFRetain(child);
                    out.push(child);
                }
            }
            core_foundation::base::CFRelease(val);
        }
    }
    out
}

/// Depth- and budget-limited search for a "stop" button — present while the
/// app is streaming a response, absent (back to "send") when it's done.
/// Per-node child cap: a long list (sidebar, transcript) would otherwise consume
/// the whole walk budget before reaching the composer's Send/Stop button.
const AX_MAX_CHILDREN: usize = 30;

/// Collect labels of all AXButtons in an element's subtree (depth/budget
/// limited so a large Electron tree stays cheap to walk at 1 Hz).
fn ax_collect_buttons(
    elem: *const c_void,
    depth: u32,
    budget: &mut u32,
    deadline: std::time::Instant,
    out: &mut Vec<String>,
) {
    if depth == 0 || *budget == 0 || std::time::Instant::now() >= deadline {
        return;
    }
    *budget -= 1;
    let role = ax_string(elem, "AXRole").unwrap_or_default();
    let label = ax_string(elem, "AXTitle")
        .or_else(|| ax_string(elem, "AXDescription"))
        .or_else(|| ax_string(elem, "AXHelp"))
        .or_else(|| ax_string(elem, "AXValue"))
        .unwrap_or_default();
    if let Some(formatted) = ax_format_label(&role, &label) {
        out.push(formatted);
    }
    for (i, child) in ax_children(elem).into_iter().enumerate() {
        if i < AX_MAX_CHILDREN {
            ax_collect_buttons(child, depth - 1, budget, deadline, out);
        }
        unsafe { core_foundation::base::CFRelease(child) };
    }
}

/// Button labels in an app's UI. A breadth-capped, time/node-bounded full walk:
/// the cap keeps a huge Electron tree (big sidebar, long transcript) from
/// stalling us before we reach the composer's Send/Stop button.
fn ax_button_labels(pid: i32) -> Vec<String> {
    let app = unsafe { AXUIElementCreateApplication(pid) };
    if app.is_null() {
        return Vec::new();
    }
    unsafe { AXUIElementSetMessagingTimeout(app, 0.3) };
    // Electron/Chromium apps (e.g. Claude) only expose their web-content AX tree
    // when an assistive client asks. Set these so the buttons appear at all.
    unsafe {
        let a1 = cfstr("AXManualAccessibility");
        AXUIElementSetAttributeValue(app, a1, kCFBooleanTrue);
        core_foundation::base::CFRelease(a1);
        let a2 = cfstr("AXEnhancedUserInterface");
        AXUIElementSetAttributeValue(app, a2, kCFBooleanTrue);
        core_foundation::base::CFRelease(a2);
    }
    let mut out = Vec::new();
    let mut budget: u32 = 1000;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(600);
    ax_collect_buttons(app, 18, &mut budget, deadline, &mut out);
    unsafe { core_foundation::base::CFRelease(app) };
    out
}

/// Format an AX element's role+label (`Button:Send`) for matching/display, or
/// None if the element is unlabeled.
fn ax_format_label(role: &str, label: &str) -> Option<String> {
    let label = label.trim();
    if label.is_empty() {
        return None;
    }
    let r = role.strip_prefix("AX").unwrap_or(role);
    let l: String = label.chars().take(40).collect();
    Some(format!("{}:{}", r, l))
}

/// Whether a button label marks the "generating" stop control. Matches the
/// whole word only, so "Desktop" / "Get the desktop app" never counts as Stop.
fn label_indicates_stop(label: &str) -> bool {
    label
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| word.eq_ignore_ascii_case("stop"))
}

/// Next streaming-streak count for the network detector.
fn next_streak(streak: u32, now_streaming: bool) -> u32 {
    if now_streaming {
        streak.saturating_add(1)
    } else {
        0
    }
}

/// Whether the app currently shows a "stop" button (i.e. is generating).
fn ax_app_has_stop_button(pid: i32) -> bool {
    ax_button_labels(pid).iter().any(|l| label_indicates_stop(l))
}

/// Detector: watch the frontmost AI app's composer Send/Stop control; a
/// Stop->Send transition (generating -> idle) marks a finished response. This
/// covers the "watching it finish" case that notifications don't.
struct AxButtonDetector {
    generating: std::collections::HashMap<AiApp, bool>,
}

impl AxButtonDetector {
    fn new() -> Self {
        Self { generating: std::collections::HashMap::new() }
    }
}

impl CompletionDetector for AxButtonDetector {
    fn source_enabled(&self) -> bool {
        WATCHER_SRC_AX.load(Ordering::SeqCst) && has_accessibility_permission()
    }

    fn reset(&mut self) {
        self.generating.clear();
    }

    fn poll(&mut self) -> Vec<DoneSignal> {
        let mut signals = Vec::new();
        // Only the frontmost app's AX tree is reliably populated.
        let app = match frontmost_ai_app() {
            Some(a) => a,
            None => {
                self.generating.clear();
                return signals;
            }
        };
        let pid = match ai_app_pid(app) {
            Some(p) => p,
            None => return signals,
        };
        let now_generating = ax_button_labels(pid).iter().any(|l| label_indicates_stop(l));
        let was = self.generating.insert(app, now_generating).unwrap_or(false);
        if was && !now_generating {
            signals.push(DoneSignal { app, source: "ax-button" });
        }
        signals
    }
}

// ── Browser bridge detector ─────────────────────────────────────────────────

/// Map the marker the browser bridge writes to an AiApp.
fn browser_done_app(content: &str) -> Option<AiApp> {
    match content.trim() {
        "claude" => Some(AiApp::Claude),
        "chatgpt" => Some(AiApp::ChatGpt),
        _ => None,
    }
}

/// Detector: the browser extension's native host writes the app name to
/// `~/.config/haalp/.browser_done` when a web ChatGPT/Claude response finishes;
/// we watch that file's mtime. Covers browser usage; needs no permission.
struct BrowserBridgeDetector {
    last_mtime: Option<std::time::SystemTime>,
    primed: bool,
}

impl BrowserBridgeDetector {
    fn new() -> Self {
        Self { last_mtime: None, primed: false }
    }
}

impl CompletionDetector for BrowserBridgeDetector {
    fn source_enabled(&self) -> bool {
        WATCHER_SRC_BROWSER.load(Ordering::SeqCst)
    }

    fn reset(&mut self) {
        self.last_mtime = None;
        self.primed = false;
    }

    fn poll(&mut self) -> Vec<DoneSignal> {
        let mut signals = Vec::new();
        let path = match config_path(".browser_done") {
            Some(p) => p,
            None => return signals,
        };
        let mtime = match std::fs::metadata(&path).and_then(|m| m.modified()) {
            Ok(t) => t,
            Err(_) => return signals,
        };
        if !self.primed {
            self.primed = true;
            self.last_mtime = Some(mtime);
            return signals;
        }
        if self.last_mtime != Some(mtime) {
            self.last_mtime = Some(mtime);
            let app = std::fs::read_to_string(&path)
                .ok()
                .and_then(|c| browser_done_app(&c))
                .unwrap_or(AiApp::Claude);
            signals.push(DoneSignal { app, source: "browser" });
        }
        signals
    }
}

/// Start the AI Watcher background thread: poll the detector ensemble each
/// second, fuse signals, and fire per-app notifications (debounced by the
/// cooldown). Fires regardless of focus.
fn start_watcher_thread() {
    thread::spawn(|| {
        if has_full_disk_access() {
            log_error("AI Watcher: Full Disk Access granted — notification detector active");
        } else {
            log_error("AI Watcher: no Full Disk Access — notification detector idle (grant via AI Watcher menu or System Settings > Privacy > Full Disk Access)");
        }
        if has_accessibility_permission() {
            log_error("AI Watcher: Accessibility granted — Send/Stop detector active");
        } else {
            log_error("AI Watcher: no Accessibility — Send/Stop detector idle (grant in System Settings > Privacy & Security > Accessibility)");
        }
        // One long-lived nettop stream feeds the network detector's byte rates
        // (instead of a blocking nettop spawn every tick).
        start_network_monitor();
        let mut detectors: Vec<Box<dyn CompletionDetector>> = vec![
            Box::new(NotificationDbDetector::new()),
            Box::new(NetworkIdleDetector::new()),
            Box::new(AxButtonDetector::new()),
            Box::new(BrowserBridgeDetector::new()),
            Box::new(TitleBellDetector::new()),
        ];
        let mut cooldown: std::collections::HashMap<AiApp, std::time::Instant> =
            std::collections::HashMap::new();

        loop {
            thread::sleep(Duration::from_millis(1000));
            let watcher_on = WATCHER_ENABLED.load(Ordering::SeqCst);
            let now = std::time::Instant::now();

            for det in detectors.iter_mut() {
                if !watcher_on || !det.source_enabled() {
                    det.reset();
                    continue;
                }
                for sig in det.poll() {
                    if !sig.app.enabled() {
                        continue;
                    }
                    if in_cooldown(cooldown.get(&sig.app).copied(), now) {
                        continue;
                    }
                    log_error(&format!(
                        "AI Watcher: {} finished (via {})",
                        sig.app.label(),
                        sig.source
                    ));
                    notify_ai_complete(sig.app);
                    cooldown.insert(sig.app, now + Duration::from_millis(WATCHER_COOLDOWN_MS));
                }
            }
        }
    });
}

// ============================================================================
// Whisper model loading
// ============================================================================

/// URL of the Whisper model HALp downloads on first run (~1.5 GB).
const MODEL_URL: &str =
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo.bin";

/// Where the model file belongs, whether or not it exists yet.
fn model_target_path() -> Option<std::path::PathBuf> {
    home_dir()
        .map(|h| std::path::Path::new(&h).join(".config/haalp/models/ggml-large-v3-turbo.bin"))
}

fn get_model_path() -> Option<std::path::PathBuf> {
    let path = model_target_path()?;
    if path.exists() {
        Some(path)
    } else {
        log_error(&format!(
            "Whisper model not found at {} ($HOME env was {})",
            path.display(),
            if env::var_os("HOME").is_some() { "set" } else { "UNSET" }
        ));
        None
    }
}

fn load_whisper_model(path: &std::path::Path) -> Result<WhisperContext, String> {
    let mut params = WhisperContextParameters::default();
    params.use_gpu(true);
    params.flash_attn(true);
    WhisperContext::new_with_params(
        path.to_str().ok_or("Invalid model path")?,
        params,
    ).map_err(|e| format!("Failed to load whisper model: {}", e))
}

// ============================================================================
// First-run model download
// ============================================================================

/// Shared state between the download worker thread and the UI pump loop.
struct DlProgress {
    downloaded: u64,
    total: u64, // 0 = unknown (server didn't report Content-Length)
    done: bool,
    error: Option<String>,
}

fn human_size(bytes: u64) -> String {
    let mb = bytes as f64 / 1_048_576.0;
    if mb >= 1024.0 {
        format!("{:.2} GB", mb / 1024.0)
    } else {
        format!("{:.0} MB", mb)
    }
}

/// Best-effort total size via an HTTP HEAD (follows redirects). Returns 0 if the
/// server doesn't report it — the UI then shows an indeterminate bar.
fn fetch_content_length() -> u64 {
    let Ok(output) = std::process::Command::new("curl")
        .args(["-sIL", "--retry", "2", MODEL_URL])
        .output()
    else {
        return 0;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut last = 0u64;
    for line in text.lines() {
        let line = line.trim().to_ascii_lowercase();
        if let Some(rest) = line.strip_prefix("content-length:") {
            if let Ok(n) = rest.trim().parse::<u64>() {
                last = n; // after redirects, the final hop's value wins
            }
        }
    }
    last
}

/// Download the model with `curl` into a `.part` file, then atomically rename it
/// into place. Progress is reported by polling the partial file's size. Runs on a
/// worker thread; `download_model_with_ui` reads `prog` to drive the bar.
fn download_worker(dest: std::path::PathBuf, prog: Arc<Mutex<DlProgress>>) {
    let result = (|| -> Result<(), String> {
        let part = dest.with_extension("part");
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Could not create the model folder: {e}"))?;
        }
        let _ = std::fs::remove_file(&part); // discard any stale partial

        let total = fetch_content_length();
        prog.lock().unwrap().total = total;

        let mut child = std::process::Command::new("curl")
            .args(["-L", "--fail", "--retry", "3", "--retry-delay", "2", "-s", "-S", "-o"])
            .arg(&part)
            .arg(MODEL_URL)
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("Could not start curl: {e}"))?;

        loop {
            match child.try_wait().map_err(|e| format!("Download error: {e}"))? {
                Some(status) => {
                    if !status.success() {
                        let mut err = String::new();
                        if let Some(mut s) = child.stderr.take() {
                            let _ = s.read_to_string(&mut err);
                        }
                        let _ = std::fs::remove_file(&part);
                        return Err(if err.trim().is_empty() {
                            format!("Download failed (curl exit {:?}).", status.code())
                        } else {
                            format!("Download failed: {}", err.trim())
                        });
                    }
                    break;
                }
                None => {
                    if let Ok(md) = std::fs::metadata(&part) {
                        prog.lock().unwrap().downloaded = md.len();
                    }
                    thread::sleep(Duration::from_millis(200));
                }
            }
        }

        let size = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        if total > 0 && size != total {
            let _ = std::fs::remove_file(&part);
            return Err(format!(
                "Incomplete download ({} of {}). Check your connection and relaunch HALp.",
                human_size(size),
                human_size(total)
            ));
        }
        prog.lock().unwrap().downloaded = size;
        std::fs::rename(&part, &dest)
            .map_err(|e| format!("Could not save the model file: {e}"))?;
        Ok(())
    })();

    let mut p = prog.lock().unwrap();
    match result {
        Ok(()) => p.done = true,
        Err(e) => p.error = Some(e),
    }
}

/// Show a small progress window and download the model on first run. The app's
/// main run loop hasn't started yet, so we drive a manual event pump here while a
/// worker thread does the transfer. Returns when it finishes or fails.
unsafe fn download_model_with_ui(dest: &std::path::Path) -> Result<(), String> {
    use cocoa::foundation::{NSPoint, NSRect, NSSize};

    let _pool = NSAutoreleasePool::new(nil);
    let app = NSApp();
    app.setActivationPolicy_(NSApplicationActivationPolicyAccessory);

    let width = 460.0_f64;
    let height = 172.0_f64;
    let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, height));
    // NSWindowStyleMaskTitled only (1) — no close/minimize, so it can't be dismissed.
    let window: id = msg_send![class!(NSWindow), alloc];
    let window: id =
        msg_send![window, initWithContentRect:frame styleMask:1_u64 backing:2_u64 defer:0_i8];
    let _: () = msg_send![window, setTitle: NSString::alloc(nil).init_str("HALp")];
    let _: () = msg_send![window, center];
    let _: () = msg_send![window, setLevel: 0_i64];
    let content: id = msg_send![window, contentView];

    let title = make_centered_label("Setting up HALp", 0.0, height - 48.0, width, 24.0, 16.0, true);
    let _: () = msg_send![content, addSubview: title];

    let status = make_centered_label(
        "Downloading the speech model.\nThis one-time download is about 1.5 GB.",
        20.0,
        height - 96.0,
        width - 40.0,
        36.0,
        12.0,
        false,
    );
    let status_cell: id = msg_send![status, cell];
    let _: () = msg_send![status_cell, setWraps: true];
    let secondary: id = msg_send![class!(NSColor), secondaryLabelColor];
    let _: () = msg_send![status, setTextColor: secondary];
    let _: () = msg_send![content, addSubview: status];

    let bar_frame = NSRect::new(NSPoint::new(30.0, 48.0), NSSize::new(width - 60.0, 18.0));
    let bar: id = msg_send![class!(NSProgressIndicator), alloc];
    let bar: id = msg_send![bar, initWithFrame: bar_frame];
    let _: () = msg_send![bar, setStyle: 0_u64]; // NSProgressIndicatorStyleBar
    let _: () = msg_send![bar, setIndeterminate: true];
    let _: () = msg_send![bar, startAnimation: nil];
    let _: () = msg_send![content, addSubview: bar];

    let pct = make_centered_label("Starting\u{2026}", 0.0, 16.0, width, 20.0, 12.0, false);
    let _: () = msg_send![pct, setTextColor: secondary];
    let _: () = msg_send![content, addSubview: pct];

    let _: () = msg_send![window, makeKeyAndOrderFront: nil];
    let _: () = msg_send![app, activateIgnoringOtherApps: true];

    let prog = Arc::new(Mutex::new(DlProgress {
        downloaded: 0,
        total: 0,
        done: false,
        error: None,
    }));
    let worker = {
        let prog = Arc::clone(&prog);
        let dest = dest.to_path_buf();
        thread::spawn(move || download_worker(dest, prog))
    };

    let mode = NSString::alloc(nil).init_str("kCFRunLoopDefaultMode");
    let result;
    let mut determinate = false;
    loop {
        let inner = NSAutoreleasePool::new(nil);

        let until: id = msg_send![class!(NSDate), dateWithTimeIntervalSinceNow: 0.08_f64];
        let event: id =
            msg_send![app, nextEventMatchingMask: u64::MAX untilDate: until inMode: mode dequeue: true];
        if event != nil {
            let _: () = msg_send![app, sendEvent: event];
        }

        let (downloaded, total, done, error) = {
            let p = prog.lock().unwrap();
            (p.downloaded, p.total, p.done, p.error.clone())
        };

        if total > 0 {
            if !determinate {
                let _: () = msg_send![bar, setIndeterminate: false];
                let _: () = msg_send![bar, setMinValue: 0.0_f64];
                let _: () = msg_send![bar, setMaxValue: 1.0_f64];
                determinate = true;
            }
            let frac = (downloaded as f64 / total as f64).clamp(0.0, 1.0);
            let _: () = msg_send![bar, setDoubleValue: frac];
            let text = format!(
                "{} of {} ({:.0}%)",
                human_size(downloaded),
                human_size(total),
                frac * 100.0
            );
            let _: () = msg_send![pct, setStringValue: NSString::alloc(nil).init_str(&text)];
        } else if downloaded > 0 {
            let text = format!("{} downloaded\u{2026}", human_size(downloaded));
            let _: () = msg_send![pct, setStringValue: NSString::alloc(nil).init_str(&text)];
        }

        let _: () = msg_send![window, displayIfNeeded];

        if done {
            result = Ok(());
        } else if let Some(e) = error {
            result = Err(e);
        } else {
            let _: () = msg_send![inner, drain];
            continue;
        }
        let _: () = msg_send![inner, drain];
        break;
    }

    let _ = worker.join();
    let _: () = msg_send![window, orderOut: nil];
    let _: () = msg_send![window, close];
    result
}

// ============================================================================
// Local transcription
// ============================================================================

fn transcribe_local(
    ctx: &WhisperContext,
    audio: &[f32],
    sample_rate: u32,
    keywords: &[String],
) -> Option<String> {
    let enhanced = enhance_audio(audio, sample_rate);
    let samples = if sample_rate != WHISPER_SAMPLE_RATE {
        resample(&enhanced, sample_rate, WHISPER_SAMPLE_RATE)
    } else {
        enhanced
    };

    if samples.is_empty() {
        return None;
    }

    let mut state = ctx.create_state().map_err(|e| {
        log_error(&format!("Whisper state creation failed: {}", e));
    }).ok()?;

    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    let lang = whisper_language(LANGUAGE_MODE.load(Ordering::SeqCst));
    params.set_language(lang);
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_single_segment(true);
    params.set_no_context(true);
    params.set_n_threads(8);

    let prompt = build_initial_prompt(keywords);
    if !prompt.is_empty() {
        params.set_initial_prompt(&prompt);
    }

    state.full(params, &samples).map_err(|e| {
        log_error(&format!("Whisper inference failed: {}", e));
    }).ok()?;

    let num_segments = state.full_n_segments().map_err(|e| {
        log_error(&format!("Whisper segment count failed: {}", e));
    }).ok()?;

    let mut transcript = String::new();
    for i in 0..num_segments {
        if let Ok(text) = state.full_get_segment_text(i) {
            transcript.push_str(&text);
        }
    }

    let text = transcript.trim().to_string();
    if text.is_empty() { return None; }

    Some(text)
}

/// Simple linear resampling
fn resample(samples: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if from_rate == to_rate || samples.is_empty() {
        return samples.to_vec();
    }
    let ratio = from_rate as f64 / to_rate as f64;
    let out_len = (samples.len() as f64 / ratio) as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src_idx = i as f64 * ratio;
        let idx = src_idx as usize;
        let frac = src_idx - idx as f64;
        let s = if idx + 1 < samples.len() {
            samples[idx] as f64 * (1.0 - frac) + samples[idx + 1] as f64 * frac
        } else {
            samples[idx.min(samples.len() - 1)] as f64
        };
        out.push(s as f32);
    }
    out
}

fn enhance_audio(samples: &[f32], sample_rate: u32) -> Vec<f32> {
    if samples.is_empty() {
        return Vec::new();
    }
    let mean: f32 = samples.iter().sum::<f32>() / samples.len() as f32;
    let dc_removed: Vec<f32> = samples.iter().map(|&s| s - mean).collect();
    let fc = 80.0_f32;
    let a = (-2.0 * std::f32::consts::PI * fc / sample_rate as f32).exp();
    let mut filtered = Vec::with_capacity(dc_removed.len());
    let mut prev_x = 0.0_f32;
    let mut prev_y = 0.0_f32;
    for &x in &dc_removed {
        let y = a * (prev_y + x - prev_x);
        filtered.push(y);
        prev_x = x;
        prev_y = y;
    }
    // Fold from 0 so quiet signals are actually amplified (folding from 1.0 pinned
    // the peak at >= 1 and made the gain branch unreachable). Guard against a
    // flat signal so the gain stays finite.
    let peak = filtered.iter().map(|&s| s.abs()).fold(0.0_f32, f32::max).max(1e-6);
    let target = 0.707_f32;
    let raw_gain = target / peak;
    let gain = raw_gain.min(4.0);
    if gain > 1.05 {
        filtered.iter().map(|&s| (s * gain).clamp(-1.0, 1.0)).collect()
    } else {
        filtered.iter().map(|&s| s.clamp(-1.0, 1.0)).collect()
    }
}

// ============================================================================
// Recording overlay (visible in full-screen mode)
// ============================================================================

#[link(name = "AVFoundation", kind = "framework")]
extern "C" {}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXUIElementCreateSystemWide() -> *const c_void;
    fn AXUIElementCreateApplication(pid: i32) -> *const c_void;
    fn AXUIElementSetMessagingTimeout(element: *const c_void, timeout: f32) -> i32;
    fn AXUIElementSetAttributeValue(
        element: *const c_void,
        attribute: *const c_void,
        value: *const c_void,
    ) -> i32;
    fn AXUIElementCopyAttributeValue(
        element: *const c_void,
        attribute: *const c_void,
        value: *mut *const c_void,
    ) -> i32;
    fn AXValueGetValue(value: *const c_void, value_type: u32, value_ptr: *mut c_void) -> bool;
}

const AX_VALUE_TYPE_CGPOINT: u32 = 1;
const AX_VALUE_TYPE_CGSIZE: u32 = 2;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct CGSize {
    width: f64,
    height: f64,
}

fn cfstr(s: &str) -> *const c_void {
    use core_foundation::base::TCFType;
    let cf = core_foundation::string::CFString::new(s);
    let ptr = cf.as_concrete_TypeRef() as *const c_void;
    unsafe { core_foundation::base::CFRetain(ptr) };
    ptr
}

fn get_focused_element_frame() -> Option<(f64, f64, f64, f64)> {
    unsafe {
        let system = AXUIElementCreateSystemWide();
        if system.is_null() {
            return None;
        }
        // This runs inside the event-tap callback; an unresponsive focused app
        // must not stall it (macOS disables a tap whose callback overruns).
        AXUIElementSetMessagingTimeout(system, 0.25);

        let attr = cfstr("AXFocusedUIElement");
        let mut focused: *const c_void = std::ptr::null();
        let err = AXUIElementCopyAttributeValue(system, attr, &mut focused);
        core_foundation::base::CFRelease(attr);
        core_foundation::base::CFRelease(system);
        if err != 0 || focused.is_null() {
            return None;
        }

        // Get position
        let pos_attr = cfstr("AXPosition");
        let mut pos_value: *const c_void = std::ptr::null();
        let err = AXUIElementCopyAttributeValue(focused, pos_attr, &mut pos_value);
        core_foundation::base::CFRelease(pos_attr);
        if err != 0 || pos_value.is_null() {
            core_foundation::base::CFRelease(focused);
            return None;
        }

        let mut point = CGPoint { x: 0.0, y: 0.0 };
        if !AXValueGetValue(pos_value, AX_VALUE_TYPE_CGPOINT, &mut point as *mut _ as *mut c_void) {
            core_foundation::base::CFRelease(pos_value);
            core_foundation::base::CFRelease(focused);
            return None;
        }
        core_foundation::base::CFRelease(pos_value);

        // Get size
        let size_attr = cfstr("AXSize");
        let mut size_value: *const c_void = std::ptr::null();
        let err = AXUIElementCopyAttributeValue(focused, size_attr, &mut size_value);
        core_foundation::base::CFRelease(size_attr);
        if err != 0 || size_value.is_null() {
            core_foundation::base::CFRelease(focused);
            return None;
        }

        let mut size = CGSize { width: 0.0, height: 0.0 };
        if !AXValueGetValue(size_value, AX_VALUE_TYPE_CGSIZE, &mut size as *mut _ as *mut c_void) {
            core_foundation::base::CFRelease(size_value);
            core_foundation::base::CFRelease(focused);
            return None;
        }
        core_foundation::base::CFRelease(size_value);
        core_foundation::base::CFRelease(focused);

        if size.width < 5.0 || size.height < 5.0 {
            return None;
        }

        Some((point.x, point.y, size.width, size.height))
    }
}

unsafe fn create_overlay_window() {
    // Register custom view class that draws an orange border
    let superclass = Class::get("NSView").unwrap();
    if Class::get("HALpOverlayView").is_none() {
        let mut decl = ClassDecl::new("HALpOverlayView", superclass).unwrap();
        extern "C" fn draw_rect(_this: &Object, _cmd: Sel, _rect: cocoa::foundation::NSRect) {
            unsafe {
                let _this_id: id = _this as *const _ as id;
                let bounds: cocoa::foundation::NSRect = msg_send![_this_id, bounds];
                let path: id = msg_send![class!(NSBezierPath), bezierPathWithRoundedRect:bounds xRadius:4.0_f64 yRadius:4.0_f64];
                // Translucent orange tint over the whole field — light enough that
                // the text being dictated stays legible underneath.
                let fill: id = msg_send![class!(NSColor), colorWithSRGBRed:1.0_f64 green:0.55_f64 blue:0.0_f64 alpha:0.18_f64];
                let _: () = msg_send![fill, setFill];
                let _: () = msg_send![path, fill];
                // Crisp orange border on top of the tint.
                let border: id = msg_send![class!(NSColor), colorWithSRGBRed:1.0_f64 green:0.55_f64 blue:0.0_f64 alpha:0.85_f64];
                let _: () = msg_send![border, setStroke];
                let _: () = msg_send![path, setLineWidth: 3.0_f64];
                let _: () = msg_send![path, stroke];
            }
        }
        decl.add_method(
            sel!(drawRect:),
            draw_rect as extern "C" fn(&Object, Sel, cocoa::foundation::NSRect),
        );
        decl.register();
    }

    let frame = cocoa::foundation::NSRect::new(
        cocoa::foundation::NSPoint::new(0.0, 0.0),
        cocoa::foundation::NSSize::new(100.0, 30.0),
    );

    // NSWindowStyleMaskBorderless = 0
    let window: id = msg_send![class!(NSWindow), alloc];
    let window: id = msg_send![window, initWithContentRect:frame styleMask:0_u64 backing:2_u64 defer:0_i8];
    let _: () = msg_send![window, setOpaque: false];
    let clear_color: id = msg_send![class!(NSColor), clearColor];
    let _: () = msg_send![window, setBackgroundColor: clear_color];
    // Level above Spotlight and screen saver (visible everywhere)
    // kCGAssistiveTechHighWindowLevel = 1500, but Spotlight is higher.
    // Use CGShieldingWindowLevel (2147483630) - 1 to be above everything.
    let _: () = msg_send![window, setLevel: 2147483629_i64];
    let _: () = msg_send![window, setIgnoresMouseEvents: true];
    // Appear on all spaces including full-screen
    // NSWindowCollectionBehaviorCanJoinAllSpaces | NSWindowCollectionBehaviorFullScreenAuxiliary
    let _: () = msg_send![window, setCollectionBehavior: (1_u64 | 256_u64)];
    let _: () = msg_send![window, setHasShadow: false];

    let view_class = Class::get("HALpOverlayView").unwrap();
    let view: id = msg_send![view_class, alloc];
    let view: id = msg_send![view, initWithFrame: frame];
    let _: () = msg_send![window, setContentView: view];
    let _: () = msg_send![window, retain];

    OVERLAY_WINDOW = window as *mut Object;
}

fn show_overlay(recording: bool) {
    unsafe {
        if OVERLAY_WINDOW.is_null() {
            return;
        }
        let window = OVERLAY_WINDOW as id;

        if recording {
            if HIGHLIGHT_MODE.load(Ordering::SeqCst) {
                // Try to highlight focused text field
                if let Some((x, y, w, h)) = get_focused_element_frame() {
                    // AX coordinates are global with a top-left origin on the
                    // *primary* display (screens[0]); NSWindow coordinates are
                    // global with a bottom-left origin on that same display. Flip
                    // with the primary screen's height, not mainScreen (the screen
                    // with the key window), or the overlay lands on the wrong spot
                    // when the focused app is on a secondary monitor.
                    let screens: id = msg_send![class!(NSScreen), screens];
                    let primary: id = msg_send![screens, firstObject];
                    let primary_frame: cocoa::foundation::NSRect = msg_send![primary, frame];
                    let ns_y = primary_frame.size.height - y - h;

                    let padding = 3.0;
                    let frame = cocoa::foundation::NSRect::new(
                        cocoa::foundation::NSPoint::new(x - padding, ns_y - padding),
                        cocoa::foundation::NSSize::new(w + padding * 2.0, h + padding * 2.0),
                    );
                    let _: () = msg_send![window, setFrame:frame display:true];
                    let _: () = msg_send![window, orderFrontRegardless];
                    return;
                }
            }
            // Fallback: small dot in top-right corner
            let screen: id = msg_send![class!(NSScreen), mainScreen];
            let screen_frame: cocoa::foundation::NSRect = msg_send![screen, frame];
            let dot_size = 20.0;
            let margin = 40.0;
            // Offset by the screen's origin so the dot stays on the main screen
            // when it is not the primary display.
            let frame = cocoa::foundation::NSRect::new(
                cocoa::foundation::NSPoint::new(
                    screen_frame.origin.x + screen_frame.size.width - dot_size - margin,
                    screen_frame.origin.y + screen_frame.size.height - dot_size - margin,
                ),
                cocoa::foundation::NSSize::new(dot_size, dot_size),
            );
            let _: () = msg_send![window, setFrame:frame display:true];
            let _: () = msg_send![window, orderFrontRegardless];
        } else {
            let _: () = msg_send![window, orderOut: nil];
        }
    }
}

// ============================================================================
// Onboarding wizard
// ============================================================================

unsafe fn make_label(text: &str, x: f64, y: f64, w: f64, h: f64, size: f64, bold: bool) -> id {
    let frame = cocoa::foundation::NSRect::new(
        cocoa::foundation::NSPoint::new(x, y),
        cocoa::foundation::NSSize::new(w, h),
    );
    let label: id = msg_send![class!(NSTextField), alloc];
    let label: id = msg_send![label, initWithFrame: frame];
    let _: () = msg_send![label, setStringValue: NSString::alloc(nil).init_str(text)];
    let _: () = msg_send![label, setBezeled: false];
    let _: () = msg_send![label, setDrawsBackground: false];
    let _: () = msg_send![label, setEditable: false];
    let _: () = msg_send![label, setSelectable: false];
    if bold {
        let font: id = msg_send![class!(NSFont), boldSystemFontOfSize: size];
        let _: () = msg_send![label, setFont: font];
    } else {
        let font: id = msg_send![class!(NSFont), systemFontOfSize: size];
        let _: () = msg_send![label, setFont: font];
    }
    let _: () = msg_send![label, setAlignment: 0_i64]; // NSTextAlignmentLeft
    label
}

unsafe fn make_centered_label(text: &str, x: f64, y: f64, w: f64, h: f64, size: f64, bold: bool) -> id {
    let label = make_label(text, x, y, w, h, size, bold);
    let _: () = msg_send![label, setAlignment: 1_i64]; // NSTextAlignmentCenter
    label
}

unsafe fn make_button(title: &str, x: f64, y: f64, w: f64, h: f64, action: Sel, target: id) -> id {
    let frame = cocoa::foundation::NSRect::new(
        cocoa::foundation::NSPoint::new(x, y),
        cocoa::foundation::NSSize::new(w, h),
    );
    let button: id = msg_send![class!(NSButton), alloc];
    let button: id = msg_send![button, initWithFrame: frame];
    let _: () = msg_send![button, setTitle: NSString::alloc(nil).init_str(title)];
    let _: () = msg_send![button, setBezelStyle: 1_i64]; // NSBezelStyleRounded
    let _: () = msg_send![button, setAction: action];
    let _: () = msg_send![button, setTarget: target];
    button
}

unsafe fn create_onboarding_page_welcome(width: f64, height: f64) -> id {
    let frame = cocoa::foundation::NSRect::new(
        cocoa::foundation::NSPoint::new(0.0, 0.0),
        cocoa::foundation::NSSize::new(width, height),
    );
    let view: id = msg_send![class!(NSView), alloc];
    let view: id = msg_send![view, initWithFrame: frame];

    let icon = make_centered_label("\u{1F399}\u{FE0F}", 0.0, height - 80.0, width, 50.0, 42.0, false);
    let _: () = msg_send![view, addSubview: icon];

    let title = make_centered_label("Welcome to HALp", 0.0, height - 130.0, width, 30.0, 22.0, true);
    let _: () = msg_send![view, addSubview: title];

    let body_text = "Hold Fn, speak, release.\n\nYour words are transcribed locally on your Mac and pasted into the active app.\n\nNo cloud. No API keys. No cost.";
    let body = make_centered_label(body_text, 40.0, 40.0, width - 80.0, height - 190.0, 14.0, false);
    let _: () = msg_send![body, setLineBreakMode: 0_i64]; // NSLineBreakByWordWrapping
    // Use NSTextField's cell for multi-line wrapping
    let cell: id = msg_send![body, cell];
    let _: () = msg_send![cell, setWraps: true];
    let _: () = msg_send![view, addSubview: body];

    view
}

unsafe fn create_onboarding_page_permissions(width: f64, height: f64, handler: id) -> id {
    let frame = cocoa::foundation::NSRect::new(
        cocoa::foundation::NSPoint::new(0.0, 0.0),
        cocoa::foundation::NSSize::new(width, height),
    );
    let view: id = msg_send![class!(NSView), alloc];
    let view: id = msg_send![view, initWithFrame: frame];

    let title = make_centered_label("System Settings & Permissions", 0.0, height - 60.0, width, 30.0, 20.0, true);
    let _: () = msg_send![view, addSubview: title];

    let permissions = [
        ("Input Monitoring", "Detect only when you hold the Fn key", sel!(openInputMonitoring:)),
        ("Microphone", "Record your voice while Fn is held",         sel!(openMicrophone:)),
        ("Accessibility", "Paste transcribed text into your app",    sel!(openAccessibility:)),
    ];

    let granted_states = [
        has_input_monitoring_permission(),
        has_microphone_permission(),
        has_accessibility_permission(),
    ];

    let mut y = height - 110.0;
    for (i, (name, desc, action)) in permissions.iter().enumerate() {
        let perm_label = make_label(name, 30.0, y, width - 60.0, 20.0, 14.0, true);
        let _: () = msg_send![view, addSubview: perm_label];

        let desc_label = make_label(desc, 30.0, y - 22.0, width - 180.0, 18.0, 12.0, false);
        let secondary_color: id = msg_send![class!(NSColor), secondaryLabelColor];
        let _: () = msg_send![desc_label, setTextColor: secondary_color];
        let _: () = msg_send![view, addSubview: desc_label];

        // Always create both — toggle visibility so refresh works without rebuilding
        let btn = make_button("Grant Permission", width - 160.0, y - 18.0, 130.0, 28.0, *action, handler);
        let _: () = msg_send![btn, setHidden: granted_states[i]];
        let _: () = msg_send![view, addSubview: btn];
        PERM_GRANT_BTNS[i] = btn as *mut Object;

        let status = make_label("\u{2713} Granted", width - 160.0, y - 14.0, 130.0, 22.0, 13.0, true);
        let green: id = msg_send![class!(NSColor), systemGreenColor];
        let _: () = msg_send![status, setTextColor: green];
        let _: () = msg_send![status, setAlignment: 1_i64];
        let _: () = msg_send![status, setHidden: !granted_states[i]];
        let _: () = msg_send![view, addSubview: status];
        PERM_STATUS_LABELS[i] = status as *mut Object;

        y -= 75.0;
    }

    // Dictation
    let dictation_label = make_label("Dictation", 30.0, y, width - 60.0, 20.0, 14.0, true);
    let _: () = msg_send![view, addSubview: dictation_label];

    let note = make_label(
        "Disable macOS Dictation \u{2014} it captures the Fn key\nand prevents HALp from activating.",
        30.0, y - 40.0, width - 180.0, 36.0, 12.0, false,
    );
    let cell: id = msg_send![note, cell];
    let _: () = msg_send![cell, setWraps: true];
    let secondary_color: id = msg_send![class!(NSColor), secondaryLabelColor];
    let _: () = msg_send![note, setTextColor: secondary_color];
    let _: () = msg_send![view, addSubview: note];

    let dictation_btn = make_button("Disable Dictation", width - 160.0, y - 36.0, 130.0, 28.0, sel!(openDictation:), handler);
    let _: () = msg_send![view, addSubview: dictation_btn];

    // "Relaunch to Activate" button — shown when all permissions are granted but
    // the event tap wasn't registered (Input Monitoring was missing at launch).
    let all_granted = granted_states.iter().all(|&g| g);
    let needs_relaunch = all_granted && !EVENT_TAP_REGISTERED.load(Ordering::SeqCst);
    let relaunch_btn = make_button(
        "Relaunch to Activate",
        width / 2.0 - 90.0, 14.0, 180.0, 28.0,
        sel!(relaunchApp:), handler,
    );
    let _: () = msg_send![relaunch_btn, setHidden: !needs_relaunch];
    let _: () = msg_send![view, addSubview: relaunch_btn];
    RELAUNCH_BTN = relaunch_btn as *mut Object;

    view
}

unsafe fn refresh_permission_ui() {
    let granted = [
        has_input_monitoring_permission(),
        has_microphone_permission(),
        has_accessibility_permission(),
    ];
    for (i, &g) in granted.iter().enumerate() {
        if !PERM_GRANT_BTNS[i].is_null() {
            let _: () = msg_send![PERM_GRANT_BTNS[i] as id, setHidden: g];
        }
        if !PERM_STATUS_LABELS[i].is_null() {
            let _: () = msg_send![PERM_STATUS_LABELS[i] as id, setHidden: !g];
        }
    }
    let all_granted = granted.iter().all(|&g| g);
    let needs_relaunch = all_granted && !EVENT_TAP_REGISTERED.load(Ordering::SeqCst);
    if !RELAUNCH_BTN.is_null() {
        let _: () = msg_send![RELAUNCH_BTN as id, setHidden: !needs_relaunch];
    }
}

extern "C" fn poll_permissions(_this: &Object, _cmd: Sel) {
    if !POLLING_PERMISSIONS.load(Ordering::SeqCst) {
        return;
    }
    unsafe {
        refresh_permission_ui();
        if POLLING_PERMISSIONS.load(Ordering::SeqCst) && !MENU_HANDLER.is_null() {
            let _: () = msg_send![
                MENU_HANDLER as id,
                performSelector: sel!(pollPermissions)
                withObject: nil
                afterDelay: 1.5_f64
            ];
        }
    }
}

extern "C" fn relaunch_app(_this: &Object, _cmd: Sel, _sender: id) {
    // Relaunch whatever is actually running (bundle or bare binary) rather than
    // a fixed /Applications path, which simply quit the app when installed elsewhere.
    let (script, target) = match app_bundle_path() {
        Some(bundle) => ("sleep 0.5 && open -n \"$0\"", bundle),
        None => match std::env::current_exe() {
            Ok(exe) => ("sleep 0.5 && \"$0\" &", exe),
            Err(_) => return,
        },
    };
    let _ = std::process::Command::new("sh")
        .arg("-c")
        .arg(script)
        .arg(target)
        .spawn();
    std::process::exit(0);
}

unsafe fn create_onboarding_page_tips(width: f64, height: f64) -> id {
    let frame = cocoa::foundation::NSRect::new(
        cocoa::foundation::NSPoint::new(0.0, 0.0),
        cocoa::foundation::NSSize::new(width, height),
    );
    let view: id = msg_send![class!(NSView), alloc];
    let view: id = msg_send![view, initWithFrame: frame];

    let title = make_centered_label("Tips & Features", 0.0, height - 60.0, width, 30.0, 20.0, true);
    let _: () = msg_send![view, addSubview: title];

    let tips = [
        "\u{2022} Hold Shift during recording to prevent auto-submit",
        "\u{2022} Toggle auto-return, bilingual mode, and text field\n   highlight from the menu bar",
        "\u{2022} Add custom keywords for better accuracy with\n   names and jargon (Edit Keywords\u{2026} in the menu)",
    ];

    let mut y = height - 120.0;
    for tip in &tips {
        let label = make_label(tip, 40.0, y, width - 80.0, 44.0, 13.0, false);
        let cell: id = msg_send![label, cell];
        let _: () = msg_send![cell, setWraps: true];
        let _: () = msg_send![view, addSubview: label];
        y -= 60.0;
    }

    view
}

unsafe fn create_onboarding_page_ready(width: f64, height: f64) -> id {
    let frame = cocoa::foundation::NSRect::new(
        cocoa::foundation::NSPoint::new(0.0, 0.0),
        cocoa::foundation::NSSize::new(width, height),
    );
    let view: id = msg_send![class!(NSView), alloc];
    let view: id = msg_send![view, initWithFrame: frame];

    let icon = make_centered_label("\u{1F7E0}", 0.0, height - 90.0, width, 50.0, 48.0, false);
    let _: () = msg_send![view, addSubview: icon];

    let title = make_centered_label("You're all set!", 0.0, height - 130.0, width, 30.0, 22.0, true);
    let _: () = msg_send![view, addSubview: title];

    let body = make_centered_label(
        "Look for the \u{1F7E0} in your menu bar.\nHold Fn and start talking!",
        40.0, 60.0, width - 80.0, 60.0, 14.0, false,
    );
    let cell: id = msg_send![body, cell];
    let _: () = msg_send![cell, setWraps: true];
    let _: () = msg_send![view, addSubview: body];

    view
}

unsafe fn show_onboarding_step(step: u8) {
    ONBOARDING_STEP = step;

    if step == 1 {
        // Refresh current permission state and start the 1.5s poll loop.
        refresh_permission_ui();
        if !POLLING_PERMISSIONS.load(Ordering::SeqCst) && !MENU_HANDLER.is_null() {
            POLLING_PERMISSIONS.store(true, Ordering::SeqCst);
            let _: () = msg_send![
                MENU_HANDLER as id,
                performSelector: sel!(pollPermissions)
                withObject: nil
                afterDelay: 1.5_f64
            ];
        }
    } else {
        // Stop the poll loop when leaving the permissions page.
        POLLING_PERMISSIONS.store(false, Ordering::SeqCst);
    }

    for (i, view_ptr) in ONBOARDING_VIEWS.iter().enumerate() {
        if !view_ptr.is_null() {
            let hidden = i as u8 != step;
            let _: () = msg_send![*view_ptr as id, setHidden: hidden];
        }
    }

    if !STEP_LABEL.is_null() {
        let text = format!("{} of 4", step + 1);
        let _: () = msg_send![STEP_LABEL as id, setStringValue: NSString::alloc(nil).init_str(&text)];
    }

    if !NEXT_BUTTON.is_null() {
        let title = if step == 3 { "Get Started" } else { "Next" };
        let _: () = msg_send![NEXT_BUTTON as id, setTitle: NSString::alloc(nil).init_str(title)];
    }

    if !BACK_BUTTON.is_null() {
        let _: () = msg_send![BACK_BUTTON as id, setHidden: step == 0];
    }
}

extern "C" fn onboarding_back(_this: &Object, _cmd: Sel, _sender: id) {
    unsafe {
        if let Some(step) = prev_onboarding_step(ONBOARDING_STEP) {
            show_onboarding_step(step);
        }
    }
}

extern "C" fn onboarding_next(_this: &Object, _cmd: Sel, _sender: id) {
    unsafe {
        if let Some(step) = next_onboarding_step(ONBOARDING_STEP) {
            show_onboarding_step(step);
        } else {
            POLLING_PERMISSIONS.store(false, Ordering::SeqCst);
            // Close wizard
            if !ONBOARDING_WINDOW.is_null() {
                let _: () = msg_send![ONBOARDING_WINDOW as id, orderOut: nil];
            }
            // Revert to menu bar app (no Dock icon)
            let app = NSApp();
            app.setActivationPolicy_(NSApplicationActivationPolicyAccessory);
        }
    }
}

extern "C" fn open_input_monitoring(_this: &Object, _cmd: Sel, _sender: id) {
    // CGRequestListenEventAccess() shows a native dialog that opens System
    // Settings > Input Monitoring focused on this app — no manual navigation.
    unsafe {
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGRequestListenEventAccess() -> bool;
        }
        CGRequestListenEventAccess();
    }
}

extern "C" fn open_microphone(_this: &Object, _cmd: Sel, _sender: id) {
    // Show the standard system microphone permission dialog in-app.
    request_microphone_access();
}

extern "C" fn open_accessibility(_this: &Object, _cmd: Sel, _sender: id) {
    // Try AXIsProcessTrustedWithOptions first (shows native prompt).
    // Fall back to opening System Settings directly if it doesn't work.
    unsafe {
        #[link(name = "ApplicationServices", kind = "framework")]
        extern "C" {
            fn AXIsProcessTrustedWithOptions(options: id) -> bool;
        }
        let key = NSString::alloc(nil).init_str("AXTrustedCheckOptionPrompt");
        let value: id = msg_send![class!(NSNumber), numberWithBool: 1_i8];
        let dict: id = msg_send![class!(NSDictionary),
            dictionaryWithObject: value
            forKey: key];
        let trusted = AXIsProcessTrustedWithOptions(dict);
        if !trusted {
            // Directly open System Settings > Accessibility as fallback
            open_system_settings("Accessibility");
        }
    }
}

extern "C" fn open_full_disk_access(_this: &Object, _cmd: Sel, _sender: id) {
    open_system_settings("AllFiles");
}

extern "C" fn open_dictation(_this: &Object, _cmd: Sel, _sender: id) {
    let _ = std::process::Command::new("open")
        .arg("x-apple.systempreferences:com.apple.preference.keyboard")
        .spawn();
}

extern "C" fn show_help_action(_this: &Object, _cmd: Sel, _sender: id) {
    show_onboarding();
}

fn show_onboarding() {
    unsafe {
        if ONBOARDING_WINDOW.is_null() {
            return;
        }
        // First launch: start at welcome. Returning visits (permissions revoked
        // after upgrade, etc.): skip straight to the permissions page.
        let start = if FIRST_LAUNCH_SESSION.load(Ordering::SeqCst) { 0 } else { 1 };
        show_onboarding_step(start);
        let app = NSApp();
        app.setActivationPolicy_(cocoa::appkit::NSApplicationActivationPolicyRegular);
        let _: () = msg_send![app, activateIgnoringOtherApps: true];
        let _: () = msg_send![ONBOARDING_WINDOW as id, makeKeyAndOrderFront: nil];
        let _: () = msg_send![ONBOARDING_WINDOW as id, center];
    }
}

unsafe fn create_onboarding_window() {
    let width = 480.0_f64;
    let height = 480.0_f64;

    // Use the shared menu handler (HALpMenuHandler) which has all the
    // onboarding methods registered. MENU_HANDLER must be set before this
    // is called (create_status_item must run first).
    let handler = MENU_HANDLER as id;
    if handler.is_null() {
        log_error("MENU_HANDLER is null — create_status_item must be called first");
        return;
    }

    let frame = cocoa::foundation::NSRect::new(
        cocoa::foundation::NSPoint::new(0.0, 0.0),
        cocoa::foundation::NSSize::new(width, height),
    );

    // NSWindowStyleMaskTitled | NSWindowStyleMaskMiniaturizable (no close button)
    let style_mask: u64 = 1 | 4;
    let window: id = msg_send![class!(NSWindow), alloc];
    let window: id = msg_send![window, initWithContentRect:frame styleMask:style_mask backing:2_u64 defer:0_i8];
    let _: () = msg_send![window, setTitle: NSString::alloc(nil).init_str("HALp")];
    let _: () = msg_send![window, center];
    // Normal level so permission dialogs can appear above it
    let _: () = msg_send![window, setLevel: 0_i64]; // NSNormalWindowLevel
    let _: () = msg_send![window, retain];

    let content: id = msg_send![window, contentView];

    // Content area (above the bottom bar)
    let content_height = height - 50.0;

    // Create pages
    let page0 = create_onboarding_page_welcome(width, content_height);
    let page1 = create_onboarding_page_permissions(width, content_height, handler);
    let page2 = create_onboarding_page_tips(width, content_height);
    let page3 = create_onboarding_page_ready(width, content_height);

    // Position pages above the bottom bar
    let page_frame = cocoa::foundation::NSRect::new(
        cocoa::foundation::NSPoint::new(0.0, 50.0),
        cocoa::foundation::NSSize::new(width, content_height),
    );
    let _: () = msg_send![page0, setFrame: page_frame];
    let _: () = msg_send![page1, setFrame: page_frame];
    let _: () = msg_send![page2, setFrame: page_frame];
    let _: () = msg_send![page3, setFrame: page_frame];

    let _: () = msg_send![content, addSubview: page0];
    let _: () = msg_send![content, addSubview: page1];
    let _: () = msg_send![content, addSubview: page2];
    let _: () = msg_send![content, addSubview: page3];

    ONBOARDING_VIEWS = [
        page0 as *mut Object,
        page1 as *mut Object,
        page2 as *mut Object,
        page3 as *mut Object,
    ];

    // Step label (bottom-left)
    let step_label = make_label("1 of 4", 20.0, 15.0, 60.0, 20.0, 12.0, false);
    let secondary_color: id = msg_send![class!(NSColor), secondaryLabelColor];
    let _: () = msg_send![step_label, setTextColor: secondary_color];
    let _: () = msg_send![content, addSubview: step_label];
    STEP_LABEL = step_label as *mut Object;

    // Back button (bottom-center-right)
    let back_btn = make_button("Back", width - 210.0, 10.0, 90.0, 30.0, sel!(onboardingBack:), handler);
    let _: () = msg_send![content, addSubview: back_btn];
    BACK_BUTTON = back_btn as *mut Object;

    // Next button (bottom-right)
    let next_btn = make_button("Next", width - 110.0, 10.0, 90.0, 30.0, sel!(onboardingNext:), handler);
    let _: () = msg_send![next_btn, setKeyEquivalent: NSString::alloc(nil).init_str("\r")]; // Enter key
    let _: () = msg_send![content, addSubview: next_btn];
    NEXT_BUTTON = next_btn as *mut Object;

    ONBOARDING_WINDOW = window as *mut Object;

    // Start on page 0, hide others
    show_onboarding_step(0);
}

// ============================================================================
// Recording lifecycle
// ============================================================================

fn get_microphone_auth_status() -> i64 {
    // Returns AVAuthorizationStatus: 0=notDetermined, 1=restricted, 2=denied, 3=authorized
    // Uses Class::get to avoid panic if AVFoundation isn't loaded
    unsafe {
        if let Some(cls) = Class::get("AVCaptureDevice") {
            let media_type = NSString::alloc(nil).init_str("soun");
            msg_send![cls, authorizationStatusForMediaType: media_type]
        } else {
            // AVCaptureDevice not available — assume authorized and let cpal handle it
            3
        }
    }
}

fn request_microphone_access() {
    // Request mic permission from within our own process using AVCaptureDevice.
    // Must use a valid ObjC block — passing nil causes macOS to silently deny.
    unsafe {
        if let Some(cls) = Class::get("AVCaptureDevice") {
            let media_type = NSString::alloc(nil).init_str("soun");
            let cb = block::ConcreteBlock::new(|_granted: i8| {
                // i8 matches ObjC BOOL on both arm64 and x86_64
            });
            let cb = cb.copy();
            let _: () = msg_send![cls, requestAccessForMediaType: media_type
                completionHandler: &*cb];
        }
    }
}

fn has_microphone_permission() -> bool {
    get_microphone_auth_status() == 3
}

fn any_permission_missing() -> bool {
    !has_input_monitoring_permission() || !has_microphone_permission() || !has_accessibility_permission()
}

fn init_audio_stream(state: &Arc<AppState>) -> Option<Stream> {
    // Check microphone permission before accessing audio hardware.
    // CoreAudio can kill the process if mic permission is not granted.
    match mic_gate(get_microphone_auth_status()) {
        MicGate::Request => {
            // Not determined — request access, which triggers the system dialog
            request_microphone_access();
            log_error("Microphone permission not yet determined — requesting access");
            return None;
        }
        MicGate::Denied => {
            // Restricted or denied
            log_error("Microphone permission denied — open System Settings to grant access");
            return None;
        }
        MicGate::Proceed => {}
    }

    // Wrap in catch_unwind as a safety net against CoreAudio crashes
    let state_clone = Arc::clone(state);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let host = cpal::default_host();
        let device = match host.default_input_device() {
            Some(d) => d,
            None => return None,
        };
        let supported_config = match device.default_input_config() {
            Ok(c) => c,
            Err(_) => return None,
        };
        let actual_sample_rate = supported_config.sample_rate().0;
        state_clone.sample_rate.store(actual_sample_rate, Ordering::SeqCst);

        let config = cpal::StreamConfig {
            channels: 1,
            sample_rate: supported_config.sample_rate(),
            buffer_size: cpal::BufferSize::Default,
        };

        let buffer = Arc::clone(&state_clone.audio_buffer);

        device
            .build_input_stream(
                &config,
                move |data: &[f32], _: &cpal::InputCallbackInfo| {
                    let mut buf = buffer.lock().unwrap();
                    buf.extend_from_slice(data);
                },
                |err| {
                    log_error(&format!("Audio error: {}", err));
                },
                None,
            )
            .ok()
    }));

    match result {
        Ok(stream) => stream,
        Err(_) => {
            log_error("Audio stream init panicked — microphone permission may be missing");
            None
        }
    }
}

enum RecorderCmd {
    Start,
    Stop,
}

static RECORDER_TX: OnceLock<std::sync::mpsc::Sender<RecorderCmd>> = OnceLock::new();

/// Own the cpal stream on a dedicated thread. Opening an input device and
/// building a stream can take hundreds of milliseconds; doing that inside the
/// event-tap callback risked macOS disabling the tap for overrunning.
fn start_recorder_thread(state: Arc<AppState>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = RECORDER_TX.set(tx);
    thread::spawn(move || {
        let mut stream: Option<Stream> = None;
        for cmd in rx {
            match cmd {
                RecorderCmd::Start => {
                    state.audio_buffer.lock().unwrap().clear();
                    // Always create a fresh audio stream. This ensures we get a
                    // working stream even if microphone permission was granted
                    // after the previous stream was created (which would capture
                    // silence).
                    drop(stream.take());
                    stream = init_audio_stream(&state);
                    if let Some(ref s) = stream {
                        let _ = s.play();
                    }
                }
                RecorderCmd::Stop => {
                    if let Some(ref s) = stream {
                        let _ = s.pause();
                    }
                    let audio: Vec<f32> = state.audio_buffer.lock().unwrap().clone();
                    if audio.is_empty() {
                        continue;
                    }
                    let sample_rate = state.sample_rate.load(Ordering::SeqCst);
                    let whisper_ctx = Arc::clone(&state.whisper_ctx);
                    thread::spawn(move || transcribe_and_paste(&whisper_ctx, &audio, sample_rate));
                }
            }
        }
    });
}

fn transcribe_and_paste(ctx: &WhisperContext, audio: &[f32], sample_rate: u32) {
    // Re-read keywords and corrections every recording so edits made via
    // "Edit Keywords…" or the corrections file apply without a relaunch.
    let keywords = load_keywords();
    let corrections = load_corrections();
    // Empty transcription (silence, too short, or unclear speech) is a normal
    // no-op, not an error — silently ignore it.
    let Some(text) = transcribe_local(ctx, audio, sample_rate, &keywords) else { return };
    let text = apply_corrections(&text, &corrections);
    if text.trim().is_empty() {
        return;
    }
    if let Ok(mut clipboard) = Clipboard::new() {
        if clipboard.set_text(&text).is_ok() {
            thread::sleep(Duration::from_millis(100));
            paste_and_maybe_return();
        }
    }
}

fn start_recording() {
    SHIFT_BRAKE.store(false, Ordering::SeqCst);
    if let Some(tx) = RECORDER_TX.get() {
        let _ = tx.send(RecorderCmd::Start);
    }
    update_status_icon(true);
}

fn stop_recording() {
    if let Some(tx) = RECORDER_TX.get() {
        let _ = tx.send(RecorderCmd::Stop);
    }
    update_status_icon(false);
}

// ============================================================================
// UI, permissions, event tap
// ============================================================================

fn has_input_monitoring_permission() -> bool {
    unsafe {
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGPreflightListenEventAccess() -> bool;
        }
        CGPreflightListenEventAccess()
    }
}

fn has_accessibility_permission() -> bool {
    unsafe {
        #[link(name = "ApplicationServices", kind = "framework")]
        extern "C" {
            fn AXIsProcessTrusted() -> bool;
        }
        AXIsProcessTrusted()
    }
}

fn check_input_monitoring_permission() -> bool {
    unsafe {
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGPreflightListenEventAccess() -> bool;
            fn CGRequestListenEventAccess() -> bool;
        }
        if CGPreflightListenEventAccess() {
            return true;
        }
        if CGRequestListenEventAccess() {
            return true;
        }
        show_alert(
            "Input Monitoring Required",
            "HALp needs Input Monitoring permission to detect the Fn key.\n\n\
             Please grant access in System Settings \u{2192} Privacy & Security \u{2192} Input Monitoring, then relaunch HALp.",
        );
        false
    }
}

fn show_alert(title: &str, message: &str) {
    // Record every alert in error.log before showing it, so it can be reviewed
    // even if the dialog is dismissed before it's read.
    log_error(&format!("ALERT — {}: {}", title, message));
    unsafe {
        let _pool = NSAutoreleasePool::new(nil);
        let alert: id = msg_send![class!(NSAlert), new];
        let title_str = NSString::alloc(nil).init_str(title);
        let msg_str = NSString::alloc(nil).init_str(message);
        let _: () = msg_send![alert, setMessageText: title_str];
        let _: () = msg_send![alert, setInformativeText: msg_str];
        let _: () = msg_send![alert, runModal];
    }
}

extern "C" fn toggle_auto_return(_this: &Object, _cmd: Sel, _sender: id) {
    let new_val = !AUTO_RETURN.load(Ordering::SeqCst);
    AUTO_RETURN.store(new_val, Ordering::SeqCst);
    unsafe {
        if !AUTO_RETURN_ITEM.is_null() {
            let state: i64 = if new_val { 1 } else { 0 };
            let _: () = msg_send![AUTO_RETURN_ITEM as id, setState: state];
        }
    }
    if let Some(path) = config_path("auto_return") {
        if new_val {
            let _ = std::fs::write(&path, "1");
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}

extern "C" fn toggle_bilingual(_this: &Object, _cmd: Sel, _sender: id) {
    let current = LANGUAGE_MODE.load(Ordering::SeqCst);
    let new_val = next_language_mode(current);
    LANGUAGE_MODE.store(new_val, Ordering::SeqCst);
    unsafe {
        if !LANGUAGE_ITEM.is_null() {
            let state: i64 = if new_val == 2 { 1 } else { 0 };
            let _: () = msg_send![LANGUAGE_ITEM as id, setState: state];
        }
    }
    if let Some(path) = config_path("language") {
        if new_val == 2 {
            let _ = std::fs::write(&path, "2");
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}

extern "C" fn toggle_highlight(_this: &Object, _cmd: Sel, _sender: id) {
    let new_val = !HIGHLIGHT_MODE.load(Ordering::SeqCst);
    HIGHLIGHT_MODE.store(new_val, Ordering::SeqCst);
    unsafe {
        if !HIGHLIGHT_ITEM.is_null() {
            let state: i64 = if new_val { 1 } else { 0 };
            let _: () = msg_send![HIGHLIGHT_ITEM as id, setState: state];
        }
    }
    if let Some(path) = config_path("highlight") {
        if new_val {
            let _ = std::fs::remove_file(&path); // default is on, so remove to reset
        } else {
            let _ = std::fs::write(&path, "0");
        }
    }
}

extern "C" fn edit_keywords(_this: &Object, _cmd: Sel, _sender: id) {
    if let Some(home) = home_dir() {
        let path = std::path::Path::new(&home)
            .join(".config")
            .join("haalp")
            .join("keywords");
        if !path.exists() {
            let _ = std::fs::create_dir_all(path.parent().unwrap());
            let _ = std::fs::write(&path, "# Custom keywords (one per line)\n# Improves transcription accuracy for these terms\nAnthropic\nClaude\n");
        }
        let _ = std::process::Command::new("open").arg("-t").arg(&path).spawn();
    }
}

fn write_watcher_config(name: &str, enabled: bool) {
    if let Some(home) = home_dir() {
        let path = std::path::Path::new(&home).join(".config").join("haalp").join(name);
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        if enabled {
            let _ = std::fs::write(&path, "1");
        } else {
            let _ = std::fs::write(&path, "0");
        }
    }
}

macro_rules! watcher_toggle {
    ($fn_name:ident, $flag:ident, $item:ident, $config:expr) => {
        extern "C" fn $fn_name(_this: &Object, _cmd: Sel, _sender: id) {
            let new_val = !$flag.load(Ordering::SeqCst);
            $flag.store(new_val, Ordering::SeqCst);
            unsafe {
                if !$item.is_null() {
                    let state: i64 = if new_val { 1 } else { 0 };
                    let _: () = msg_send![$item as id, setState: state];
                }
            }
            write_watcher_config($config, new_val);
        }
    };
}

watcher_toggle!(toggle_watcher_enabled, WATCHER_ENABLED, WATCHER_ENABLED_ITEM, "watcher");
watcher_toggle!(toggle_watcher_sound, WATCHER_SOUND, WATCHER_SOUND_ITEM, "watcher_sound");
watcher_toggle!(toggle_watcher_desktop, WATCHER_DESKTOP, WATCHER_DESKTOP_ITEM, "watcher_desktop");
watcher_toggle!(toggle_watcher_flash, WATCHER_FLASH, WATCHER_FLASH_ITEM, "watcher_flash");
watcher_toggle!(toggle_watcher_bounce, WATCHER_BOUNCE, WATCHER_BOUNCE_ITEM, "watcher_bounce");
watcher_toggle!(toggle_watcher_app_claude, WATCHER_APP_CLAUDE, WATCHER_APP_CLAUDE_ITEM, "watcher_app_claude");
watcher_toggle!(toggle_watcher_app_chatgpt, WATCHER_APP_CHATGPT, WATCHER_APP_CHATGPT_ITEM, "watcher_app_chatgpt");
watcher_toggle!(toggle_watcher_src_notifdb, WATCHER_SRC_NOTIFDB, WATCHER_SRC_NOTIFDB_ITEM, "watcher_src_notifdb");
watcher_toggle!(toggle_watcher_src_network, WATCHER_SRC_NETWORK, WATCHER_SRC_NETWORK_ITEM, "watcher_src_network");
watcher_toggle!(toggle_watcher_src_ax, WATCHER_SRC_AX, WATCHER_SRC_AX_ITEM, "watcher_src_ax");
watcher_toggle!(toggle_watcher_src_browser, WATCHER_SRC_BROWSER, WATCHER_SRC_BROWSER_ITEM, "watcher_src_browser");
watcher_toggle!(toggle_watcher_src_title, WATCHER_SRC_TITLE, WATCHER_SRC_TITLE_ITEM, "watcher_src_title");

extern "C" fn do_nothing(_this: &Object, _cmd: Sel, _sender: id) {}

fn register_menu_handler_class() {
    let superclass = Class::get("NSObject").unwrap();
    let mut decl = ClassDecl::new("HALpMenuHandler", superclass).unwrap();
    unsafe {
        decl.add_method(
            sel!(toggleAutoReturn:),
            toggle_auto_return as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(toggleBilingual:),
            toggle_bilingual as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(toggleHighlight:),
            toggle_highlight as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(editKeywords:),
            edit_keywords as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(showHelp:),
            show_help_action as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(onboardingBack:),
            onboarding_back as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(onboardingNext:),
            onboarding_next as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(openInputMonitoring:),
            open_input_monitoring as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(openMicrophone:),
            open_microphone as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(openAccessibility:),
            open_accessibility as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(openDictation:),
            open_dictation as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(pollPermissions),
            poll_permissions as extern "C" fn(&Object, Sel),
        );
        decl.add_method(
            sel!(relaunchApp:),
            relaunch_app as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(doNothing:),
            do_nothing as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(toggleWatcherEnabled:),
            toggle_watcher_enabled as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(toggleWatcherSound:),
            toggle_watcher_sound as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(toggleWatcherDesktop:),
            toggle_watcher_desktop as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(toggleWatcherFlash:),
            toggle_watcher_flash as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(toggleWatcherBounce:),
            toggle_watcher_bounce as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(toggleWatcherAppClaude:),
            toggle_watcher_app_claude as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(toggleWatcherAppChatgpt:),
            toggle_watcher_app_chatgpt as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(toggleWatcherSrcNotifdb:),
            toggle_watcher_src_notifdb as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(toggleWatcherSrcNetwork:),
            toggle_watcher_src_network as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(toggleWatcherSrcAx:),
            toggle_watcher_src_ax as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(toggleWatcherSrcBrowser:),
            toggle_watcher_src_browser as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(toggleWatcherSrcTitle:),
            toggle_watcher_src_title as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(openFullDiskAccess:),
            open_full_disk_access as extern "C" fn(&Object, Sel, id),
        );
        decl.add_method(
            sel!(statusFlashOn),
            status_flash_on as extern "C" fn(&Object, Sel),
        );
        decl.add_method(
            sel!(statusFlashOff),
            status_flash_off as extern "C" fn(&Object, Sel),
        );
        decl.add_method(
            sel!(bounceDock),
            bounce_dock as extern "C" fn(&Object, Sel),
        );
    }
    decl.register();
}

/// Helper: create an NSMenuItem with title, action, and target.
unsafe fn make_menu_item(title: &str, action: Sel, target: id) -> id {
    let empty_key = NSString::alloc(nil).init_str("");
    let ns_title = NSString::alloc(nil).init_str(title);
    let item: id = msg_send![class!(NSMenuItem), alloc];
    let item: id = msg_send![item, initWithTitle: ns_title action: action keyEquivalent: empty_key];
    let _: () = msg_send![item, setTarget: target];
    item
}

/// Helper: create a checkmark menu item bound to an AtomicBool.
unsafe fn make_toggle_item(title: &str, action: Sel, target: id, flag: &AtomicBool) -> id {
    let item = make_menu_item(title, action, target);
    if flag.load(Ordering::SeqCst) {
        let _: () = msg_send![item, setState: 1_i64];
    }
    item
}

unsafe fn create_status_item() {
    register_menu_handler_class();

    let status_bar: id = msg_send![class!(NSStatusBar), systemStatusBar];
    let status_item: id = msg_send![status_bar, statusItemWithLength: -1.0_f64];
    let _: () = msg_send![status_item, retain];
    STATUS_ITEM = status_item as *mut Object;
    let title = NSString::alloc(nil).init_str("🟠");
    let button: id = msg_send![status_item, button];
    let _: () = msg_send![button, setTitle: title];

    let handler_class = Class::get("HALpMenuHandler").unwrap();
    let handler: id = msg_send![handler_class, new];
    let _: () = msg_send![handler, retain];
    MENU_HANDLER = handler as *mut Object;

    let menu: id = NSMenu::new(nil);

    // ── Voice ▸ submenu ───────────────────────────────────────────────
    let voice_submenu: id = NSMenu::new(nil);
    let voice_submenu_title = NSString::alloc(nil).init_str("Voice");
    let _: () = msg_send![voice_submenu, setTitle: voice_submenu_title];

    let auto_return_item = make_toggle_item("Press Return after paste", sel!(toggleAutoReturn:), handler, &AUTO_RETURN);
    AUTO_RETURN_ITEM = auto_return_item as *mut Object;
    let _: () = msg_send![voice_submenu, addItem: auto_return_item];

    let language_item = make_toggle_item("Bilingual", sel!(toggleBilingual:), handler, &AtomicBool::new(LANGUAGE_MODE.load(Ordering::SeqCst) == 2));
    LANGUAGE_ITEM = language_item as *mut Object;
    let _: () = msg_send![voice_submenu, addItem: language_item];

    let highlight_item = make_toggle_item("Highlight text field", sel!(toggleHighlight:), handler, &HIGHLIGHT_MODE);
    HIGHLIGHT_ITEM = highlight_item as *mut Object;
    let _: () = msg_send![voice_submenu, addItem: highlight_item];

    let keywords_item = make_menu_item("Edit Keywords\u{2026}", sel!(editKeywords:), handler);
    let _: () = msg_send![voice_submenu, addItem: keywords_item];

    let voice_menu_item = make_menu_item("Voice", sel!(doNothing:), handler);
    let _: () = msg_send![voice_menu_item, setSubmenu: voice_submenu];
    let _: () = msg_send![menu, addItem: voice_menu_item];

    // ── AI Watcher ▸ submenu ──────────────────────────────────────────
    let watcher_submenu: id = NSMenu::new(nil);
    let watcher_submenu_title = NSString::alloc(nil).init_str("AI Watcher");
    let _: () = msg_send![watcher_submenu, setTitle: watcher_submenu_title];

    let watcher_enabled_item = make_toggle_item("Enabled", sel!(toggleWatcherEnabled:), handler, &WATCHER_ENABLED);
    WATCHER_ENABLED_ITEM = watcher_enabled_item as *mut Object;
    let _: () = msg_send![watcher_submenu, addItem: watcher_enabled_item];

    // Watched apps
    let claude_item = make_toggle_item("Claude Desktop", sel!(toggleWatcherAppClaude:), handler, &WATCHER_APP_CLAUDE);
    WATCHER_APP_CLAUDE_ITEM = claude_item as *mut Object;
    let _: () = msg_send![watcher_submenu, addItem: claude_item];

    let chatgpt_item = make_toggle_item("ChatGPT", sel!(toggleWatcherAppChatgpt:), handler, &WATCHER_APP_CHATGPT);
    WATCHER_APP_CHATGPT_ITEM = chatgpt_item as *mut Object;
    let _: () = msg_send![watcher_submenu, addItem: chatgpt_item];

    let sep: id = msg_send![class!(NSMenuItem), separatorItem];
    let _: () = msg_send![watcher_submenu, addItem: sep];

    let sound_item = make_toggle_item("Sound", sel!(toggleWatcherSound:), handler, &WATCHER_SOUND);
    WATCHER_SOUND_ITEM = sound_item as *mut Object;
    let _: () = msg_send![watcher_submenu, addItem: sound_item];

    let desktop_item = make_toggle_item("Desktop notification", sel!(toggleWatcherDesktop:), handler, &WATCHER_DESKTOP);
    WATCHER_DESKTOP_ITEM = desktop_item as *mut Object;
    let _: () = msg_send![watcher_submenu, addItem: desktop_item];

    let flash_item = make_toggle_item("Menu bar flash", sel!(toggleWatcherFlash:), handler, &WATCHER_FLASH);
    WATCHER_FLASH_ITEM = flash_item as *mut Object;
    let _: () = msg_send![watcher_submenu, addItem: flash_item];

    let bounce_item = make_toggle_item("Dock bounce", sel!(toggleWatcherBounce:), handler, &WATCHER_BOUNCE);
    WATCHER_BOUNCE_ITEM = bounce_item as *mut Object;
    let _: () = msg_send![watcher_submenu, addItem: bounce_item];

    let src_sep: id = msg_send![class!(NSMenuItem), separatorItem];
    let _: () = msg_send![watcher_submenu, addItem: src_sep];

    let notifdb_item = make_toggle_item("Detect via notifications", sel!(toggleWatcherSrcNotifdb:), handler, &WATCHER_SRC_NOTIFDB);
    WATCHER_SRC_NOTIFDB_ITEM = notifdb_item as *mut Object;
    let _: () = msg_send![watcher_submenu, addItem: notifdb_item];

    let network_item = make_toggle_item("Detect via network activity", sel!(toggleWatcherSrcNetwork:), handler, &WATCHER_SRC_NETWORK);
    WATCHER_SRC_NETWORK_ITEM = network_item as *mut Object;
    let _: () = msg_send![watcher_submenu, addItem: network_item];

    let ax_item = make_toggle_item("Detect via Send/Stop button", sel!(toggleWatcherSrcAx:), handler, &WATCHER_SRC_AX);
    WATCHER_SRC_AX_ITEM = ax_item as *mut Object;
    let _: () = msg_send![watcher_submenu, addItem: ax_item];

    let browser_item = make_toggle_item("Detect via browser", sel!(toggleWatcherSrcBrowser:), handler, &WATCHER_SRC_BROWSER);
    WATCHER_SRC_BROWSER_ITEM = browser_item as *mut Object;
    let _: () = msg_send![watcher_submenu, addItem: browser_item];

    let title_item = make_toggle_item("Detect via window title", sel!(toggleWatcherSrcTitle:), handler, &WATCHER_SRC_TITLE);
    WATCHER_SRC_TITLE_ITEM = title_item as *mut Object;
    let _: () = msg_send![watcher_submenu, addItem: title_item];

    let fda_sep: id = msg_send![class!(NSMenuItem), separatorItem];
    let _: () = msg_send![watcher_submenu, addItem: fda_sep];
    let fda_item = make_menu_item("Grant Full Disk Access\u{2026}", sel!(openFullDiskAccess:), handler);
    let _: () = msg_send![watcher_submenu, addItem: fda_item];

    let watcher_menu_item = make_menu_item("AI Watcher", sel!(doNothing:), handler);
    let _: () = msg_send![watcher_menu_item, setSubmenu: watcher_submenu];
    let _: () = msg_send![menu, addItem: watcher_menu_item];

    // ── Bottom items ──────────────────────────────────────────────────
    let separator: id = msg_send![class!(NSMenuItem), separatorItem];
    let _: () = msg_send![menu, addItem: separator];

    let help_item = make_menu_item("Help\u{2026}", sel!(showHelp:), handler);
    let _: () = msg_send![menu, addItem: help_item];

    let separator2: id = msg_send![class!(NSMenuItem), separatorItem];
    let _: () = msg_send![menu, addItem: separator2];

    let quit_title = NSString::alloc(nil).init_str("Quit HALp");
    let quit_key = NSString::alloc(nil).init_str("q");
    let quit_item: id = msg_send![class!(NSMenuItem), alloc];
    let quit_item: id = msg_send![quit_item, initWithTitle: quit_title action: sel!(terminate:) keyEquivalent: quit_key];
    let _: () = msg_send![quit_item, setTarget: NSApp()];
    let _: () = msg_send![menu, addItem: quit_item];
    let _: () = msg_send![status_item, setMenu: menu];
}

fn update_status_icon(recording: bool) {
    RECORDING.store(recording, Ordering::SeqCst);
    unsafe {
        set_status_title(status_icon(recording));
    }
    show_overlay(recording);
}

/// The event tap's mach port, kept so the callback can re-enable the tap after
/// macOS disables it (kCGEventTapDisabledByTimeout / ByUserInput).
static EVENT_TAP_PORT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventTapEnable(tap: *const c_void, enable: bool);
}

fn reenable_event_tap() {
    let port = EVENT_TAP_PORT.load(Ordering::SeqCst);
    if port != 0 {
        unsafe { CGEventTapEnable(port as *const c_void, true) };
    }
}

fn run_event_tap() {
    let was_pressed = Arc::new(AtomicBool::new(false));
    let was_pressed_clone = Arc::clone(&was_pressed);

    // Note: the TapDisabled* events are delivered regardless of the mask (and
    // must not be put in it — their raw values overflow the mask bit shift).
    let tap = CGEventTap::new(
        CGEventTapLocation::HID,
        CGEventTapPlacement::HeadInsertEventTap,
        CGEventTapOptions::ListenOnly,
        vec![CGEventType::FlagsChanged],
        move |_, event_type, event| {
            if matches!(
                event_type,
                CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput
            ) {
                // Without this the tap stays dead and Fn stops working until relaunch.
                log_error("Event tap disabled by macOS — re-enabling");
                reenable_event_tap();
                return None;
            }

            let flags = event.get_flags().bits();
            let key_pressed = key_pressed_from_flags(flags, true);
            let shift_pressed = flag_set(flags, SHIFT_KEY_FLAG);

            let prev_pressed = was_pressed_clone.load(Ordering::SeqCst);

            // If Shift is pressed at any point during recording, engage the brake
            if should_engage_brake(prev_pressed, shift_pressed) {
                SHIFT_BRAKE.store(true, Ordering::SeqCst);
            }

            match recording_transition(key_pressed, prev_pressed) {
                RecordingTransition::Start => start_recording(),
                RecordingTransition::Stop => stop_recording(),
                RecordingTransition::None => {}
            }

            was_pressed_clone.store(key_pressed, Ordering::SeqCst);
            None
        },
    );

    // tap and source must live for the entire app lifetime — if they drop,
    // the mach port is freed but still registered with the run loop, causing a
    // use-after-free crash on the next event.
    let _tap_keepalive;
    let _source_keepalive;

    if let Ok(tap) = tap {
        if let Ok(source) = tap.mach_port.create_runloop_source(0) {
            let run_loop = CFRunLoop::get_current();
            run_loop.add_source(&source, unsafe { kCFRunLoopCommonModes });
            tap.enable();
            EVENT_TAP_REGISTERED.store(true, Ordering::SeqCst);
            {
                use core_foundation::base::TCFType;
                EVENT_TAP_PORT.store(
                    tap.mach_port.as_concrete_TypeRef() as usize,
                    Ordering::SeqCst,
                );
            }

            _source_keepalive = Some(source);
            _tap_keepalive = Some(tap);
        } else {
            _source_keepalive = None;
            _tap_keepalive = None;
        }
    } else {
        log_error("Event tap creation failed - Input Monitoring permission may not be granted yet");
        _source_keepalive = None;
        _tap_keepalive = None;
    }

    // Show onboarding wizard on first launch.
    // We register a class with a method we can call via performSelector:afterDelay:
    // to ensure the run loop is active before showing the window.
    if SHOW_ONBOARDING_ON_LAUNCH.load(Ordering::SeqCst) {
        SHOW_ONBOARDING_ON_LAUNCH.store(false, Ordering::SeqCst);
        unsafe {
            let superclass = Class::get("NSObject").unwrap();
            if Class::get("HALpOnboardingLauncher").is_none() {
                extern "C" fn do_show_onboarding(_this: &Object, _cmd: Sel) {
                    show_onboarding();
                }
                let mut decl = ClassDecl::new("HALpOnboardingLauncher", superclass).unwrap();
                decl.add_method(
                    sel!(doShowOnboarding),
                    do_show_onboarding as extern "C" fn(&Object, Sel),
                );
                decl.register();
            }
            let launcher_class = Class::get("HALpOnboardingLauncher").unwrap();
            let launcher: id = msg_send![launcher_class, new];
            let _: () = msg_send![launcher, retain];
            let _: () = msg_send![launcher, performSelector:sel!(doShowOnboarding) withObject:nil afterDelay:0.5_f64];
        }
    }

    unsafe {
        NSApp().run();
    }
}

fn paste_with_cgevent() {
    if let Ok(source) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) {
        let v_keycode = get_paste_keycode();
        if let Ok(key_down) = CGEvent::new_keyboard_event(source.clone(), v_keycode, true) {
            if let Ok(key_up) = CGEvent::new_keyboard_event(source, v_keycode, false) {
                key_down.set_flags(CGEventFlags::CGEventFlagCommand);
                key_up.set_flags(CGEventFlags::CGEventFlagCommand);
                key_down.post(CGEventTapLocation::HID);
                key_up.post(CGEventTapLocation::HID);
            }
        }
    }
}

const RETURN_KEYCODE: u16 = 36;

/// Press Return the same way paste is posted (CGEvent under the existing
/// Accessibility grant) rather than via osascript, which blocked without a
/// timeout and triggered a separate, undocumented Automation permission prompt.
fn press_return() {
    if let Ok(source) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) {
        if let Ok(key_down) = CGEvent::new_keyboard_event(source.clone(), RETURN_KEYCODE, true) {
            if let Ok(key_up) = CGEvent::new_keyboard_event(source, RETURN_KEYCODE, false) {
                key_down.post(CGEventTapLocation::HID);
                key_up.post(CGEventTapLocation::HID);
            }
        }
    }
}

fn paste_and_maybe_return() {
    paste_with_cgevent();
    if should_press_return(AUTO_RETURN.load(Ordering::SeqCst), SHIFT_BRAKE.load(Ordering::SeqCst)) {
        thread::sleep(Duration::from_millis(50));
        press_return();
    }
}

// ============================================================================
// Entry point
// ============================================================================

fn main() {
    // Record startup and route panics to error.log. The app runs headless
    // (launched via `open`), so without this a crash or a quickly-dismissed
    // error dialog would leave no trace. Reviewable at ~/.config/haalp/error.log.
    log_error(&format!("HALp {} starting", env!("CARGO_PKG_VERSION")));
    std::panic::set_hook(Box::new(|info| {
        log_error(&format!("PANIC: {}", info));
    }));

    let model_path = match get_model_path() {
        Some(p) => p,
        None => match model_target_path() {
            Some(dest) => {
                log_error("Whisper model missing — starting first-run download");
                match unsafe { download_model_with_ui(&dest) } {
                    Ok(()) => {
                        log_error("Model download complete");
                        dest
                    }
                    Err(e) => {
                        show_alert(
                            "Couldn't download the speech model",
                            &format!(
                                "{e}\n\nYou can install it manually instead:\n\n\
                                 mkdir -p ~/.config/haalp/models\n\
                                 curl -L -o ~/.config/haalp/models/ggml-large-v3-turbo.bin \\\n  {MODEL_URL}"
                            ),
                        );
                        std::process::exit(1);
                    }
                }
            }
            None => {
                show_alert(
                    "Whisper model not found",
                    "HALp couldn't determine your home directory, so it can't download the speech model.",
                );
                std::process::exit(1);
            }
        },
    };

    // Build the paste keycode map here, on the main thread. The Text Input
    // Sources API asserts it runs on the main queue (macOS 27+); the first
    // call used to happen lazily on the paste thread and crashed the app.
    let _ = get_paste_keycode();

    // Load auto-return preference
    if read_config_file("auto_return").map_or(false, |v| v == "1") {
        AUTO_RETURN.store(true, Ordering::SeqCst);
    }

    // Load highlight preference (on by default, "0" disables)
    if read_config_file("highlight").map_or(false, |v| v == "0") {
        HIGHLIGHT_MODE.store(false, Ordering::SeqCst);
    }

    // Load AI Watcher preferences (on by default; "0" disables)
    if read_config_file("watcher").map_or(false, |v| v == "0") {
        WATCHER_ENABLED.store(false, Ordering::SeqCst);
    }
    if read_config_file("watcher_sound").map_or(false, |v| v == "0") {
        WATCHER_SOUND.store(false, Ordering::SeqCst);
    }
    if read_config_file("watcher_desktop").map_or(false, |v| v == "0") {
        WATCHER_DESKTOP.store(false, Ordering::SeqCst);
    }
    if read_config_file("watcher_flash").map_or(false, |v| v == "0") {
        WATCHER_FLASH.store(false, Ordering::SeqCst);
    }
    if read_config_file("watcher_bounce").map_or(false, |v| v == "0") {
        WATCHER_BOUNCE.store(false, Ordering::SeqCst);
    }
    // Per-app and per-detector-source toggles (on by default; "0" disables).
    if read_config_file("watcher_app_claude").map_or(false, |v| v == "0") {
        WATCHER_APP_CLAUDE.store(false, Ordering::SeqCst);
    }
    if read_config_file("watcher_app_chatgpt").map_or(false, |v| v == "0") {
        WATCHER_APP_CHATGPT.store(false, Ordering::SeqCst);
    }
    if read_config_file("watcher_src_notifdb").map_or(false, |v| v == "0") {
        WATCHER_SRC_NOTIFDB.store(false, Ordering::SeqCst);
    }
    // Network detector defaults OFF (heuristic, noisier); enable with "1".
    if read_config_file("watcher_src_network").map_or(false, |v| v == "1") {
        WATCHER_SRC_NETWORK.store(true, Ordering::SeqCst);
    }
    if read_config_file("watcher_src_ax").map_or(false, |v| v == "0") {
        WATCHER_SRC_AX.store(false, Ordering::SeqCst);
    }
    if read_config_file("watcher_src_browser").map_or(false, |v| v == "0") {
        WATCHER_SRC_BROWSER.store(false, Ordering::SeqCst);
    }
    if read_config_file("watcher_src_title").map_or(false, |v| v == "0") {
        WATCHER_SRC_TITLE.store(false, Ordering::SeqCst);
    }

    // Load language preference (0=English, 1=Spanish, 2=Bilingual)
    if let Some(val) = read_config_file("language") {
        if let Ok(mode) = val.parse::<u8>() {
            if mode <= 2 {
                LANGUAGE_MODE.store(mode, Ordering::SeqCst);
            }
        }
    }

    // Load whisper model (takes a few seconds)
    let whisper_ctx = match load_whisper_model(&model_path) {
        Ok(ctx) => Arc::new(ctx),
        Err(e) => {
            show_alert("Model load failed", &e);
            std::process::exit(1);
        }
    };

    // Keywords and corrections are re-read per recording (see transcribe_and_paste).
    ensure_corrections_file();

    let state = Arc::new(AppState {
        audio_buffer: Arc::new(Mutex::new(Vec::new())),
        sample_rate: std::sync::atomic::AtomicU32::new(48000),
        whisper_ctx,
    });

    // IMPORTANT: The autorelease pool must live for the entire app lifetime.
    // If it drains before NSApp().run(), autoreleased Cocoa objects (menu items,
    // overlay window internals) get released prematurely, causing the app to
    // malfunction until relaunched.
    let _pool = unsafe { NSAutoreleasePool::new(nil) };

    let first_launch = is_first_launch();
    if first_launch {
        mark_onboarded();
        FIRST_LAUNCH_SESSION.store(true, Ordering::SeqCst);
    }
    // Show onboarding on first launch or if any permission is missing
    if first_launch || any_permission_missing() {
        SHOW_ONBOARDING_ON_LAUNCH.store(true, Ordering::SeqCst);
    }

    unsafe {
        let app = NSApp();
        app.setActivationPolicy_(NSApplicationActivationPolicyAccessory);
        create_overlay_window();
        create_status_item();
        create_onboarding_window();
    }

    // Start AI Watcher background thread
    start_watcher_thread();

    // The recorder thread owns the microphone stream; the event tap only sends it
    // Start/Stop so the tap callback never blocks on audio-device setup.
    start_recorder_thread(state);

    run_event_tap();
}

#[cfg(test)]
mod tests {
    use super::*;

    // ========================================================================
    // resample
    // ========================================================================

    #[test]
    fn resample_same_rate_returns_copy() {
        let input = vec![1.0, 2.0, 3.0];
        let out = resample(&input, 48000, 48000);
        assert_eq!(out, input);
    }

    #[test]
    fn resample_empty_returns_empty() {
        let out = resample(&[], 48000, 16000);
        assert!(out.is_empty());
    }

    #[test]
    fn resample_downsample_reduces_length() {
        let input: Vec<f32> = (0..48000).map(|i| (i as f32).sin()).collect();
        let out = resample(&input, 48000, 16000);
        // Output should be ~1/3 the length
        assert!((out.len() as f64 - 16000.0).abs() < 2.0);
    }

    #[test]
    fn resample_upsample_increases_length() {
        let input: Vec<f32> = (0..16000).map(|i| (i as f32).sin()).collect();
        let out = resample(&input, 16000, 48000);
        assert!((out.len() as f64 - 48000.0).abs() < 2.0);
    }

    #[test]
    fn resample_preserves_endpoints() {
        let input = vec![0.0, 0.5, 1.0];
        let out = resample(&input, 3, 6);
        assert!((out[0] - 0.0).abs() < 1e-6);
    }

    // ========================================================================
    // enhance_audio
    // ========================================================================

    #[test]
    fn enhance_audio_empty_returns_empty() {
        let out = enhance_audio(&[], 48000);
        assert!(out.is_empty());
    }

    #[test]
    fn enhance_audio_removes_dc_offset() {
        // Constant signal = pure DC, should be filtered to near-zero
        let input = vec![0.5; 1000];
        let out = enhance_audio(&input, 48000);
        let mean: f32 = out.iter().sum::<f32>() / out.len() as f32;
        assert!(mean.abs() < 0.01, "DC offset not removed: mean = {}", mean);
    }

    #[test]
    fn enhance_audio_output_within_bounds() {
        let input: Vec<f32> = (0..4800).map(|i| (i as f32 * 0.1).sin() * 2.0).collect();
        let out = enhance_audio(&input, 48000);
        for &s in &out {
            assert!(s >= -1.0 && s <= 1.0, "Sample out of bounds: {}", s);
        }
    }

    #[test]
    fn enhance_audio_normalizes_quiet_signal() {
        // Very quiet signal should be amplified (gain is capped at 4x, so a
        // 0.01-peak input should come out near 0.04 — well above the input peak).
        let input: Vec<f32> = (0..4800).map(|i| (i as f32 * 0.1).sin() * 0.01).collect();
        let out = enhance_audio(&input, 48000);
        let peak: f32 = out.iter().map(|s| s.abs()).fold(0.0_f32, f32::max);
        assert!(peak > 0.03, "Quiet signal should be amplified ~4x, peak = {}", peak);
    }

    #[test]
    fn enhance_audio_does_not_over_amplify() {
        // Already loud signal should not be clipped aggressively
        let input: Vec<f32> = (0..4800).map(|i| (i as f32 * 0.1).sin() * 0.9).collect();
        let out = enhance_audio(&input, 48000);
        let peak: f32 = out.iter().map(|s| s.abs()).fold(0.0_f32, f32::max);
        assert!(peak <= 1.0);
    }

    // ========================================================================
    // parse_corrections
    // ========================================================================

    #[test]
    fn parse_corrections_basic() {
        let input = "Deleke=Dileque\ndileke=Dileque\n";
        let result = parse_corrections(input);
        assert_eq!(result, vec![
            ("Deleke".to_string(), "Dileque".to_string()),
            ("dileke".to_string(), "Dileque".to_string()),
        ]);
    }

    #[test]
    fn parse_corrections_skips_comments_and_blanks() {
        let input = "# This is a comment\n\nDeleke=Dileque\n   # Another comment\n";
        let result = parse_corrections(input);
        assert_eq!(result, vec![("Deleke".to_string(), "Dileque".to_string())]);
    }

    #[test]
    fn parse_corrections_handles_equals_in_value() {
        let input = "foo=bar=baz\n";
        let result = parse_corrections(input);
        assert_eq!(result, vec![("foo".to_string(), "bar=baz".to_string())]);
    }

    #[test]
    fn parse_corrections_skips_missing_value() {
        let input = "noequals\nvalid=yes\n";
        let result = parse_corrections(input);
        assert_eq!(result, vec![("valid".to_string(), "yes".to_string())]);
    }

    #[test]
    fn parse_corrections_empty_input() {
        assert!(parse_corrections("").is_empty());
        assert!(parse_corrections("   \n\n  ").is_empty());
    }

    #[test]
    fn parse_corrections_trims_whitespace() {
        let input = "  Deleke = Dileque  \n";
        let result = parse_corrections(input);
        assert_eq!(result, vec![("Deleke".to_string(), "Dileque".to_string())]);
    }

    // ========================================================================
    // get_paste_keycode
    // ========================================================================

    #[test]
    fn paste_keycode_returns_valid_value() {
        let keycode = get_paste_keycode();
        // Should be the QWERTY 'v' keycode (9) or a mapped equivalent
        assert!(keycode < 128, "Keycode should be in valid range: {}", keycode);
    }

    // ========================================================================
    // shift brake
    // ========================================================================

    #[test]
    fn shift_brake_cleared_on_recording_start() {
        SHIFT_BRAKE.store(true, Ordering::SeqCst);
        assert!(SHIFT_BRAKE.load(Ordering::SeqCst));
        // start_recording resets the brake; we just test the flag directly
        // since start_recording requires audio hardware
        SHIFT_BRAKE.store(false, Ordering::SeqCst);
        assert!(!SHIFT_BRAKE.load(Ordering::SeqCst));
    }

    #[test]
    fn shift_brake_suppresses_auto_return_logic() {
        // With auto-return on and brake off: should return true
        AUTO_RETURN.store(true, Ordering::SeqCst);
        SHIFT_BRAKE.store(false, Ordering::SeqCst);
        let would_return = AUTO_RETURN.load(Ordering::SeqCst) && !SHIFT_BRAKE.load(Ordering::SeqCst);
        assert!(would_return);

        // With auto-return on and brake engaged: should return false
        SHIFT_BRAKE.store(true, Ordering::SeqCst);
        let would_return = AUTO_RETURN.load(Ordering::SeqCst) && !SHIFT_BRAKE.load(Ordering::SeqCst);
        assert!(!would_return);

        // Clean up
        AUTO_RETURN.store(false, Ordering::SeqCst);
        SHIFT_BRAKE.store(false, Ordering::SeqCst);
    }

    #[test]
    fn shift_brake_no_effect_when_auto_return_off() {
        AUTO_RETURN.store(false, Ordering::SeqCst);
        SHIFT_BRAKE.store(true, Ordering::SeqCst);
        let would_return = AUTO_RETURN.load(Ordering::SeqCst) && !SHIFT_BRAKE.load(Ordering::SeqCst);
        assert!(!would_return);

        SHIFT_BRAKE.store(false, Ordering::SeqCst);
        let would_return = AUTO_RETURN.load(Ordering::SeqCst) && !SHIFT_BRAKE.load(Ordering::SeqCst);
        assert!(!would_return);

        // Clean up
        SHIFT_BRAKE.store(false, Ordering::SeqCst);
    }

    #[test]
    fn shift_flag_constant_is_correct() {
        assert_eq!(SHIFT_KEY_FLAG, 0x20000);
    }

    // ========================================================================
    // resample — additional edge cases
    // ========================================================================

    #[test]
    fn resample_single_sample_same_rate() {
        let out = resample(&[0.5], 16000, 16000);
        assert_eq!(out.len(), 1);
        assert!((out[0] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn resample_large_ratio() {
        // 1 second of audio at 48 kHz → 8 kHz (6:1 ratio)
        let input: Vec<f32> = (0..48000).map(|i| (i as f32 * 0.01).sin()).collect();
        let out = resample(&input, 48000, 8000);
        assert!((out.len() as i64 - 8000).abs() <= 1);
    }

    #[test]
    fn resample_output_stays_in_range() {
        let input: Vec<f32> = (0..1000).map(|i| (i as f32 * 0.1).sin()).collect();
        let out = resample(&input, 1000, 500);
        for &s in &out {
            assert!(s >= -1.01 && s <= 1.01, "sample out of range: {}", s);
        }
    }

    // ========================================================================
    // enhance_audio — additional edge cases
    // ========================================================================

    #[test]
    fn enhance_audio_single_sample() {
        let out = enhance_audio(&[0.5], 16000);
        assert_eq!(out.len(), 1);
        assert!(out[0].abs() <= 1.0);
    }

    #[test]
    fn enhance_audio_all_positive_dc() {
        // All-positive constant signal has DC + no AC — after DC removal the
        // output should be near zero.
        let input = vec![0.8_f32; 2000];
        let out = enhance_audio(&input, 16000);
        let peak: f32 = out.iter().map(|s| s.abs()).fold(0.0_f32, f32::max);
        // After removing DC the RMS is ~0; amplification shouldn't produce
        // anything large.
        assert!(peak < 0.5, "unexpected peak after DC removal: {}", peak);
    }

    // ========================================================================
    // parse_corrections — additional edge cases
    // ========================================================================

    #[test]
    fn parse_corrections_empty_key_skipped() {
        // A line starting with '=' has an empty key and should be skipped.
        let input = "=value\nvalid=yes\n";
        let result = parse_corrections(input);
        assert_eq!(result, vec![("valid".to_string(), "yes".to_string())]);
    }

    #[test]
    fn parse_corrections_duplicate_keys_both_kept() {
        let input = "foo=bar\nfoo=baz\n";
        let result = parse_corrections(input);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0], ("foo".to_string(), "bar".to_string()));
        assert_eq!(result[1], ("foo".to_string(), "baz".to_string()));
    }

    // ========================================================================
    // read_config_file / is_first_launch / mark_onboarded
    // ========================================================================

    // Serialize HOME-mutating tests so they don't race each other.
    static HOME_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn with_temp_home<F: FnOnce(&std::path::Path)>(f: F) {
        let _guard = HOME_TEST_LOCK.lock().unwrap();
        let tmp = std::env::temp_dir().join(format!("haalp_test_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let orig = std::env::var_os("HOME");
        std::env::set_var("HOME", &tmp);
        f(&tmp);
        // Restore HOME
        match orig {
            Some(v) => std::env::set_var("HOME", v),
            None    => std::env::remove_var("HOME"),
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn read_config_file_returns_content() {
        with_temp_home(|home| {
            let dir = home.join(".config").join("haalp");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("auto_return"), "1").unwrap();
            assert_eq!(read_config_file("auto_return"), Some("1".to_string()));
        });
    }

    #[test]
    fn read_config_file_empty_file_returns_none() {
        with_temp_home(|home| {
            let dir = home.join(".config").join("haalp");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("auto_return"), "").unwrap();
            assert_eq!(read_config_file("auto_return"), None);
        });
    }

    #[test]
    fn read_config_file_missing_file_returns_none() {
        with_temp_home(|_| {
            assert_eq!(read_config_file("nonexistent"), None);
        });
    }

    #[test]
    fn read_config_file_trims_trailing_whitespace() {
        with_temp_home(|home| {
            let dir = home.join(".config").join("haalp");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("language"), "2\n").unwrap();
            assert_eq!(read_config_file("language"), Some("2".to_string()));
        });
    }

    #[test]
    fn is_first_launch_true_when_no_file() {
        with_temp_home(|_| {
            assert!(is_first_launch());
        });
    }

    #[test]
    fn mark_onboarded_makes_first_launch_false() {
        with_temp_home(|_| {
            assert!(is_first_launch());
            mark_onboarded();
            assert!(!is_first_launch());
        });
    }

    #[test]
    fn mark_onboarded_idempotent() {
        with_temp_home(|_| {
            mark_onboarded();
            mark_onboarded(); // second call should not panic
            assert!(!is_first_launch());
        });
    }

    // ========================================================================
    // WatcherIdleDetector
    // ========================================================================

    #[test]
    fn watcher_idle_detector_starts_idle() {
        let detector = WatcherIdleDetector::new();
        assert_eq!(detector.state, WatcherState::Idle);
    }

    #[test]
    fn watcher_idle_detector_transitions_to_active_on_event() {
        let mut detector = WatcherIdleDetector::new();
        let was_first = detector.on_event();
        assert!(was_first);
        assert_eq!(detector.state, WatcherState::Active);
    }

    #[test]
    fn watcher_idle_detector_second_event_not_first() {
        let mut detector = WatcherIdleDetector::new();
        detector.on_event();
        let was_first = detector.on_event();
        assert!(!was_first);
        assert_eq!(detector.state, WatcherState::Active);
    }

    #[test]
    fn watcher_idle_detector_no_fire_when_idle() {
        let mut detector = WatcherIdleDetector::new();
        assert!(!detector.check_idle());
    }

    #[test]
    fn watcher_idle_detector_no_fire_before_timeout() {
        let mut detector = WatcherIdleDetector::new();
        detector.on_event();
        // Immediately checking should not fire (hasn't been idle long enough)
        assert!(!detector.check_idle());
    }

    #[test]
    fn watcher_idle_detector_reset_returns_to_idle() {
        let mut detector = WatcherIdleDetector::new();
        detector.on_event();
        assert_eq!(detector.state, WatcherState::Active);
        detector.reset();
        assert_eq!(detector.state, WatcherState::Idle);
    }

    // ========================================================================
    // Watcher config
    // ========================================================================

    #[test]
    fn watcher_config_write_and_read() {
        with_temp_home(|home| {
            let dir = home.join(".config").join("haalp");
            std::fs::create_dir_all(&dir).unwrap();
            write_watcher_config("watcher", true);
            assert_eq!(read_config_file("watcher"), Some("1".to_string()));
            write_watcher_config("watcher", false);
            assert_eq!(read_config_file("watcher"), Some("0".to_string()));
        });
    }

    #[test]
    fn watcher_config_defaults_on() {
        // WATCHER_ENABLED defaults to true
        // If no config file, watcher should stay enabled
        with_temp_home(|_| {
            // No config file exists — read_config returns None
            assert_eq!(read_config_file("watcher"), None);
            // Default logic: only disable if "0" → stays true
            let should_disable = read_config_file("watcher").map_or(false, |v| v == "0");
            assert!(!should_disable);
        });
    }

    // ========================================================================
    // Sound path resolution
    // ========================================================================

    #[test]
    fn get_sound_path_returns_none_for_nonexistent() {
        // A sound name that doesn't exist anywhere should return None
        assert!(get_sound_path("nonexistent_sound_xyz_12345").is_none());
    }

    #[test]
    fn get_sound_path_finds_system_sound() {
        // macOS should have at least some system sounds
        // Ping.aiff is a standard macOS system sound
        if std::path::Path::new("/System/Library/Sounds/Ping.aiff").exists() {
            let path = get_sound_path("Ping");
            assert!(path.is_some());
            assert!(path.unwrap().to_str().unwrap().contains("Ping"));
        }
    }

    // ========================================================================
    // load_corrections
    // ========================================================================

    #[test]
    fn load_corrections_returns_empty_when_no_file() {
        with_temp_home(|_| {
            let result = load_corrections();
            assert!(result.is_empty());
        });
    }

    #[test]
    fn load_corrections_reads_from_config() {
        with_temp_home(|home| {
            let dir = home.join(".config").join("haalp");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("corrections"), "foo=bar\nbaz=qux\n").unwrap();
            let result = load_corrections();
            assert_eq!(result, vec![
                ("foo".to_string(), "bar".to_string()),
                ("baz".to_string(), "qux".to_string()),
            ]);
        });
    }

    // ========================================================================
    // ensure_corrections_file
    // ========================================================================

    #[test]
    fn ensure_corrections_file_creates_default() {
        with_temp_home(|home| {
            let dir = home.join(".config").join("haalp");
            let path = dir.join("corrections");
            assert!(!path.exists());
            ensure_corrections_file();
            assert!(path.exists());
            let content = std::fs::read_to_string(&path).unwrap();
            assert!(content.contains("# Post-processing corrections"));
        });
    }

    #[test]
    fn ensure_corrections_file_does_not_overwrite() {
        with_temp_home(|home| {
            let dir = home.join(".config").join("haalp");
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("corrections");
            std::fs::write(&path, "custom=content\n").unwrap();
            ensure_corrections_file();
            let content = std::fs::read_to_string(&path).unwrap();
            assert_eq!(content, "custom=content\n");
        });
    }

    // ========================================================================
    // log_error
    // ========================================================================

    #[test]
    fn log_error_creates_log_file() {
        with_temp_home(|home| {
            let dir = home.join(".config").join("haalp");
            std::fs::create_dir_all(&dir).unwrap();
            log_error("test error message");
            let log_path = dir.join("error.log");
            assert!(log_path.exists());
            let content = std::fs::read_to_string(&log_path).unwrap();
            assert!(content.contains("test error message"));
        });
    }

    #[test]
    fn log_error_appends_to_existing() {
        with_temp_home(|home| {
            let dir = home.join(".config").join("haalp");
            std::fs::create_dir_all(&dir).unwrap();
            log_error("first error");
            log_error("second error");
            let log_path = dir.join("error.log");
            let content = std::fs::read_to_string(&log_path).unwrap();
            assert!(content.contains("first error"));
            assert!(content.contains("second error"));
            // Should have two lines (timestamps + messages)
            assert_eq!(content.lines().count(), 2);
        });
    }

    // ========================================================================
    // is_first_launch (edge cases)
    // ========================================================================

    #[test]
    fn is_first_launch_does_not_panic_without_home_env() {
        let _guard = HOME_TEST_LOCK.lock().unwrap();
        let orig = std::env::var_os("HOME");
        std::env::remove_var("HOME");
        // Home resolution now falls back to NSHomeDirectory() when $HOME is
        // unset, so this must resolve without panicking (the boolean it returns
        // depends on the machine's real onboarded marker).
        let _ = is_first_launch();
        // Restore
        if let Some(v) = orig {
            std::env::set_var("HOME", v);
        }
    }

    // ========================================================================
    // WatcherIdleDetector — timeout path
    // ========================================================================

    #[test]
    fn watcher_idle_detector_fires_after_timeout() {
        let mut detector = WatcherIdleDetector::new();
        detector.on_event();
        // Fake the timing: set last_event and active_start far in the past
        detector.last_event = std::time::Instant::now() - Duration::from_millis(WATCHER_IDLE_TIMEOUT_MS + 100);
        detector.active_start = std::time::Instant::now() - Duration::from_millis(WATCHER_MIN_ACTIVITY_MS + 100);
        assert!(detector.check_idle());
        // Should have returned to idle
        assert_eq!(detector.state, WatcherState::Idle);
    }

    #[test]
    fn watcher_idle_detector_no_fire_if_activity_too_short() {
        let mut detector = WatcherIdleDetector::new();
        detector.on_event();
        // Idle timeout elapsed but activity was too short
        detector.last_event = std::time::Instant::now() - Duration::from_millis(WATCHER_IDLE_TIMEOUT_MS + 100);
        // active_start is very recent — less than MIN_ACTIVITY
        detector.active_start = std::time::Instant::now();
        let fired = detector.check_idle();
        assert!(!fired);
        // Should still return to idle
        assert_eq!(detector.state, WatcherState::Idle);
    }

    // ========================================================================
    // play_sound (doesn't actually play — just tests path logic)
    // ========================================================================

    #[test]
    fn play_sound_does_not_panic_with_nonexistent() {
        // Should silently do nothing when sound doesn't exist
        play_sound("nonexistent_xyz_12345", 0.5);
    }

    // ========================================================================
    // write_watcher_config edge cases
    // ========================================================================

    #[test]
    fn write_watcher_config_creates_directory() {
        with_temp_home(|home| {
            // Don't pre-create the directory
            let dir = home.join(".config").join("haalp");
            assert!(!dir.exists());
            write_watcher_config("watcher_test", true);
            assert!(dir.join("watcher_test").exists());
        });
    }

    // ========================================================================
    // open_system_settings (just verify it doesn't panic)
    // ========================================================================

    #[test]
    fn open_system_settings_does_not_panic() {
        // This spawns an `open` command which may or may not succeed in test env
        // The important thing is it doesn't panic
        open_system_settings("ListenEvent");
    }

    // ========================================================================
    // Keyboard layout
    // ========================================================================

    #[test]
    fn build_char_to_keycode_map_returns_map() {
        let map = build_char_to_keycode_map();
        // On any macOS system, the map should contain common letters
        assert!(map.contains_key(&'a'));
        assert!(map.contains_key(&'v'));
    }

    #[test]
    fn get_paste_keycode_returns_valid() {
        let code = get_paste_keycode();
        // Should return a valid keycode (0-127)
        assert!(code < 128);
    }

    // ========================================================================
    // get_model_path
    // ========================================================================

    #[test]
    fn get_model_path_none_when_missing() {
        with_temp_home(|_| {
            assert!(get_model_path().is_none());
        });
    }

    #[test]
    fn get_model_path_some_when_exists() {
        with_temp_home(|home| {
            let model_dir = home.join(".config/haalp/models");
            std::fs::create_dir_all(&model_dir).unwrap();
            std::fs::write(model_dir.join("ggml-large-v3-turbo.bin"), "fake").unwrap();
            let path = get_model_path();
            assert!(path.is_some());
            assert!(path.unwrap().ends_with("ggml-large-v3-turbo.bin"));
        });
    }

    #[test]
    fn model_target_path_is_under_config_even_when_missing() {
        with_temp_home(|home| {
            let path = model_target_path().expect("home dir is set in test");
            // Reports the intended location regardless of whether the file exists.
            assert!(!path.exists());
            assert_eq!(path, home.join(".config/haalp/models/ggml-large-v3-turbo.bin"));
        });
    }

    #[test]
    fn human_size_switches_to_gb_at_1024_mb() {
        assert_eq!(human_size(0), "0 MB");
        assert_eq!(human_size(10 * 1_048_576), "10 MB");
        assert_eq!(human_size(1024 * 1_048_576), "1.00 GB");
        assert_eq!(human_size(1536 * 1_048_576), "1.50 GB");
    }

    // ========================================================================
    // Watcher system API functions (exercise without asserting specific results
    // since they depend on what's running)
    // ========================================================================

    #[test]
    fn is_ai_app_running_returns_bool() {
        let _ = is_ai_app_running(AiApp::Claude);
        let _ = is_ai_app_running(AiApp::ChatGpt);
    }

    #[test]
    fn get_ai_title_does_not_panic() {
        let _ = get_ai_title(AiApp::Claude);
        let _ = get_ai_title(AiApp::ChatGpt);
    }

    // ========================================================================
    // AI completion-detection ensemble
    // ========================================================================

    #[test]
    fn aiapp_bundle_id_roundtrips() {
        for app in AiApp::ALL {
            assert_eq!(AiApp::from_bundle_id(app.bundle_id()), Some(app));
        }
        assert_eq!(AiApp::from_bundle_id("com.anthropic.claudefordesktop"), Some(AiApp::Claude));
        assert_eq!(AiApp::from_bundle_id("com.openai.chat"), Some(AiApp::ChatGpt));
        assert_eq!(AiApp::from_bundle_id("com.apple.Safari"), None);
    }

    #[test]
    fn parse_id_int_rows_basic() {
        let out = "com.openai.chat|42\ncom.anthropic.claudefordesktop|7\n";
        assert_eq!(
            parse_id_int_rows(out),
            vec![(AiApp::ChatGpt, 42), (AiApp::Claude, 7)]
        );
    }

    #[test]
    fn parse_id_int_rows_skips_unknown_and_malformed() {
        let out = "com.apple.mail|9\ngarbage line\ncom.openai.chat|notanumber\ncom.openai.chat|5";
        assert_eq!(parse_id_int_rows(out), vec![(AiApp::ChatGpt, 5)]);
    }

    #[test]
    fn parse_id_int_rows_empty() {
        assert!(parse_id_int_rows("").is_empty());
    }

    #[test]
    fn parse_nettop_row_parses_and_strips_pid() {
        assert_eq!(parse_nettop_row("Claude.77550,100,"), Some(("Claude".to_string(), 100)));
        assert_eq!(
            parse_nettop_row("Claude Helper.77557,200,"),
            Some(("Claude Helper".to_string(), 200))
        );
        // Header, blank, and unparseable rows are skipped.
        assert_eq!(parse_nettop_row(",bytes_in,"), None);
        assert_eq!(parse_nettop_row(""), None);
        assert_eq!(parse_nettop_row("NoBytesField"), None);
    }

    #[test]
    fn app_bytes_sums_by_case_sensitive_prefix() {
        let sample = vec![
            ("Claude".to_string(), 100),
            ("Claude Helper".to_string(), 900),
            ("claude".to_string(), 5000), // lowercase CLI — excluded
            ("ChatGPT".to_string(), 42),
        ];
        assert_eq!(app_bytes(&sample, AiApp::Claude), 1000); // 100 + 900, not the CLI
        assert_eq!(app_bytes(&sample, AiApp::ChatGpt), 42);
    }

    #[test]
    fn badge_is_completion_logic() {
        assert!(badge_is_completion(0, 1)); // 0 -> 1
        assert!(badge_is_completion(2, 5)); // increased
        assert!(!badge_is_completion(3, 3)); // unchanged
        assert!(!badge_is_completion(5, 2)); // decreased (cleared)
        assert!(!badge_is_completion(0, 0));
    }

    #[test]
    fn network_completion_logic() {
        // Fires only after a sustained stream goes idle.
        assert!(network_completion(NET_MIN_STREAM_TICKS, false));
        assert!(network_completion(NET_MIN_STREAM_TICKS + 5, false));
        assert!(!network_completion(NET_MIN_STREAM_TICKS - 1, false)); // too brief
        assert!(!network_completion(NET_MIN_STREAM_TICKS, true)); // still streaming
        assert!(!network_completion(0, false));
    }

    #[test]
    fn in_cooldown_logic() {
        let now = std::time::Instant::now();
        let later = now + std::time::Duration::from_secs(1);
        assert!(in_cooldown(Some(later), now)); // until is in the future
        assert!(!in_cooldown(Some(now), later)); // until has passed
        assert!(!in_cooldown(None, now));
    }

    #[test]
    fn browser_done_app_maps_known_sites() {
        assert_eq!(browser_done_app("claude"), Some(AiApp::Claude));
        assert_eq!(browser_done_app("chatgpt\n"), Some(AiApp::ChatGpt));
        assert_eq!(browser_done_app("ai"), None);
        assert_eq!(browser_done_app(""), None);
    }

    #[test]
    fn aiapp_labels() {
        assert_eq!(AiApp::Claude.label(), "Claude");
        assert_eq!(AiApp::ChatGpt.label(), "ChatGPT");
    }

    #[test]
    fn ax_format_label_formats_and_filters() {
        assert_eq!(ax_format_label("AXButton", "Send"), Some("Button:Send".to_string()));
        assert_eq!(
            ax_format_label("AXMenuItem", "  Compose  "),
            Some("MenuItem:Compose".to_string())
        );
        assert_eq!(ax_format_label("AXButton", ""), None);
        assert_eq!(ax_format_label("AXButton", "   "), None);
        // Unknown role passes through; label truncates to 40 chars.
        let out = ax_format_label("Custom", &"x".repeat(50)).unwrap();
        assert_eq!(out, format!("Custom:{}", "x".repeat(40)));
    }

    #[test]
    fn label_indicates_stop_logic() {
        assert!(label_indicates_stop("Stop generating"));
        assert!(label_indicates_stop("Button:Stop response"));
        assert!(label_indicates_stop("STOP"));
        assert!(!label_indicates_stop("Send"));
        assert!(!label_indicates_stop(""));
        // Whole-word only: "Desktop" must not read as a Stop control.
        assert!(!label_indicates_stop("Button:Open in desktop app"));
        assert!(!label_indicates_stop("Download for Desktop"));
        assert!(!label_indicates_stop("Stopwatch"));
    }

    #[test]
    fn apply_corrections_replaces_in_order() {
        let c = vec![
            ("Halp".to_string(), "HALp".to_string()),
            ("kube control".to_string(), "kubectl".to_string()),
        ];
        assert_eq!(apply_corrections("run Halp with kube control", &c), "run HALp with kubectl");
        assert_eq!(apply_corrections("untouched", &c), "untouched");
        assert_eq!(apply_corrections("anything", &[]), "anything");
    }

    #[test]
    fn parse_keywords_skips_comments_and_blanks() {
        let out = parse_keywords("# vocab\n\n Anthropic \nClaude\n   # note\n");
        assert_eq!(out, vec!["Anthropic".to_string(), "Claude".to_string()]);
        assert!(parse_keywords("").is_empty());
    }

    #[test]
    fn load_keywords_reads_from_config() {
        with_temp_home(|home| {
            let dir = home.join(".config").join("haalp");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("keywords"), "Kubernetes\nNGINX\n").unwrap();
            assert_eq!(load_keywords(), vec!["Kubernetes".to_string(), "NGINX".to_string()]);
        });
    }

    #[test]
    fn app_bundle_path_is_none_for_bare_test_binary() {
        // The test binary lives in target/debug/deps, not <X>.app/Contents/MacOS.
        assert!(app_bundle_path().is_none());
    }

    #[test]
    fn next_streak_accumulates_and_resets() {
        assert_eq!(next_streak(0, true), 1);
        assert_eq!(next_streak(2, true), 3);
        assert_eq!(next_streak(5, false), 0); // idle resets
        assert_eq!(next_streak(u32::MAX, true), u32::MAX); // saturates
    }

    #[test]
    fn notif_db_path_under_group_containers() {
        let _guard = HOME_TEST_LOCK.lock().unwrap();
        let orig = std::env::var_os("HOME");
        std::env::set_var("HOME", "/tmp/haalp_ndb");
        assert_eq!(
            notif_db_path(),
            Some(std::path::PathBuf::from(
                "/tmp/haalp_ndb/Library/Group Containers/group.com.apple.usernoted/db2/db"
            ))
        );
        match orig {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
    }

    #[test]
    fn has_full_disk_access_returns_bool() {
        let _ = has_full_disk_access();
    }

    #[test]
    fn frontmost_ai_app_does_not_panic() {
        let _ = frontmost_ai_app();
    }

    // ========================================================================
    // Permission, AX and CoreFoundation queries (read-only — exercise without
    // asserting a specific value, since results depend on the host's grants)
    // ========================================================================

    #[test]
    fn has_input_monitoring_permission_returns_bool() {
        let _ = has_input_monitoring_permission();
    }

    #[test]
    fn has_accessibility_permission_returns_bool() {
        let _ = has_accessibility_permission();
    }

    #[test]
    fn get_microphone_auth_status_in_valid_range() {
        let s = get_microphone_auth_status();
        assert!((0..=3).contains(&s), "auth status out of range: {}", s);
    }

    #[test]
    fn has_microphone_permission_matches_status() {
        assert_eq!(has_microphone_permission(), get_microphone_auth_status() == 3);
    }

    #[test]
    fn any_permission_missing_returns_bool() {
        let _ = any_permission_missing();
    }

    #[test]
    fn cfstr_creates_releasable_string() {
        let p = cfstr("hello");
        assert!(!p.is_null());
        unsafe {
            core_foundation::base::CFRelease(p);
        }
    }

    #[test]
    fn get_focused_element_frame_does_not_panic() {
        // Returns None in a headless test (no focused UI element); must not panic.
        let _ = get_focused_element_frame();
    }

    // ========================================================================
    // home_dir (the $HOME fallback that fixed the spurious "model not found")
    // ========================================================================

    #[test]
    fn home_dir_uses_home_env_when_set() {
        let _guard = HOME_TEST_LOCK.lock().unwrap();
        let orig = std::env::var_os("HOME");
        std::env::set_var("HOME", "/tmp/haalp_home_test");
        assert_eq!(home_dir(), Some(std::ffi::OsString::from("/tmp/haalp_home_test")));
        match orig {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
    }

    #[test]
    fn home_dir_falls_back_when_home_unset() {
        let _guard = HOME_TEST_LOCK.lock().unwrap();
        let orig = std::env::var_os("HOME");
        std::env::remove_var("HOME");
        // With $HOME unset, NSHomeDirectory() must still yield a real home path.
        let h = home_dir();
        assert!(h.is_some(), "home_dir should fall back to NSHomeDirectory()");
        assert!(!h.unwrap().is_empty());
        if let Some(v) = orig {
            std::env::set_var("HOME", v);
        }
    }

    // ========================================================================
    // Extracted pure decision helpers
    // ========================================================================

    #[test]
    fn config_path_builds_under_config_haalp() {
        let _guard = HOME_TEST_LOCK.lock().unwrap();
        let orig = std::env::var_os("HOME");
        std::env::set_var("HOME", "/tmp/haalp_cfg_test");
        assert_eq!(config_dir(), Some(std::path::PathBuf::from("/tmp/haalp_cfg_test/.config/haalp")));
        assert_eq!(
            config_path("language"),
            Some(std::path::PathBuf::from("/tmp/haalp_cfg_test/.config/haalp/language"))
        );
        match orig {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
    }

    #[test]
    fn whisper_language_maps_modes() {
        assert_eq!(whisper_language(0), Some("en"));
        assert_eq!(whisper_language(1), Some("es"));
        assert_eq!(whisper_language(2), None);
        assert_eq!(whisper_language(7), Some("en")); // unknown → English
    }

    #[test]
    fn build_initial_prompt_joins_keywords() {
        assert_eq!(build_initial_prompt(&[]), "");
        assert_eq!(build_initial_prompt(&["Anthropic".to_string()]), "Anthropic");
        assert_eq!(
            build_initial_prompt(&["Claude".to_string(), "Kubernetes".to_string()]),
            "Claude, Kubernetes"
        );
    }

    #[test]
    fn title_indicates_done_detects_bell() {
        assert!(title_indicates_done("🔔 Claude"));
        assert!(!title_indicates_done("Claude"));
        assert!(!title_indicates_done(""));
    }

    #[test]
    fn mic_gate_maps_status() {
        assert_eq!(mic_gate(0), MicGate::Request);
        assert_eq!(mic_gate(1), MicGate::Denied);
        assert_eq!(mic_gate(2), MicGate::Denied);
        assert_eq!(mic_gate(3), MicGate::Proceed);
    }

    #[test]
    fn next_language_mode_toggles_bilingual() {
        assert_eq!(next_language_mode(0), 2);
        assert_eq!(next_language_mode(1), 2);
        assert_eq!(next_language_mode(2), 0);
    }

    #[test]
    fn status_icon_reflects_recording() {
        assert_eq!(status_icon(true), "🔴");
        assert_eq!(status_icon(false), "🟠");
    }

    #[test]
    fn onboarding_step_navigation() {
        assert_eq!(prev_onboarding_step(0), None);
        assert_eq!(prev_onboarding_step(1), Some(0));
        assert_eq!(prev_onboarding_step(3), Some(2));
        assert_eq!(next_onboarding_step(0), Some(1));
        assert_eq!(next_onboarding_step(2), Some(3));
        assert_eq!(next_onboarding_step(3), None);
    }

    #[test]
    fn should_press_return_logic() {
        assert!(should_press_return(true, false));
        assert!(!should_press_return(true, true));
        assert!(!should_press_return(false, false));
        assert!(!should_press_return(false, true));
    }

    #[test]
    fn flag_set_checks_bits() {
        assert!(flag_set(FN_KEY_FLAG, FN_KEY_FLAG));
        assert!(!flag_set(0, FN_KEY_FLAG));
        assert!(flag_set(FN_KEY_FLAG | SHIFT_KEY_FLAG, SHIFT_KEY_FLAG));
    }

    #[test]
    fn key_pressed_from_flags_respects_use_fn() {
        assert!(key_pressed_from_flags(FN_KEY_FLAG, true));
        assert!(!key_pressed_from_flags(OPTION_KEY_FLAG, true));
        assert!(key_pressed_from_flags(OPTION_KEY_FLAG, false));
        assert!(!key_pressed_from_flags(FN_KEY_FLAG, false));
    }

    #[test]
    fn should_engage_brake_requires_recording_and_shift() {
        assert!(should_engage_brake(true, true));
        assert!(!should_engage_brake(false, true)); // not recording
        assert!(!should_engage_brake(true, false)); // no shift
        assert!(!should_engage_brake(false, false));
    }

    #[test]
    fn recording_transition_table() {
        assert_eq!(recording_transition(true, false), RecordingTransition::Start);
        assert_eq!(recording_transition(false, true), RecordingTransition::Stop);
        assert_eq!(recording_transition(true, true), RecordingTransition::None);
        assert_eq!(recording_transition(false, false), RecordingTransition::None);
    }

    #[test]
    fn transcribe_local_with_real_model_handles_silence() {
        // Integration: only runs if the real ~1.5 GB model is installed (loading
        // is slow and memory-heavy, so it's gated on the model existing). Feeds
        // silence through the full pipeline and asserts it doesn't panic.
        let Some(model) = get_model_path() else { return };
        let ctx = match load_whisper_model(&model) {
            Ok(c) => c,
            Err(_) => return,
        };
        let silence = vec![0.0_f32; 8000]; // 0.5 s @ 16 kHz
        let _ = transcribe_local(&ctx, &silence, 16000, &[]);
    }
}
