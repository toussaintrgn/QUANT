# QUANT on macOS (experimental)

The macOS build uses the same egui front-end as the [Linux build](linux.md)
(`src/linux_app.rs`, binary `quant-linux`). Code that only applies to macOS is
in `src/macos`. 99 of the 103 tools are available; the others are listed under
[Limits](#limits).

It has only been tried on Apple Silicon. Intel Macs are untested.

## Build

Requirements:

- stable Rust (edition 2024, Rust 1.85 or newer) with `cargo`
- the Xcode command line tools: `xcode-select --install`

```sh
bash packaging/macos/build-app.sh
open dist/QUANT.app
```

The script also creates a zip in `dist`.

## Runtime tools

QUANT.app does not contain these programs. Install them with
[Homebrew](https://brew.sh):

```sh
brew install ffmpeg-full onnxruntime yt-dlp node tesseract
```

| Package | Used for |
| --- | --- |
| `ffmpeg-full` | Video, audio and image conversion |
| `yt-dlp`, `node` | Online media |
| `tesseract` | Live OCR, Live Translator, text from scans |
| `tesseract-lang` | Text recognition in languages other than English |
| `onnxruntime` | Remove background |
| `poppler` | PDF pages to images, text from scans |
| `ghostscript` | Smaller PDF |
| `libreoffice` (cask) | Word and Excel to PDF |
| `blackhole-2ch` (cask) | AI Voice Changer, Virtual Microphone |

The regular `ffmpeg` package also works, but it has no WebP, Theora or Vorbis
encoder. QUANT finds `ffmpeg-full` without any change to `PATH`.

### Background removal model

Run this from the repository. It downloads the model and checks it against
`tools.sha256`:

```sh
dir="$HOME/Library/Application Support/QUANT/tools"
mkdir -p "$dir"
curl -fL -o "$dir/u2netp.onnx" \
  https://github.com/danielgatis/rembg/releases/download/v0.0.0/u2netp.onnx
sum=$(awk '$2 == "u2netp.onnx" { print $1 }' tools.sha256)
echo "$sum  $dir/u2netp.onnx" | shasum -a 256 -c
```

## Permissions

- **Screen Recording** is needed for screenshots, recordings, clips, Live OCR and
  Live Translator.
  Allow QUANT in System Settings > Privacy & Security, then reopen it.
- **System audio** (macOS 14.2 or newer) is needed for the volume of single apps
  and for Wi-Fi Speaker.
- **Microphone** is needed for Record Voice, Microphone, AI Voice Changer and
  recordings with a microphone.
- **Accessibility** is needed for Auto clicker, Remote Touchpad and global
  shortcuts.

Builds are signed ad hoc, so macOS may ask again after every build. To keep the
permissions, sign with your own certificate:

```sh
QUANT_SIGN_IDENTITY="Certificate name" bash packaging/macos/build-app.sh
```

The app is not notarized, so Gatekeeper warns when it is downloaded on another
Mac.

## Tests

```sh
cargo test --locked --lib
cargo test --locked --bin quant-linux
```

`tests::pictures` needs ONNX Runtime and the model in the repository's `tools`
folder. The conversion tests need `ffmpeg-full`.

## Limits

These tools are shown as unavailable:

- Anti screen share
- Virtual Display
- Limiter, Restore

macOS has no virtual microphones of its own. AI Voice Changer and Virtual
Microphone play into the BlackHole 2ch driver, one at a time; choose that
microphone in the other app. QUANT sets the driver to full volume meanwhile and
puts the old volume back at the end.

App mixer changes single apps from 0 to 200%. Their normal volume comes back
when QUANT quits.

Recording and Clipping cannot run at the same time. They capture the main
display and can add the microphone, but not the computer's own sound.

Disk map shows the space files take up on disk, not their length. It skips
other volumes, and QUANT does not move system folders to the Trash.

Uninstaller moves apps to the Trash. Quit an app before removing it.
