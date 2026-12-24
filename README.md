# ytcli

A light terminal YouTube player, written in Rust.

ytcli browses your own YouTube (Home, Subscriptions, History, Watch later and search) through your browser's login, and plays the video right in the terminal. In Ghostty, kitty and other terminals with kitty graphics, the video and the thumbnails are real pictures drawn by [underlay](https://github.com/tarilka0gg/underlay); elsewhere they fall back to text art. It stays light while it plays: `yt` itself uses about 3 % of one core at 720p.

The command is `yt`.

## Screenshots

**Search.** Results as a grid of tiles with their thumbnails. Every tab looks like this: Home, Subscriptions, Search, History and Watch later.

![Search results as tiles](assets/screens/grid.png)

**List view.** `v` switches to a list with a preview of the selected video on the right.

![List view with a preview](assets/screens/list.png)

**Playing.** The video fills the terminal, with the timeline, volume and the keys in one line at the bottom. `Esc` goes back to the list while the sound keeps playing.

![A video playing](assets/screens/player.png)

<sub>Screenshots taken in Ghostty, signed out, with Blender Studio's open movie CHARGE (CC BY).</sub>

## What it does

- **Your account, no password.** It reads the YouTube cookies of the Firefox-family browser you're signed in with (Zen, Firefox, LibreWolf, Floorp, Waterfox) at every start and keeps no copy. For other browsers, export a Netscape `cookies.txt` to `~/.config/ytcli/cookies.txt`. Without a login, search and playback still work.
- **Your feeds.** Home, Subscriptions, Search, History and Watch later, as tiles or as a list. Subscriptions can also be shown by channel (`c`): channel names on the left, the chosen channel's videos as tiles on the right.
- **Fast to browse.** Thumbnails load in parallel as soon as a page arrives, the next channels and History are fetched ahead in the background, and each picture is sent to the terminal once. They stay cached in `~/.cache/ytcli/thumbs` for two weeks. Recent searches come back with `/` and `↑`.
- **Starts quickly.** Stream URLs come from one request to YouTube's player API (~0.3 s); `yt-dlp` is used only for what that API doesn't give (live streams, videos that need a sign-in). If YouTube refuses or stalls a stream, `yt` gets a new one and carries on from the same spot.
- **Light video.** ffmpeg decodes straight to the size drawn, and the picture goes to the terminal through shared memory. Above 1080p, decoding moves to the GPU (VA-API on the integrated GPU first, then NVDEC). `g` switches between three drawing styles (over-mini, edge-mini, mini).
- **Sound in the background.** Leave the video with `Esc` and it keeps playing as audio while you browse; `w` brings the picture back. When a video ends, the next one in the list plays, it repeats, or it stops (`e`); `l` loops the current video. Sponsor reads, self-promotion and "like and subscribe" parts are skipped with [SponsorBlock](https://sponsor.ajay.app) (`s` switches it off); the lookup sends only a 4-digit hash prefix, never the video id.
- **Mouse.** Click tabs, tiles and channels, scroll with the wheel, click the timeline to jump.

## Install from a release

The [release archive](https://github.com/tarilka0gg/ytcli/releases/latest) for Linux x86_64 has `yt` together with what it needs at runtime: `ffmpeg`, `yt-dlp` and `deno`. Nothing else to install, on any distro with glibc 2.35 or newer (Ubuntu 22.04, Debian 12, Fedora 36 and later) and the ALSA library (`libasound.so.2`: `libasound2` on Debian and Ubuntu, `alsa-lib` elsewhere; desktops have it) with ALSA or PipeWire's ALSA layer for sound.

```sh
tar xf yt-1.1.0-linux-x86_64.tar.xz
yt-1.1.0-linux-x86_64/install.sh      # copies to ~/.local/share/yt, links ~/.local/bin/yt
```

Or run `yt-1.1.0-linux-x86_64/yt` from where it is. `yt` uses the tools in the `yt-tools` folder beside it before any on the system. YouTube changes often: keep the bundled `yt-dlp` current with `~/.local/share/yt/yt-tools/yt-dlp -U`.

Releases after 1.0.0 update themselves: `yt --update` downloads the newest release, checks its checksum, puts it in place of the installed one and brings the bundled `yt-dlp` up to date. Settings stay. A `yt` built from source is only told that a newer release is out.

## Install from a package

These use `ffmpeg` and `yt-dlp` from the package manager. `yt --update` does not update them: Nix and Homebrew do it themselves, for the others install the newer version the same way.

| System | |
|---|---|
| Debian 12, Ubuntu 24.04 and newer | the `.deb` from the [latest release](https://github.com/tarilka0gg/ytcli/releases/latest): `sudo apt install ./ytcli_1.1.0_amd64.deb` |
| Fedora | the `.rpm` from there: `sudo dnf install ./ytcli-1.1.0-1.x86_64.rpm` |
| Arch (not in the AUR yet: it takes no new accounts at the moment) | `git clone https://github.com/tarilka0gg/ytcli && cd ytcli/packaging/aur/ytcli-bin && makepkg -si`; `packaging/aur/ytcli` builds it from source, with `yt-gpu` |
| Nix | `nix run github:tarilka0gg/ytcli` |
| Homebrew on Linux | `brew tap tarilka0gg/tap && brew trust --formula tarilka0gg/tap/ytcli && brew install tarilka0gg/tap/ytcli` |

The `yt-dlp` of Debian and Ubuntu is often too old for YouTube: see [below](#build-and-install) for a current one. The package files are in [`packaging/`](packaging).

## Build and install

Linux, with Rust 1.88 or newer, a C compiler, ALSA headers and pkg-config:

```sh
git clone https://github.com/tarilka0gg/ytcli
cd ytcli
cargo build --release
install -Dm755 target/release/yt ~/.local/bin/yt
```

With an Intel integrated GPU, build the optional `yt-gpu` too (Vulkan headers and loader, FFmpeg headers, and at runtime Mesa's Vulkan driver). It decodes and draws the video on that GPU: a 1080p60 video filling the window takes about 5 % of one core for `yt` and its helpers instead of 26 %, and looks the same. `yt` uses it when it lies beside it and the terminal takes such pictures (underterm), at every size and in all three styles, and does without it everywhere else. `YT_GPU=0` turns it off.

```sh
make -C gpu
make -C gpu install
```

Packages for the build:

| Distro | Packages |
|---|---|
| Gentoo | `media-libs/alsa-lib` `virtual/pkgconfig` |
| Arch | `alsa-lib` `pkgconf` |
| Debian / Ubuntu | `libasound2-dev` `pkg-config` `build-essential` |

At runtime it needs:

- `ffmpeg`
- a recent `yt-dlp`, for live streams, videos that need a sign-in, and whenever YouTube refuses `yt`'s own request. Distro packages of `yt-dlp` are often too old for YouTube: install it with `pipx install yt-dlp` (update with `pipx upgrade yt-dlp`), or take the standalone file from [its releases](https://github.com/yt-dlp/yt-dlp/releases/latest) (update with `yt-dlp -U`).
- [deno](https://deno.com) (or node), which `yt-dlp` needs to get YouTube's formats: `curl -fsSL https://deno.land/install.sh | sh`, or `deno` on Arch.

On PipeWire systems, ALSA must reach PipeWire: install your distro's `pipewire-alsa`, or put this in `~/.asoundrc`:

```
pcm.!default { type pipewire }
ctl.!default { type pipewire }
```

To update, pull and build again, and keep `yt-dlp` current too:

```sh
cd ytcli
git pull
cargo build --release
install -Dm755 target/release/yt ~/.local/bin/yt
pipx upgrade yt-dlp    # or yt-dlp -U for the standalone file
```

## Use

`yt` opens Home. `yt lofi beats` opens a search, and `yt <link>` plays a video; a link with a time (`?t=90`, `&t=1m30s`) starts there.

A video that stopped because of an error goes on from the same place when you play it again. With `resume = on` in the settings, so does every video you left in the middle, also after a restart.

### Keys

| List | |
|---|---|
| `enter` | play (or return to the playing video) |
| `v` | grid of tiles / list |
| `/` | search |
| `1`–`5`, `tab` | tabs |
| arrows, `hjkl`, `g`/`G`, `ctrl-d`/`ctrl-u` | move |
| `space` | pause / resume what's playing |
| `w` | back to the video |
| `x` | stop |
| `c` | Subscriptions: by channel (channel names left, the chosen one's videos as tiles right) / all videos |
| `←`/`→` | Subscriptions by channel: into the tiles; `←` at the first column back to the channels |
| `/` then `↑`/`↓` | pick a recent search (`tab` puts it in the line to edit) |
| `a` | pick the Google account (when the browser login holds several) |
| `r` | reload the tab |
| `o` | open in the browser |
| `q` | quit |

| Video | |
|---|---|
| `space` | pause |
| `p` / `n` | previous / next video of the list it was played from |
| `l` | loop: play this video again when it ends (`l` again: off) |
| `←`/`→` | 5 s back / forward |
| `↓`/`↑` | 1 min back / forward |
| `+`/`-`, `m` | volume, mute |
| `g`/`G` | style: over-mini / edge-mini / mini |
| `e` | when it finishes: play the next video of the list / repeat / stop |
| `z` | ASCII size: 1x / 2x / 3x / 4x / 5x finer than the terminal grid |
| `s` | SponsorBlock on/off: skips sponsor reads, self-promotion and subscribe reminders (on by default) |
| `r` | quality: steps through the streams that change the picture, up to the one that covers the window (a taller one would look the same and cost more decoding) |
| `esc` | back to the list, sound keeps playing |
| `q` | stop |

| Mouse | |
|---|---|
| click a tab | switch to it |
| click a video | select it; click it again to play |
| click a channel | show its videos |
| click a recent search | search it again |
| wheel in the list | move |
| click the timeline | jump there |
| click the picture | pause / resume |
| wheel on the video | volume |
| right click | list ⇄ video |

## Settings

`~/.config/ytcli/config` keeps volume, style, `at_end` (next, repeat or
stop), quality, `resume` (on or off; off by default, positions are kept in
`~/.cache/ytcli/positions`), and `cookies =`, which
points at a browser profile folder or a cookies.txt when the automatic choice
is wrong. `yt --cookies PATH` does the same for one run and `--no-login`
browses without your account. `YT_GRAPHICS=none|direct|zlib|shm` overrides
the terminal graphics detection and `YT_AUDIO_PERIOD` the audio period
(default 4096 frames).


## Troubleshooting

If YouTube does not accept your login, the message names the file or browser profile it was read from: sign in to youtube.com there again (or re-export or delete `cookies.txt`) and press `r` in the list. A browser that renews its cookies while `yt` runs needs nothing: `yt` reads them again by itself.

When a video does not play, the status line says why, and `~/.cache/ytcli/errors.log` keeps every reason in full: what YouTube answered `yt`, what `yt-dlp` said, and ffmpeg's error when a stream was refused.

- **`yt-dlp: not installed`**: install it; `yt` needs it when YouTube refuses its own request.
- **No `errors.log`**: it appears at the first video that fails, and only in builds from 16 December 2026 on; update `yt` (above) if yours is older.
- **`The page needs to be reloaded`** and other `yt-dlp` errors: update `yt-dlp` (`pipx upgrade yt-dlp`, or `yt-dlp -U`).
- **`Requested format is not available`**: `yt-dlp` got no video formats. Update it, and install [deno](https://deno.com): a current `yt-dlp` needs a JavaScript runtime for YouTube. Age-restricted videos also need you signed in.
- **`YouTube refused this stream 4 times in a row`**: YouTube gave links but refused to send the video, which usually depends on the network: VPNs and some regions get this. Try without the VPN or with another exit, and update `yt-dlp`.

When reporting a problem, include the lines from `errors.log`, plus `yt-dlp --version` and `ffmpeg -version | head -1`.

## Licence

MIT
