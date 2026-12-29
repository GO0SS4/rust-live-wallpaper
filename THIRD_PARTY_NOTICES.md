# Third-Party Notices

Rust Live Wallpaper is licensed under the MIT License (see [LICENSE](LICENSE)).

The project source code does not vendor or copy source code from other wallpaper applications. The following third-party components are used as dependencies or external tools.

## Rust crates

The release executable is built with the crates pinned in `Cargo.lock`. Their license texts and copyright notices are available in the corresponding crates and repositories (crates.io / GitHub). When redistributing binaries, keep this notice together with the applicable license texts.

| Crate | Version | License |
|---|---:|---|
| `windows-sys` | 0.59.0 | MIT OR Apache-2.0 |
| `windows-targets` | 0.52.6 | MIT OR Apache-2.0 |
| `windows_aarch64_gnullvm` | 0.52.6 | MIT OR Apache-2.0 |
| `windows_aarch64_msvc` | 0.52.6 | MIT OR Apache-2.0 |
| `windows_i686_gnu` | 0.52.6 | MIT OR Apache-2.0 |
| `windows_i686_gnullvm` | 0.52.6 | MIT OR Apache-2.0 |
| `windows_i686_msvc` | 0.52.6 | MIT OR Apache-2.0 |
| `windows_x86_64_gnu` | 0.52.6 | MIT OR Apache-2.0 |
| `windows_x86_64_gnullvm` | 0.52.6 | MIT OR Apache-2.0 |
| `windows_x86_64_msvc` | 0.52.6 | MIT OR Apache-2.0 |
| `serde` | 1.0.230 | MIT OR Apache-2.0 |
| `serde_core` | 1.0.230 | MIT OR Apache-2.0 |
| `serde_derive` | 1.0.230 | MIT OR Apache-2.0 |
| `serde_json` | 1.0.157 | MIT OR Apache-2.0 |
| `syn` | 3.0.12 | MIT OR Apache-2.0 |
| `quote` | 1.0.47 | MIT OR Apache-2.0 |
| `proc-macro2` | 1.0.113 | MIT OR Apache-2.0 |
| `unicode-ident` | 1.0.27 | (MIT OR Apache-2.0) AND Unicode-3.0 |
| `itoa` | 1.0.19 | MIT OR Apache-2.0 |
| `memchr` | 2.8.4 | Unlicense OR MIT |
| `zmij` | 1.0.23 | MIT |

`unicode-ident` additionally incorporates data under the Unicode License v3 (`Unicode-3.0`).

## FFmpeg (external, not bundled)

Rust Live Wallpaper does **not** include, link against, or redistribute FFmpeg. It invokes an `ffmpeg.exe` (and optionally `ffprobe.exe`) installed separately by the user.

FFmpeg is a separate project: https://ffmpeg.org/ — its license depends on how the particular build was configured (LGPL or GPL). If you bundle FFmpeg with a distribution of this application, you are responsible for complying with the license of that FFmpeg build.

## Wallpapers and media

No wallpapers, video clips, music, images, fonts, or other media files are included in this repository or in the release executable. Wallpapers you choose remain your responsibility with respect to copyright and the terms of their source.

## Windows APIs and icon

The application uses standard Windows APIs through `windows-sys`. The tray icon is the standard Windows `IDI_APPLICATION` icon loaded from the operating system; no third-party icon assets are bundled.
