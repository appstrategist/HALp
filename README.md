# Dileque

A macOS menu bar app for voice-to-text. Hold Fn, speak, release — transcribed text is pasted into whatever app you're using. Runs entirely offline using [Whisper large-v3-turbo](https://huggingface.co/openai/whisper-large-v3-turbo) via [whisper.cpp](https://github.com/ggerganov/whisper.cpp). No cloud APIs, no API keys, no costs.

*Dileque* — from the Spanish *"dile que"* (tell it that).

Forked from [FnKey](https://github.com/evoleinik/fnkey) by [@evoleinik](https://github.com/evoleinik), which uses Deepgram/Groq cloud APIs. Dileque replaces those with fully local transcription powered by whisper.cpp with Metal GPU acceleration.

## How it works

- **Hold Fn** and speak — the 🟠 icon turns 🔴 while recording
- **Release Fn** — audio is transcribed locally and pasted into the active text field
- The focused text field glows orange while recording (works in full-screen mode too)
- Microphone is only active while you hold the key (yellow macOS mic indicator confirms this)
- Supports English and Spanish (toggle bilingual mode in the menu)

## Requirements

- macOS 11+ (Apple Silicon recommended for best performance)
- [Rust toolchain](https://rustup.rs/)
- [CMake](https://cmake.org/) (`brew install cmake`)
- ~1.5 GB disk space for the Whisper model

## Install

### 1. Clone the repo

```bash
git clone https://github.com/appstrategist/dileque.git
cd dileque
```

### 2. Download the Whisper model

```bash
mkdir -p ~/.config/dileque/models
curl -L -o ~/.config/dileque/models/ggml-large-v3-turbo.bin \
  https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo.bin
```

This is ~1.5 GB and only needs to be downloaded once.

### 3. Build and install

```bash
bash build-app.sh
```

This builds the binary with Metal GPU acceleration and installs to `/Applications/Dileque.app`.

### 4. Clear quarantine (if Gatekeeper blocks it)

```bash
xattr -cr /Applications/Dileque.app
```

### 5. Launch

```bash
open /Applications/Dileque.app
```

### 6. Grant permissions

Dileque needs three macOS permissions to function. On first launch, you'll be prompted for some of these automatically. For others, you'll need to add the app manually.

Go to **System Settings > Privacy & Security** and grant the following:

| Permission | Purpose | How to Grant |
|------------|---------|--------------|
| **Input Monitoring** | Detect Fn key press | Add Dileque.app via the + button |
| **Microphone** | Record your voice | Prompted automatically on first use, or add manually |
| **Accessibility** | Paste transcribed text and highlight the active text field | Add Dileque.app via the + button |

**Step by step:**

1. Open **System Settings > Privacy & Security > Input Monitoring**
2. Click the **+** button, navigate to `/Applications/Dileque.app`, and add it
3. Do the same for **Privacy & Security > Accessibility**
4. The microphone permission will be requested automatically when you first hold Fn to record

> **Important: After upgrading or rebuilding Dileque**, macOS may revoke these permissions because the binary signature changes. If the app stops working after an update:
> 1. Go to each of the three permission screens above
> 2. **Remove** Dileque from the list (select it and click the − button)
> 3. **Re-add** it (click + and select `/Applications/Dileque.app`)
> 4. Run `xattr -cr /Applications/Dileque.app` in Terminal to clear quarantine
> 5. Relaunch the app

> **Tip:** If the Fn key doesn't work, go to **System Settings > Keyboard** and change **"Press 🌐 key to"** to **"Do Nothing"**. The app falls back to the Option key if Fn is not detected after 5 seconds.

## Menu bar options

Click the 🟠 icon in the menu bar to access:

- **Press Return after paste** — automatically presses Return after pasting (useful for chat apps)
- **Bilingual** — enable auto-detection of English and Spanish (off by default for faster transcription)
- **Highlight text field** — shows an orange glow around the active text field while recording, visible even in full-screen mode (on by default; disable to use a small dot overlay instead)
- **Edit Keywords...** — add custom vocabulary to improve transcription accuracy
- **Quit Dileque**

## Custom keywords

Add words the transcription engine often gets wrong — proper nouns, technical terms, jargon:

```bash
# Edit via menu bar > "Edit Keywords...", or directly:
cat > ~/.config/dileque/keywords << 'EOF'
# One term per line
Anthropic
Claude
Kubernetes
NGINX
EOF
```

Keywords are sent as prompt hints to Whisper. They reload each recording session.

## Configuration files

All config lives in `~/.config/dileque/`:

| File | Purpose |
|------|---------|
| `models/ggml-large-v3-turbo.bin` | Whisper model (required) |
| `keywords` | Custom vocabulary, one per line |
| `auto_return` | Contains "1" to enable auto-Return after paste |
| `language` | Contains "2" for bilingual mode |
| `highlight` | Contains "0" to disable text field highlighting |
| `error.log` | Error log (created on errors) |

## How it differs from FnKey

| | FnKey | Dileque |
|---|-------|---------|
| **Transcription** | Cloud (Deepgram/Groq) | Local (whisper.cpp) |
| **API keys required** | Yes | No |
| **Cost** | Pay per use | Free |
| **Privacy** | Audio sent to cloud | Audio never leaves your Mac |
| **GPU acceleration** | N/A | Metal (Apple Silicon) |
| **Internet required** | Yes | No |
| **Visual feedback** | Menu bar icon only | Orange text field highlight + menu bar icon |

## Known limitations

- **Slight recording delay**: There's a brief moment when you start speaking before audio capture begins. This is a deliberate tradeoff — eliminating it would require the mic to be always active. The current design prioritizes privacy.
- **Short utterances**: Very short or unclear speech (under ~1 second) may not produce output.
- **Nonsense words**: Whisper maps audio to real language, so gibberish won't transcribe well.
- **Permissions after rebuild**: You may need to re-grant permissions after rebuilding (see the upgrade instructions above).

## Credits

- Original [FnKey](https://github.com/evoleinik/fnkey) by [@evoleinik](https://github.com/evoleinik)
- [whisper.cpp](https://github.com/ggerganov/whisper.cpp) by [@ggerganov](https://github.com/ggerganov)
- [whisper-rs](https://github.com/tazz4843/whisper-rs) Rust bindings

## License

GPL-3.0 (same as the original FnKey)
