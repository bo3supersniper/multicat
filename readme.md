<p align="center"><img src="assets/multicat-logo.png" alt="multicat" height="96"></p>

# multicat

Your Wave mic, every app's volume and your Facecam, on one screen. A free audio mixer for Windows.

![The mixer, with app icons on their channels](docs/main.png)

## What it does

- **Two volumes per channel.** One for what you hear, one for what your stream hears.
- **Apps live on their channels.** Drag an app's icon to a channel, or click it and pick one. multicat puts it back there every time it opens.
- **Your mic.** Gain, mute, headphones and monitor balance for Elgato Wave mics, plus effects and speech clean-up.
- **Your camera.** Exposure, white balance, focus, zoom and brightness for an Elgato Facecam, even while OBS or Discord is using it.
- **Your layout.** Show only the channels you use, in your order, or shrink it to a small window.
- **Six themes.** Pine, Paper, Ink, Plum, Tide and Liquid Glass.

| Drag an app to its channel | Small window |
|---|---|
| ![Dragging Steam onto the Game channel](docs/drag.png) | ![Just the faders](docs/compact.png) |

| Paper | Liquid Glass |
|---|---|
| ![The light Paper theme](docs/theme-paper.png) | ![The Liquid Glass theme](docs/theme-glass.png) |

The pictures show example levels.

## Install

1. Download [`multicat-setup.exe`](https://github.com/bo3supersniper/multicat/releases/latest/download/multicat-setup.exe).
2. Open it. Windows asks for permission once, then multicat starts.

- Needs 64-bit Windows 10 or 11.
- Channels for apps need a virtual audio driver ([usbip-win2](https://github.com/vadimgrn/usbip-win2)). multicat offers to install it.
- multicat isn't signed with a paid certificate, so Windows may warn you the first time. Choose **More info**, then **Run anyway**.
- To remove it, run `multicat-setup.exe --uninstall`. Your settings are kept.
- The zip on the release page holds the same files. multicat uses it to update itself.

## Updates

multicat checks for a new version once a day and tells you. Nothing installs until you say so, and only updates signed by multicat's maker are accepted. The check contacts GitHub and sends nothing about you beyond the version you have. Turn it off in Settings, under About. Changes are in the [update log](CHANGELOG.md).

## Works with Perch

[Perch](https://github.com/bo3supersniper/perch) is a small overlay for your desktop and games. Open both and they link by themselves: Perch's Mixer shows your channels in the same order, and its red mic dot gets a line through it while you're muted.

![Perch settings in multicat](docs/settings-perch.png)

In multicat's Settings, under **Perch**, you can see whether it's connected, let Perch look but not change anything, or turn the link off. The link only works between programs on your PC.

## Build it yourself

Needs [Rust](https://rustup.rs) and the Visual C++ build tools.

```powershell
cargo build --release --bins
packaging\install-multicat.ps1 -Source target\release
```

If linking fails, set `CARGO_TARGET_DIR` to a short folder: Microsoft's linker can't open paths over 260 characters.

## Built on OpenWave

multicat is a fork of [OpenWave](https://github.com/heyngra/openwave) by heyngra and its contributors, under the MIT license. The audio engine, Wave mic control, virtual devices and effects are their work. multicat adds the camera controls, this design, app routing on the mixer, the Perch link and its own updates. OpenWave is not related to Elgato, and neither is multicat.

Wave hardware protocol references incorporate documentation from [rikkichy/openwave](https://github.com/rikkichy/openwave) and [OpenXLR](https://github.com/emaspa/openxlr). Speech enhancement uses [DeepFilterNet3](https://github.com/Rikorose/DeepFilterNet) via [dfn3_rs](https://github.com/TanixLu/dfn3_rs).

Made by RJD with [Slint](https://slint.dev). [MIT License](LICENSE).
