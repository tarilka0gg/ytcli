# ytcli

`yt` is a light terminal YouTube player. You browse your own feeds, and the
video plays right in the terminal: in Ghostty, kitty and other terminals with
kitty graphics it's the real picture, and elsewhere it falls back to text art
drawn by [underlay](https://github.com/tarilka0gg/underlay).

- **Your account, no password:** it reads the YouTube cookies of the
  Firefox-family browser you're signed in with (Zen, Firefox, LibreWolf,
  Floorp, Waterfox) at every start and keeps no copy. For other browsers,
  export a Netscape `cookies.txt` to `~/.config/ytcli/cookies.txt`.
- **Tabs:** Home, Subscriptions, Search, History, Watch later, as a grid of
  tiles or a list (`v`). Thumbnails load in parallel as soon as a page
  arrives and stay cached in `~/.cache/ytcli/thumbs` for two weeks.
- **Light:** video is drawn with underlay (over-mini: letters over a half-size
  ASCII layer, like mcli), decoded straight at the size of its sample grid;
  `g` switches between the mini styles (over-mini, edge-mini, mini). The picture goes
  to the terminal through shared memory and the
  terminal scales it, so `yt` itself uses ~3 % of one core at 720p. ffmpeg
  decodes H.264 with a few threads (~7 %).
- **Sound in the background:** leave the video with Esc and it keeps playing
  as audio while you browse; `w` brings the picture back.

Needs `ffmpeg`, and `yt-dlp` for what YouTube's player API does not give `yt` directly (live streams, videos that need a sign-in): stream URLs normally come from one request to that API, ~0.3 s.

## Keys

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
| `z` | ASCII size: 1x / 1.5x / 2x / 3x finer than the terminal grid |
| `r` | quality: up to 360p … 4320p |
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
stop), quality, and `cookies =`, which
points at a browser profile folder or a cookies.txt when the automatic choice
is wrong. `yt --cookies PATH` does the same for one run and `--no-login`
browses without your account. `YT_GRAPHICS=none|direct|zlib|shm` overrides
the terminal graphics detection and `YT_AUDIO_PERIOD` the audio period
(default 4096 frames).

`yt lofi beats` opens a search, `yt <link>` plays a video.

## Licence

MIT
