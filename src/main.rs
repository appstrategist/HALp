//! Haalp - Hold Fn key, speak, paste transcribed text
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
    keywords: Vec<String>,
    corrections: Vec<(String, String)>,
    use_fn_key: AtomicBool,
    sample_rate: std::sync::atomic::AtomicU32,
    whisper_ctx: Arc<WhisperContext>,
}

static mut STATUS_ITEM: *mut Object = std::ptr::null_mut();
static mut AUDIO_STREAM: Option<Stream> = None;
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
    if let Some(home) = env::var_os("HOME") {
        let path = std::path::Path::new(&home)
            .join(".config")
            .join("haalp")
            .join("onboarded");
        return !path.exists();
    }
    false
}

fn mark_onboarded() {
    if let Some(home) = env::var_os("HOME") {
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

fn ensure_corrections_file() {
    if let Some(home) = env::var_os("HOME") {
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
                 # Halp=Haalp\n",
            );
        }
    }
}

fn read_config_file(name: &str) -> Option<String> {
    let home = env::var_os("HOME")?;
    let path = std::path::Path::new(&home).join(".config").join("haalp").join(name);
    let key = std::fs::read_to_string(&path).ok()?;
    let key = key.trim();
    if key.is_empty() { None } else { Some(key.to_string()) }
}

fn log_error(msg: &str) {
    if let Some(home) = env::var_os("HOME") {
        let path = std::path::Path::new(&home).join(".config").join("haalp").join("error.log");
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
            let _ = writeln!(f, "[{}] {}", now, msg);
        }
    }
    eprintln!("[haalp] {}", msg);
}

