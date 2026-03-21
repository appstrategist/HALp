//! Dileque - Hold Fn key, speak, paste transcribed text
//!
//! Uses local Whisper (large-v3-turbo) for transcription via whisper.cpp.
//! No cloud APIs, no API keys, no costs.
//!
//! Config files (~/.config/dileque/):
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

// Overlay: highlight focused text field (on by default)
static HIGHLIGHT_MODE: AtomicBool = AtomicBool::new(true);
static mut HIGHLIGHT_ITEM: *mut Object = std::ptr::null_mut();
static mut OVERLAY_WINDOW: *mut Object = std::ptr::null_mut();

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
            .join("dileque")
            .join("corrections");
        if !path.exists() {
            let _ = std::fs::create_dir_all(path.parent().unwrap());
            let _ = std::fs::write(
                &path,
                "# Post-processing corrections (one per line)\n\
                 # Format: misspelling=correction\n\
                 Deleke=Dileque\n\
                 deleke=Dileque\n\
                 DELEKE=Dileque\n\
                 Dileke=Dileque\n\
                 dileke=Dileque\n\
                 DILEKE=Dileque\n\
                 Delicke=Dileque\n\
                 delicke=Dileque\n\
                 Dileky=Dileque\n\
                 dileky=Dileque\n",
            );
        }
    }
}

fn read_config_file(name: &str) -> Option<String> {
    let home = env::var_os("HOME")?;
    let path = std::path::Path::new(&home).join(".config").join("dileque").join(name);
    let key = std::fs::read_to_string(&path).ok()?;
    let key = key.trim();
    if key.is_empty() { None } else { Some(key.to_string()) }
}

fn log_error(msg: &str) {
    if let Some(home) = env::var_os("HOME") {
        let path = std::path::Path::new(&home).join(".config").join("dileque").join("error.log");
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
            let _ = writeln!(f, "[{}] {}", now, msg);
        }
    }
    eprintln!("[dileque] {}", msg);
}

fn show_notification(msg: &str) {
    unsafe {
        let _pool = NSAutoreleasePool::new(nil);
        let center: id = msg_send![class!(NSUserNotificationCenter), defaultUserNotificationCenter];
        let notification: id = msg_send![class!(NSUserNotification), new];
        let title = NSString::alloc(nil).init_str("Dileque");
        let body = NSString::alloc(nil).init_str(msg);
        let _: () = msg_send![notification, setTitle: title];
        let _: () = msg_send![notification, setInformativeText: body];
        let _: () = msg_send![center, deliverNotification: notification];
    }
}

// ============================================================================
// Whisper model loading
// ============================================================================

