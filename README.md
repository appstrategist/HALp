# HALp

A macOS menu bar app for voice-to-text and AI completion notifications. Hold Fn, speak, release — transcribed text is pasted into whatever app you're using. Plus, get notified when Claude Desktop finishes responding.

Runs entirely offline using [Whisper large-v3-turbo](https://huggingface.co/openai/whisper-large-v3-turbo) via [whisper.cpp](https://github.com/ggerganov/whisper.cpp). No cloud APIs, no API keys, no costs.

Forked from [FnKey](https://github.com/evoleinik/fnkey) by [@evoleinik](https://github.com/evoleinik), which uses Deepgram/Groq cloud APIs. HALp replaces those with fully local transcription powered by whisper.cpp with Metal GPU acceleration.

## Features

**Voice-to-Text**
- Hold Fn, speak, release — text is pasted into the active app
- Local Whisper transcription with Metal GPU acceleration
- Orange text field highlight while recording
- Bilingual mode (English/Spanish auto-detection)
- Custom keywords and post-transcription corrections

**AI Watcher**
- Detects when **Claude Desktop or ChatGPT** finishes responding — even in the background
- Fires whether or not the app is focused (sound, desktop notification, menu bar flash, dock bounce)
- An **ensemble of detectors** for reliability: macOS notifications, network activity, the Send/Stop button, window title, and (for web) a browser extension
- Privacy-first: every detector is content-blind — it reads metadata (notification timestamps, byte counts, button labels), never your conversation
- 12-second per-app cooldown between notifications to avoid spam

## How it works

### Voice

- **Hold Fn** and speak — the 🟠 icon turns 🔴 while recording
- **Release Fn** — audio is transcribed locally and pasted into the active text field
- The focused text field glows orange while recording (works in full-screen mode too)
- Microphone is only active while you hold the key (yellow macOS mic indicator confirms this)
- Supports English and Spanish (toggle bilingual mode in the menu)
- **Hold Shift** while recording to prevent auto-submit (when auto-Return is enabled)

### AI Watcher

HALp watches Claude Desktop and ChatGPT with several complementary, content-blind detectors and fires a notification (regardless of focus) when any of them sees a response finish — debounced per app by a 12-second cooldown:

- **Notifications** (primary) — when an app delivers a "response ready" notification to macOS, HALp sees it. Catches background conversations; requires Full Disk Access. Covers Claude and ChatGPT.
- **Network activity** — the response *is* the stream, so HALp watches per-process byte rate go busy → idle. No extra permission, but **off by default** (it's heuristic and can be noisy); opt in via the menu.
- **Send/Stop button** — while the app is focused, HALp reads the composer's Stop→Send flip via the Accessibility API.
- **Window title** — the original 🔔-bell / idle heuristic, kept as a fallback.
- **Browser** — an optional extension reports completions for web ChatGPT/Claude (see [`browser-extension/`](browser-extension/)).

Each detector can be toggled individually in the menu.

## Download

The easiest way to install HALp:

1. Download the latest **`HALp-<version>.dmg`** from the [Releases page](https://github.com/appstrategist/haalp/releases).
2. Open the DMG and drag **HALp** into **Applications**.
3. Launch HALp. On first run it downloads the speech model (~1.5 GB, one time, with a progress bar), then walks you through granting permissions.

Release builds are signed with an Apple Developer ID and notarized, so they open without Gatekeeper warnings and keep their permissions across updates. (Maintainers: see [RELEASE.md](RELEASE.md) for how releases are built.)

## Requirements

- macOS 11+ (Apple Silicon recommended for best performance)
- ~1.5 GB disk space for the speech model (downloaded automatically on first launch)

Building from source additionally needs the [Rust toolchain](https://rustup.rs/) and [CMake](https://cmake.org/) (`brew install cmake`).

## Build from source

### 1. Clone the repo

```bash
git clone https://github.com/appstrategist/haalp.git
cd haalp
```

### 2. Build and install

```bash
bash build-app.sh
```

This builds the binary with Metal GPU acceleration, signs it with a stable self-signed certificate, and installs to `/Applications/HALp.app`.

The Whisper model is **not** needed to build — HALp downloads it automatically on first launch. To pre-seed it (or if the in-app download ever fails), fetch it manually:

```bash
mkdir -p ~/.config/haalp/models
curl -L -o ~/.config/haalp/models/ggml-large-v3-turbo.bin \
  https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo.bin
```

### 3. Launch

```bash
open /Applications/HALp.app
```

### 4. Grant permissions

On first launch (or any launch where a permission is missing), HALp shows an **onboarding wizard** that walks you through each required permission with buttons that trigger the native OS permission dialogs directly.

HALp needs three macOS permissions for voice-to-text:

| Permission | Purpose |
|------------|---------|
| **Input Monitoring** | Detect only when you hold the Fn key |
| **Microphone** | Record your voice while Fn is held |
| **Accessibility** | Paste transcribed text (and press Return), highlight the active text field, and read the AI app's Send/Stop button |

Two more are optional and only used by the AI Watcher:

| Permission | Purpose |
|------------|---------|
| **Automation (System Events)** | Read the AI app's window title for the window-title detector. macOS prompts the first time the watcher runs; denying it only disables that detector. |
| **Full Disk Access** | Read the Notification Center database for the notification detector (see [Detection & permissions](#detection--permissions)) |

You also need to **disable macOS Dictation**, which captures the Fn key and prevents HALp from activating. Go to **System Settings > Keyboard** and turn off Dictation.

### Setting up on another Mac

Build from source on each Mac — **don't copy `HALp.app` between machines**. Permission grants (Input Monitoring, Microphone, Accessibility) are per-machine and macOS pins each one to the signing certificate that was in use when you granted it. `build-app.sh` generates its own stable self-signed certificate per machine, so a bundle signed on one Mac won't satisfy Gatekeeper or match the other Mac's grants. Just `git clone` and `bash build-app.sh` on the second Mac, then grant the three permissions there.

**If permissions look granted but don't work** (the toggle is on in System Settings, yet HALp still reports a permission as missing), the grant is stale — it's pinned to a *previous* signing identity (e.g. an Apple Development certificate from an earlier build). This happens when the app gets re-signed with a different identity than the one in place when you first granted. Clear the stale grants and re-grant:

```bash
tccutil reset Accessibility com.haalp
tccutil reset ListenEvent com.haalp   # Input Monitoring
tccutil reset Microphone com.haalp
```

Then relaunch HALp and grant the permissions again — the fresh grants pin to the current self-signed certificate, which `build-app.sh` reuses on every future build, so this won't recur.

## Menu bar

Click the 🟠 icon in the menu bar:

```
🟠 HALp
├── Voice ▸
│   ├── ✓ Press Return after paste
│   ├── ✓ Bilingual
│   ├── ✓ Highlight text field
│   └── Edit Keywords…
├── AI Watcher ▸
│   ├── ✓ Enabled
│   ├── ✓ Claude Desktop
│   ├── ✓ ChatGPT
│   ├── ─────────
│   ├── ✓ Sound
│   ├── ✓ Desktop notification
│   ├── ✓ Menu bar flash
│   ├── ✓ Dock bounce
│   ├── ─────────
│   ├── ✓ Detect via notifications
│   ├──   Detect via network activity   (off by default — heuristic)
│   ├── ✓ Detect via Send/Stop button
│   ├── ✓ Detect via browser
│   ├── ✓ Detect via window title
│   ├── ─────────
│   └── Grant Full Disk Access…
├── ─────────
├── Help…
├── ─────────
└── Quit HALp
```

### Voice options

- **Press Return after paste** — automatically presses Return after pasting (useful for chat apps). Hold **Shift** while recording to suppress auto-return for a single recording.
- **Bilingual** — enable auto-detection of English and Spanish (off by default for faster transcription)
- **Highlight text field** — shows an orange glow around the active text field while recording, visible even in full-screen mode (on by default; disable to use a small dot overlay instead)
- **Edit Keywords…** — add custom vocabulary to improve transcription accuracy

### AI Watcher options

- **Enabled** — turn the watcher on/off (on by default)
- **Claude Desktop** / **ChatGPT** — which apps to watch (both on by default)
- **Sound / Desktop notification / Menu bar flash / Dock bounce** — notification channels
- **Detect via …** — toggle each detector independently (notifications, network activity, Send/Stop button, browser, window title)
- **Grant Full Disk Access…** — opens System Settings so the notification detector can read delivered notifications (see [Detection & permissions](#detection--permissions))

## Custom keywords

Add words the transcription engine often gets wrong — proper nouns, technical terms, jargon:

```bash
# Edit via menu bar > Voice > "Edit Keywords…", or directly:
cat > ~/.config/haalp/keywords << 'EOF'
# One term per line
Anthropic
Claude
Kubernetes
NGINX
EOF
```

Keywords are sent as prompt hints to Whisper. They are re-read for every recording, so edits apply immediately.

## Post-transcription corrections

Fix words Whisper consistently gets wrong using find/replace pairs:

```bash
cat > ~/.config/haalp/corrections << 'EOF'
# Format: misspelling=correction (one per line)
Halp=HALp
kube control=kubectl
EOF
```

Corrections are plain, case-sensitive find/replace pairs applied in file order after each transcription. The file is re-read for every recording, so edits apply immediately.

## Detection & permissions

The AI Watcher's detectors need different things:

- **Notifications** (best signal — covers background chats and ChatGPT) reads the macOS Notification Center database, which is protected by **Full Disk Access**. Grant it via **AI Watcher ▸ Grant Full Disk Access…** (or System Settings ▸ Privacy & Security ▸ Full Disk Access), then relaunch. Without it this detector stays idle and the others still work.
- **Send/Stop button** uses the existing **Accessibility** permission.
- **Window title** asks System Events via AppleScript, so macOS prompts once for **Automation** permission (System Events). Denying it only disables this detector.
- **Network activity** needs no extra permission.
- **Browser** (web ChatGPT/Claude) needs the optional extension in [`browser-extension/`](browser-extension/) — load it unpacked in Chrome and register its native host (see that folder's README). Requires `python3`.

HALp reads only metadata from each source (notification timestamps and app ids, per-process byte counts, AX button labels) — never your conversations.

### Advanced: Electron remote debugging (optional, not built in)

For the most precise Claude Desktop signal you can launch it with Chrome DevTools enabled and watch its DOM:

```bash
open -a "Claude" --args --remote-debugging-port=9222
```

This exposes a local CDP endpoint a custom script could observe for the streaming state. It isn't wired into HALp by default (it needs a WebSocket client dependency and relaunching Claude with the flag), but the hook is there if you want to build on it.

## Configuration files

All config lives in `~/.config/haalp/`:

| File | Purpose |
|------|---------|
| `models/ggml-large-v3-turbo.bin` | Whisper model (required) |
| `keywords` | Custom vocabulary, one per line |
| `auto_return` | Contains "1" to enable auto-Return after paste |
| `language` | Contains "2" for bilingual mode |
| `highlight` | Contains "0" to disable text field highlighting |
| `corrections` | Post-transcription find/replace pairs (`from=to`, one per line) |
| `onboarded` | Marker file created after first-launch wizard |
| `watcher` | Contains "0" to disable AI Watcher (on by default) |
| `watcher_sound` | Contains "0" to disable sound notification |
| `watcher_desktop` | Contains "0" to disable desktop notification |
| `watcher_flash` | Contains "0" to disable menu bar flash |
| `watcher_bounce` | Contains "0" to disable dock bounce |
| `watcher_app_claude` / `watcher_app_chatgpt` | Contains "0" to stop watching that app |
| `watcher_src_notifdb` / `watcher_src_ax` / `watcher_src_browser` / `watcher_src_title` | Contains "0" to disable that detector (on by default) |
| `watcher_src_network` | Contains "1" to **enable** the network detector (off by default — heuristic, noisier) |
| `.browser_done` | Trigger file written by the browser bridge (internal) |
| `error.log` | Error log + AI Watcher activity |

## How it differs from FnKey

| | FnKey | HALp |
|---|-------|---------|
| **Transcription** | Cloud (Deepgram/Groq) | Local (whisper.cpp) |
| **API keys required** | Yes | No |
| **Cost** | Pay per use | Free |
| **Privacy** | Audio sent to cloud | Audio never leaves your Mac |
| **GPU acceleration** | N/A | Metal (Apple Silicon) |
| **Internet required** | Yes | No |
| **Visual feedback** | Menu bar icon only | Orange text field highlight + menu bar icon |
| **AI notifications** | No | Multi-detector watcher for Claude & ChatGPT |
| **Setup** | Manual | Guided onboarding wizard |

## Privacy

HALp is completely offline and local. Nothing leaves your machine.

- **No network calls** — no analytics, no telemetry, no phone-home
- **Microphone** — only active while you hold Fn (yellow macOS indicator confirms this)
- **AI Watcher** — every detector is content-blind: it reads notification timestamps, per-process byte counts, and UI button labels, never your conversation
- **Zero runtime dependencies** — no supply chain risk (detectors shell out to built-in macOS tools: `sqlite3`, `nettop`, `osascript`)

## Known limitations

- **Slight recording delay**: There's a brief moment when you start speaking before audio capture begins. This is a deliberate tradeoff — eliminating it would require the mic to be always active. The current design prioritizes privacy.
- **Short utterances**: Very short or unclear speech (under ~1 second) may not produce output.
- **Nonsense words**: Whisper maps audio to real language, so gibberish won't transcribe well.
- **AI Watcher**: Supports Claude Desktop and ChatGPT. Detection is heuristic and may need adjustment if the apps' notifications, UI, or web DOM change. The notification detector needs Full Disk Access; the network and Send/Stop detectors are best-effort.

## Credits

- Original [FnKey](https://github.com/evoleinik/fnkey) by [@evoleinik](https://github.com/evoleinik)
- [whisper.cpp](https://github.com/ggerganov/whisper.cpp) by [@ggerganov](https://github.com/ggerganov)
- [whisper-rs](https://github.com/tazz4843/whisper-rs) Rust bindings
- Notification sounds from [cuue](https://github.com/appstrategist/cuue)

## License

GPL-3.0 (same as the original FnKey)