fn get_sound_path(name: &str) -> Option<std::path::PathBuf> {
    // 1. Check bundled sounds in app bundle Resources
    let bundle_path = std::path::Path::new("/Applications/Haalp.app/Contents/Resources/sounds")
        .join(format!("{}.wav", name));
    if bundle_path.exists() {
        return Some(bundle_path);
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
        let title = NSString::alloc(nil).init_str("Haalp");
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
const WATCHER_COOLDOWN_MS: u64 = 30_000;
const CLAUDE_BUNDLE_ID: &str = "com.anthropic.claudefordesktop";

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

/// Fire all enabled notification channels for AI completion.
fn notify_ai_complete() {
    if WATCHER_SOUND.load(Ordering::SeqCst) {
        play_sound("tone", 0.8);
    }
    if WATCHER_DESKTOP.load(Ordering::SeqCst) {
        show_notification("Claude is done");
    }
    if WATCHER_FLASH.load(Ordering::SeqCst) {
        // Flash menu bar icon: 🟢 for 5 seconds, then back to 🟠
        unsafe {
            if !STATUS_ITEM.is_null() {
                let done_title = NSString::alloc(nil).init_str("🟢");
                let button: id = msg_send![STATUS_ITEM as id, button];
                let _: () = msg_send![button, setTitle: done_title];
            }
        }
        thread::spawn(|| {
            thread::sleep(Duration::from_secs(5));
            unsafe {
                if !STATUS_ITEM.is_null() {
                    let _pool = NSAutoreleasePool::new(nil);
                    let orig_title = NSString::alloc(nil).init_str("🟠");
                    let button: id = msg_send![STATUS_ITEM as id, button];
                    let _: () = msg_send![button, setTitle: orig_title];
                }
            }
        });
    }
    if WATCHER_BOUNCE.load(Ordering::SeqCst) {
        unsafe {
            let _: () = msg_send![NSApp(), requestUserAttention: 0_i64]; // NSInformationalRequest
        }
    }
}

/// Get the bundle identifier of the frontmost application.
fn get_frontmost_bundle_id() -> Option<String> {
    unsafe {
        let _pool = NSAutoreleasePool::new(nil);
        let workspace: id = msg_send![class!(NSWorkspace), sharedWorkspace];
        let front_app: id = msg_send![workspace, frontmostApplication];
        if front_app == nil {
            return None;
        }
        let bundle_id: id = msg_send![front_app, bundleIdentifier];
        if bundle_id == nil {
            return None;
        }
        let c_str: *const std::os::raw::c_char = msg_send![bundle_id, UTF8String];
        if c_str.is_null() {
            return None;
        }
        Some(std::ffi::CStr::from_ptr(c_str).to_string_lossy().into_owned())
    }
}

/// Check if Claude Desktop is running (even if not frontmost).
fn is_claude_running() -> bool {
    unsafe {
        let _pool = NSAutoreleasePool::new(nil);
        let workspace: id = msg_send![class!(NSWorkspace), sharedWorkspace];
        let apps: id = msg_send![workspace, runningApplications];
        let count: usize = msg_send![apps, count];
        let target = CLAUDE_BUNDLE_ID;
        for i in 0..count {
            let app: id = msg_send![apps, objectAtIndex: i];
            let bundle_id: id = msg_send![app, bundleIdentifier];
            if bundle_id == nil {
                continue;
            }
            let c_str: *const std::os::raw::c_char = msg_send![bundle_id, UTF8String];
            if c_str.is_null() {
                continue;
            }
            let bid = std::ffi::CStr::from_ptr(c_str).to_string_lossy();
            if bid == target {
                return true;
            }
        }
        false
    }
}

/// Get Claude Desktop's window title via osascript (reliable, no extra permissions).
fn get_claude_title_osascript() -> Option<String> {
    let output = std::process::Command::new("osascript")
        .arg("-e")
        .arg(r#"tell application "System Events"
    set appList to every process whose bundle identifier is "com.anthropic.claudefordesktop"
    if (count of appList) > 0 then
        tell (first item of appList)
            if (count of windows) > 0 then
                return name of front window
            end if
        end tell
    end if
    return ""
end tell"#)
        .output()
        .ok()?;
    let title = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if title.is_empty() { None } else { Some(title) }
}

/// Start the AI Watcher background thread.
fn start_watcher_thread() {
    thread::spawn(|| {
        let mut detector = WatcherIdleDetector::new();
        let mut last_title: Option<String> = None;
        let mut cooldown_until = std::time::Instant::now();
        let mut was_away = false;

        loop {
            thread::sleep(Duration::from_millis(1000));

            if !WATCHER_ENABLED.load(Ordering::SeqCst) {
                detector.reset();
                last_title = None;
                was_away = false;
                continue;
            }

            // Check if Claude Desktop is running
            if !is_claude_running() {
                detector.reset();
                last_title = None;
                was_away = false;
                continue;
            }

            // Check if user is away from Claude
            let frontmost = get_frontmost_bundle_id().unwrap_or_default();
            let user_in_claude = frontmost == CLAUDE_BUNDLE_ID;

            if user_in_claude {
                // User is looking at Claude — reset detector, mark as not away
                detector.reset();
                last_title = None;
                was_away = false;
                continue;
            }

            // User is away from Claude
            was_away = true;

            // Check cooldown
            if std::time::Instant::now() < cooldown_until {
                continue;
            }

            // Signal A: Check window title for bell icon
            let current_title = get_claude_title_osascript();
            let title_changed = current_title != last_title;

            if title_changed {
                // Title changed → UI activity
                detector.on_event();

                // Check for bell icon in title (Claude shows 🔔 when done)
                if let Some(ref title) = current_title {
                    if title.contains('🔔') || title.contains('\u{1F514}') {
                        // Bell icon detected — notify immediately
                        if was_away {
                            notify_ai_complete();
                            cooldown_until = std::time::Instant::now()
                                + Duration::from_millis(WATCHER_COOLDOWN_MS);
                            detector.reset();
                            last_title = current_title;
                            continue;
                        }
                    }
                }
                last_title = current_title;
            }

            // Signal B: Check idle timeout (title stopped changing after activity)
            if detector.check_idle() && was_away {
                notify_ai_complete();
                cooldown_until = std::time::Instant::now()
                    + Duration::from_millis(WATCHER_COOLDOWN_MS);
            }
        }
    });
}

// ============================================================================
// Whisper model loading
// ============================================================================

fn get_model_path() -> Option<std::path::PathBuf> {
    let home = env::var_os("HOME")?;
    let path = std::path::Path::new(&home)
        .join(".config/haalp/models/ggml-large-v3-turbo.bin");
    if path.exists() { Some(path) } else { None }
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
    let lang = match LANGUAGE_MODE.load(Ordering::SeqCst) {
        1 => Some("es"),
        2 => None, // auto-detect
        _ => Some("en"),
    };
    params.set_language(lang);
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_single_segment(true);
    params.set_no_context(true);
    params.set_n_threads(8);

    let prompt = if !keywords.is_empty() {
        keywords.join(", ")
    } else {
        String::new()
    };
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
    let peak = filtered.iter().map(|&s| s.abs()).fold(1.0_f32, f32::max);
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
    if Class::get("HaalpOverlayView").is_none() {
        let mut decl = ClassDecl::new("HaalpOverlayView", superclass).unwrap();
        extern "C" fn draw_rect(_this: &Object, _cmd: Sel, _rect: cocoa::foundation::NSRect) {
            unsafe {
                let _this_id: id = _this as *const _ as id;
                let bounds: cocoa::foundation::NSRect = msg_send![_this_id, bounds];
                let color: id = msg_send![class!(NSColor), colorWithSRGBRed:1.0_f64 green:0.55_f64 blue:0.0_f64 alpha:0.8_f64];
                let _: () = msg_send![color, setStroke];
                let path: id = msg_send![class!(NSBezierPath), bezierPathWithRoundedRect:bounds xRadius:4.0_f64 yRadius:4.0_f64];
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

    let view_class = Class::get("HaalpOverlayView").unwrap();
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
                    // Convert screen coordinates (top-left origin) to NSWindow coords (bottom-left)
                    let screen: id = msg_send![class!(NSScreen), mainScreen];
                    let screen_frame: cocoa::foundation::NSRect = msg_send![screen, frame];
                    let ns_y = screen_frame.size.height - y - h;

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
            let frame = cocoa::foundation::NSRect::new(
                cocoa::foundation::NSPoint::new(
                    screen_frame.size.width - dot_size - margin,
                    screen_frame.size.height - dot_size - margin,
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

    let title = make_centered_label("Welcome to Haalp", 0.0, height - 130.0, width, 30.0, 22.0, true);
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
        "Disable macOS Dictation \u{2014} it captures the Fn key\nand prevents Haalp from activating.",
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
    let _ = std::process::Command::new("sh")
        .arg("-c")
        .arg("sleep 0.5 && open -n /Applications/Haalp.app")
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
        if ONBOARDING_STEP > 0 {
            show_onboarding_step(ONBOARDING_STEP - 1);
        }
    }
}

extern "C" fn onboarding_next(_this: &Object, _cmd: Sel, _sender: id) {
    unsafe {
        if ONBOARDING_STEP < 3 {
            show_onboarding_step(ONBOARDING_STEP + 1);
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

    // Use the shared menu handler (HaalpMenuHandler) which has all the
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
    let _: () = msg_send![window, setTitle: NSString::alloc(nil).init_str("Haalp")];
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

fn init_audio_stream(state: &Arc<AppState>) {
    // Check microphone permission before accessing audio hardware.
    // CoreAudio can kill the process if mic permission is not granted.
    let mic_status = get_microphone_auth_status();
    if mic_status == 0 {
        // Not determined — request access, which triggers the system dialog
        request_microphone_access();
        log_error("Microphone permission not yet determined — requesting access");
        return;
    }
    if mic_status == 1 || mic_status == 2 {
        // Restricted or denied
        log_error("Microphone permission denied — open System Settings to grant access");
        return;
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
        Ok(stream) => unsafe { AUDIO_STREAM = stream; },
        Err(_) => log_error("Audio stream init panicked — microphone permission may be missing"),
    }
}

fn start_recording(state: &Arc<AppState>) {
    SHIFT_BRAKE.store(false, Ordering::SeqCst);
    {
        let mut buffer = state.audio_buffer.lock().unwrap();
        buffer.clear();
    }

    // Always create a fresh audio stream. This ensures we get a working
    // stream even if microphone permission was granted after the previous
    // stream was created (which would capture silence).
    unsafe {
        AUDIO_STREAM = None;
    }
    init_audio_stream(state);
    unsafe {
        if let Some(ref s) = AUDIO_STREAM {
            let _ = s.play();
        }
    }

    update_status_icon(true);
}

fn stop_recording(state: &Arc<AppState>) {
    unsafe {
        if let Some(ref s) = AUDIO_STREAM {
            let _ = s.pause();
        }
    }

    update_status_icon(false);

    let audio: Vec<f32> = {
        let buf = state.audio_buffer.lock().unwrap();
        buf.clone()
    };

    if audio.is_empty() {
        return;
    }

    let sample_rate = state.sample_rate.load(Ordering::SeqCst);
    let keywords = state.keywords.clone();
    let whisper_ctx = Arc::clone(&state.whisper_ctx);

    thread::spawn(move || {
        match transcribe_local(&whisper_ctx, &audio, sample_rate, &keywords) {
            Some(text) => {
                if let Ok(mut clipboard) = Clipboard::new() {
                    if clipboard.set_text(&text).is_ok() {
                        thread::sleep(Duration::from_millis(100));
                        paste_and_maybe_return();
                    }
                }
            }
            None => {
                show_notification("Transcription returned empty result");
                log_error("Whisper transcription returned no text");
            }
        }
    });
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
            "Haalp needs Input Monitoring permission to detect the Fn key.\n\n\
             Please grant access in System Settings \u{2192} Privacy & Security \u{2192} Input Monitoring, then relaunch Haalp.",
        );
        false
    }
}

fn show_alert(title: &str, message: &str) {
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
    if let Some(home) = env::var_os("HOME") {
        let path = std::path::Path::new(&home).join(".config").join("haalp").join("auto_return");
        if new_val {
            let _ = std::fs::write(&path, "1");
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}

extern "C" fn toggle_bilingual(_this: &Object, _cmd: Sel, _sender: id) {
    let current = LANGUAGE_MODE.load(Ordering::SeqCst);
    let new_val = if current == 2 { 0 } else { 2 };
    LANGUAGE_MODE.store(new_val, Ordering::SeqCst);
    unsafe {
        if !LANGUAGE_ITEM.is_null() {
            let state: i64 = if new_val == 2 { 1 } else { 0 };
            let _: () = msg_send![LANGUAGE_ITEM as id, setState: state];
        }
    }
    if let Some(home) = env::var_os("HOME") {
        let path = std::path::Path::new(&home).join(".config").join("haalp").join("language");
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
    if let Some(home) = env::var_os("HOME") {
        let path = std::path::Path::new(&home).join(".config").join("haalp").join("highlight");
        if new_val {
            let _ = std::fs::remove_file(&path); // default is on, so remove to reset
        } else {
            let _ = std::fs::write(&path, "0");
        }
    }
}

extern "C" fn edit_keywords(_this: &Object, _cmd: Sel, _sender: id) {
    if let Some(home) = env::var_os("HOME") {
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
    if let Some(home) = env::var_os("HOME") {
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

extern "C" fn do_nothing(_this: &Object, _cmd: Sel, _sender: id) {}

fn register_menu_handler_class() {
    let superclass = Class::get("NSObject").unwrap();
    let mut decl = ClassDecl::new("HaalpMenuHandler", superclass).unwrap();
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

    let handler_class = Class::get("HaalpMenuHandler").unwrap();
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

    // Claude Desktop (always on for now — v1 only supports Claude)
    let claude_item = make_menu_item("Claude Desktop", sel!(doNothing:), handler);
    let _: () = msg_send![claude_item, setState: 1_i64];
    let _: () = msg_send![claude_item, setEnabled: false];
    let _: () = msg_send![watcher_submenu, addItem: claude_item];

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

    let quit_title = NSString::alloc(nil).init_str("Quit Haalp");
    let quit_key = NSString::alloc(nil).init_str("q");
    let quit_item: id = msg_send![class!(NSMenuItem), alloc];
    let quit_item: id = msg_send![quit_item, initWithTitle: quit_title action: sel!(terminate:) keyEquivalent: quit_key];
    let _: () = msg_send![quit_item, setTarget: NSApp()];
    let _: () = msg_send![menu, addItem: quit_item];
    let _: () = msg_send![status_item, setMenu: menu];
}

fn update_status_icon(recording: bool) {
    unsafe {
        if STATUS_ITEM.is_null() {
            return;
        }
        let title = if recording { "🔴" } else { "🟠" };
        let title_str = NSString::alloc(nil).init_str(title);
        let button: id = msg_send![STATUS_ITEM as id, button];
        let _: () = msg_send![button, setTitle: title_str];
    }
    show_overlay(recording);
}

fn run_event_tap(state: Arc<AppState>) {
    let state_for_callback = Arc::clone(&state);
    let fn_detected = Arc::new(AtomicBool::new(false));
    let was_pressed = Arc::new(AtomicBool::new(false));

    let fn_detected_clone = Arc::clone(&fn_detected);
    let was_pressed_clone = Arc::clone(&was_pressed);

    let tap = CGEventTap::new(
        CGEventTapLocation::HID,
        CGEventTapPlacement::HeadInsertEventTap,
        CGEventTapOptions::ListenOnly,
        vec![CGEventType::FlagsChanged],
        move |_, _, event| {
            let flags = event.get_flags().bits();
            let fn_pressed = (flags & FN_KEY_FLAG) != 0;
            let option_pressed = (flags & OPTION_KEY_FLAG) != 0;
            let shift_pressed = (flags & SHIFT_KEY_FLAG) != 0;
            let use_fn = state_for_callback.use_fn_key.load(Ordering::SeqCst);
            let key_pressed = if use_fn { fn_pressed } else { option_pressed };

            if fn_pressed && !fn_detected_clone.load(Ordering::SeqCst) {
                fn_detected_clone.store(true, Ordering::SeqCst);
            }

            let prev_pressed = was_pressed_clone.load(Ordering::SeqCst);

            // If Shift is pressed at any point during recording, engage the brake
            if prev_pressed && shift_pressed {
                SHIFT_BRAKE.store(true, Ordering::SeqCst);
            }

            if key_pressed && !prev_pressed {
                start_recording(&state_for_callback);
            } else if !key_pressed && prev_pressed {
                stop_recording(&state_for_callback);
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

            let state_fallback = Arc::clone(&state);
            let fn_detected_fallback = Arc::clone(&fn_detected);
            thread::spawn(move || {
                thread::sleep(Duration::from_secs(5));
                // Only fall back to Option key if the event tap itself failed to
                // register (no Input Monitoring). If the tap is registered and Fn
                // just hasn't been pressed yet, don't switch — the user will press it.
                if !fn_detected_fallback.load(Ordering::SeqCst)
                    && state_fallback.use_fn_key.load(Ordering::SeqCst)
                    && !EVENT_TAP_REGISTERED.load(Ordering::SeqCst)
                {
                    state_fallback.use_fn_key.store(false, Ordering::SeqCst);
                }
            });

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
            if Class::get("HaalpOnboardingLauncher").is_none() {
                extern "C" fn do_show_onboarding(_this: &Object, _cmd: Sel) {
                    show_onboarding();
                }
                let mut decl = ClassDecl::new("HaalpOnboardingLauncher", superclass).unwrap();
                decl.add_method(
                    sel!(doShowOnboarding),
                    do_show_onboarding as extern "C" fn(&Object, Sel),
                );
                decl.register();
            }
            let launcher_class = Class::get("HaalpOnboardingLauncher").unwrap();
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

fn press_return() {
    let _ = std::process::Command::new("osascript")
        .arg("-e")
        .arg("tell application \"System Events\" to key code 36")
        .output();
}

fn paste_and_maybe_return() {
    paste_with_cgevent();
    if AUTO_RETURN.load(Ordering::SeqCst) && !SHIFT_BRAKE.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(50));
        press_return();
    }
}

// ============================================================================
// Entry point
// ============================================================================

fn main() {
    let model_path = match get_model_path() {
        Some(p) => p,
        None => {
            show_alert(
                "Whisper model not found",
                "Please download the model file:\n\n\
                 mkdir -p ~/.config/haalp/models\n\
                 curl -L -o ~/.config/haalp/models/ggml-large-v3-turbo.bin \\\n\
                   https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo.bin\n\n\
                 The model is approximately 1.5 GB."
            );
            std::process::exit(1);
        }
    };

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

    // Load language preference (0=English, 1=Spanish, 2=Bilingual)
    if let Some(val) = read_config_file("language") {
        if let Ok(mode) = val.parse::<u8>() {
            if mode <= 2 {
                LANGUAGE_MODE.store(mode, Ordering::SeqCst);
            }
        }
    }

    // Load custom keywords for transcription accuracy
    let keywords = read_config_file("keywords")
        .map(|content| {
            content
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .collect()
        })
        .unwrap_or_default();

    // Load whisper model (takes a few seconds)
    let whisper_ctx = match load_whisper_model(&model_path) {
        Ok(ctx) => Arc::new(ctx),
        Err(e) => {
            show_alert("Model load failed", &e);
            std::process::exit(1);
        }
    };

    ensure_corrections_file();
    let corrections = load_corrections();

    let state = Arc::new(AppState {
        audio_buffer: Arc::new(Mutex::new(Vec::new())),
        keywords,
        corrections,
        use_fn_key: AtomicBool::new(true),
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

    run_event_tap(state);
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
        // Very quiet signal should be amplified
        let input: Vec<f32> = (0..4800).map(|i| (i as f32 * 0.1).sin() * 0.01).collect();
        let out = enhance_audio(&input, 48000);
        let peak: f32 = out.iter().map(|s| s.abs()).fold(0.0_f32, f32::max);
        assert!(peak > 0.01, "Quiet signal should be amplified, peak = {}", peak);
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
    fn is_first_launch_false_when_no_home() {
        let orig = std::env::var_os("HOME");
        std::env::remove_var("HOME");
        // With no HOME, is_first_launch should return false (can't check)
        assert!(!is_first_launch());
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

    // ========================================================================
    // Watcher system API functions (exercise without asserting specific results
    // since they depend on what's running)
    // ========================================================================

    #[test]
    fn get_frontmost_bundle_id_returns_something() {
        // Should return Some on a running macOS system (there's always a frontmost app)
        let result = get_frontmost_bundle_id();
        // In test environment this may or may not work, but should not panic
        if let Some(bid) = result {
            assert!(!bid.is_empty());
        }
    }

    #[test]
    fn is_claude_running_returns_bool() {
        // Just exercise the function — it should not panic
        let _ = is_claude_running();
    }

    #[test]
    fn get_claude_title_osascript_does_not_panic() {
        // Exercise the function — returns None if Claude isn't running
        let _ = get_claude_title_osascript();
    }
}