fn get_model_path() -> Option<std::path::PathBuf> {
    let home = env::var_os("HOME")?;
    let path = std::path::Path::new(&home)
        .join(".config/dileque/models/ggml-large-v3-turbo.bin");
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

    // Fix common misspellings of "Dileque"
    let text = text
        .replace("Deleke", "Dileque")
        .replace("deleke", "Dileque")
        .replace("DELEKE", "Dileque")
        .replace("Dileke", "Dileque")
        .replace("dileke", "Dileque")
        .replace("DILEKE", "Dileque")
        .replace("Delicke", "Dileque")
        .replace("delicke", "Dileque")
        .replace("Dileky", "Dileque")
        .replace("dileky", "Dileque");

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
    if Class::get("DilequeOverlayView").is_none() {
        let mut decl = ClassDecl::new("DilequeOverlayView", superclass).unwrap();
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
    // Level above screen saver (visible in full-screen)
    let _: () = msg_send![window, setLevel: 2001_i64];
    let _: () = msg_send![window, setIgnoresMouseEvents: true];
    // Appear on all spaces including full-screen
    // NSWindowCollectionBehaviorCanJoinAllSpaces | NSWindowCollectionBehaviorFullScreenAuxiliary
    let _: () = msg_send![window, setCollectionBehavior: (1_u64 | 256_u64)];
    let _: () = msg_send![window, setHasShadow: false];

    let view_class = Class::get("DilequeOverlayView").unwrap();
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
// Recording lifecycle
// ============================================================================

fn init_audio_stream(state: &Arc<AppState>) {
    let host = cpal::default_host();
    let device = match host.default_input_device() {
        Some(d) => d,
        None => return,
    };
    let supported_config = match device.default_input_config() {
        Ok(c) => c,
        Err(_) => return,
    };
    let actual_sample_rate = supported_config.sample_rate().0;
    state.sample_rate.store(actual_sample_rate, Ordering::SeqCst);

    let config = cpal::StreamConfig {
        channels: 1,
        sample_rate: supported_config.sample_rate(),
        buffer_size: cpal::BufferSize::Default,
    };

    let buffer = Arc::clone(&state.audio_buffer);

    let stream = device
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
        .ok();

    unsafe {
        AUDIO_STREAM = stream;
    }
}

fn start_recording(state: &Arc<AppState>) {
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
            "Dileque needs Input Monitoring permission to detect the Fn key.\n\n\
             Please grant access in System Settings → Privacy & Security → Input Monitoring, then relaunch Dileque.",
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
        let path = std::path::Path::new(&home).join(".config").join("dileque").join("auto_return");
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
        let path = std::path::Path::new(&home).join(".config").join("dileque").join("language");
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
        let path = std::path::Path::new(&home).join(".config").join("dileque").join("highlight");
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
            .join("dileque")
            .join("keywords");
        if !path.exists() {
            let _ = std::fs::create_dir_all(path.parent().unwrap());
            let _ = std::fs::write(&path, "# Custom keywords (one per line)\n# Improves transcription accuracy for these terms\nAnthropic\nClaude\n");
        }
        let _ = std::process::Command::new("open").arg("-t").arg(&path).spawn();
    }
}

fn register_menu_handler_class() {
    let superclass = Class::get("NSObject").unwrap();
    let mut decl = ClassDecl::new("DilequeMenuHandler", superclass).unwrap();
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
    }
    decl.register();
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
    let menu: id = NSMenu::new(nil);

    // Auto Return toggle
    let handler_class = Class::get("DilequeMenuHandler").unwrap();
    let handler: id = msg_send![handler_class, new];
    let _: () = msg_send![handler, retain];
    let auto_return_title = NSString::alloc(nil).init_str("Press Return after paste");
    let empty_key = NSString::alloc(nil).init_str("");
    let auto_return_item: id = msg_send![class!(NSMenuItem), alloc];
    let auto_return_item: id = msg_send![auto_return_item, initWithTitle: auto_return_title action: sel!(toggleAutoReturn:) keyEquivalent: empty_key];
    let _: () = msg_send![auto_return_item, setTarget: handler];
    if AUTO_RETURN.load(Ordering::SeqCst) {
        let _: () = msg_send![auto_return_item, setState: 1_i64];
    }
    AUTO_RETURN_ITEM = auto_return_item as *mut Object;
    let _: () = msg_send![menu, addItem: auto_return_item];

    // Bilingual toggle
    let bilingual_title = NSString::alloc(nil).init_str("Bilingual");
    let language_item: id = msg_send![class!(NSMenuItem), alloc];
    let language_item: id = msg_send![language_item, initWithTitle: bilingual_title action: sel!(toggleBilingual:) keyEquivalent: empty_key];
    let _: () = msg_send![language_item, setTarget: handler];
    if LANGUAGE_MODE.load(Ordering::SeqCst) == 2 {
        let _: () = msg_send![language_item, setState: 1_i64];
    }
    LANGUAGE_ITEM = language_item as *mut Object;
    let _: () = msg_send![menu, addItem: language_item];

    // Highlight text field toggle
    let highlight_title = NSString::alloc(nil).init_str("Highlight text field");
    let highlight_item: id = msg_send![class!(NSMenuItem), alloc];
    let highlight_item: id = msg_send![highlight_item, initWithTitle: highlight_title action: sel!(toggleHighlight:) keyEquivalent: empty_key];
    let _: () = msg_send![highlight_item, setTarget: handler];
    if HIGHLIGHT_MODE.load(Ordering::SeqCst) {
        let _: () = msg_send![highlight_item, setState: 1_i64];
    }
    HIGHLIGHT_ITEM = highlight_item as *mut Object;
    let _: () = msg_send![menu, addItem: highlight_item];

    // Edit Keywords
    let keywords_title = NSString::alloc(nil).init_str("Edit Keywords…");
    let keywords_item: id = msg_send![class!(NSMenuItem), alloc];
    let keywords_item: id = msg_send![keywords_item, initWithTitle: keywords_title action: sel!(editKeywords:) keyEquivalent: empty_key];
    let _: () = msg_send![keywords_item, setTarget: handler];
    let _: () = msg_send![menu, addItem: keywords_item];

    // Separator
    let separator: id = msg_send![class!(NSMenuItem), separatorItem];
    let _: () = msg_send![menu, addItem: separator];

    // Quit
    let quit_title = NSString::alloc(nil).init_str("Quit Dileque");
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
            let use_fn = state_for_callback.use_fn_key.load(Ordering::SeqCst);
            let key_pressed = if use_fn { fn_pressed } else { option_pressed };

            if fn_pressed && !fn_detected_clone.load(Ordering::SeqCst) {
                fn_detected_clone.store(true, Ordering::SeqCst);
            }

            let prev_pressed = was_pressed_clone.load(Ordering::SeqCst);

            if key_pressed && !prev_pressed {
                start_recording(&state_for_callback);
            } else if !key_pressed && prev_pressed {
                stop_recording(&state_for_callback);
            }

            was_pressed_clone.store(key_pressed, Ordering::SeqCst);
            None
        },
    )
    .expect("Failed to create event tap - check Input Monitoring permissions");

    let source = tap.mach_port.create_runloop_source(0)
        .expect("Failed to create runloop source");
    let run_loop = CFRunLoop::get_current();
    run_loop.add_source(&source, unsafe { kCFRunLoopCommonModes });
    tap.enable();

    let state_fallback = Arc::clone(&state);
    let fn_detected_fallback = Arc::clone(&fn_detected);
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(5));
        if !fn_detected_fallback.load(Ordering::SeqCst) && state_fallback.use_fn_key.load(Ordering::SeqCst) {
            state_fallback.use_fn_key.store(false, Ordering::SeqCst);
        }
    });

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
    if AUTO_RETURN.load(Ordering::SeqCst) {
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
                 mkdir -p ~/.config/dileque/models\n\
                 curl -L -o ~/.config/dileque/models/ggml-large-v3-turbo.bin \\\n\
                   https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo.bin\n\n\
                 The model is approximately 1.5 GB."
            );
            std::process::exit(1);
        }
    };

    if !check_input_monitoring_permission() {
        std::process::exit(1);
    }

    // Load auto-return preference
    if read_config_file("auto_return").map_or(false, |v| v == "1") {
        AUTO_RETURN.store(true, Ordering::SeqCst);
    }

    // Load highlight preference (on by default, "0" disables)
    if read_config_file("highlight").map_or(false, |v| v == "0") {
        HIGHLIGHT_MODE.store(false, Ordering::SeqCst);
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

    unsafe {
        let app = NSApp();
        app.setActivationPolicy_(NSApplicationActivationPolicyAccessory);
        create_overlay_window();
        create_status_item();
    }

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
}
