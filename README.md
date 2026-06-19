# StreamViewer

PC-side tools for viewing the Wii U TV output streamed by the
**SwipSwapMeStream** Aroma plugin over the local network.

The console runs the plugin (a separate GPLv3 fork of SwipSwapMe) and *listens*
on TCP port 7766; these tools *connect in* (no IP is hardcoded anywhere).

## `pc-viewer/` — live viewer (current)

Connects to the console, decodes the live multi-strip JPEG stream and shows it
in a window. Auto-reconnects when the console tears down/reopens its server
(e.g. on a game launch).

```sh
cd pc-viewer
cargo run --release -- <console-ip>      # e.g. 192.168.1.140  (:7766 implied)
```

Controls (sent back up the same TCP connection):

| Key      | Action                                            |
|----------|---------------------------------------------------|
| `1/2/3`  | Performance / Balanced / Quality mode             |
| `A`      | Toggle adaptive quality on/off                    |
| `↑/↓`    | Nudge quality manually (pins it; `A` resumes auto)|
| `Esc`    | Quit                                              |

## `pc-receiver/` — one-shot PNG capture (legacy)

The original Phase-2 tool: connects, grabs a single raw frame and writes
`frame.png`. Superseded by `pc-viewer` and kept only for reference; it is not
compatible with the live streaming protocol.

## Wire protocol

Multi-strip frames, repeated:

```
[4 bytes BE] outerLen
[2 bytes BE] width W
[2 bytes BE] height H
[1 byte    ] strip count N
  per strip:
    [2 bytes BE] strip Y offset
    [2 bytes BE] strip height
    [4 bytes BE] jpeg length
    [jpeg bytes] baseline JPEG (W x stripHeight)
```

The console splits each frame into N horizontal strips encoded in parallel
across its CPU cores; the viewer decodes each strip and blits it into the full
frame at its row offset.
