# luna: what's left

Capture, encoding, scaling, pairing, audio and packaging all work. This file
lists what's still missing or hasn't been tested yet. Background research is
in [docs/research.md](docs/research.md).

Not planned for now: gamepads, HDR, a web UI, a config file, more than one
client at a time, and capture without a logged-in session.

## Untested

These need someone sitting at the machine, or a second device:

- The DMA-BUF to shared-memory fallback. Run `LUNA_TEST_IMPORT_FAILURE=1 luna`
  with Moonlight set to the shared window's exact size. The last attempt got
  stuck at the portal dialog.
- A second device over the LAN. Phone and TV decoders are pickier than
  moonlight-qt with VAAPI, and should now be fine with the patched levels.
- Resizing the shared window during a stream.
- Stopping the share from Plasma's indicator. luna should print "Screen
  sharing ended." and exit.
- Typing the PIN into the notification reply instead of the terminal.
- Packet loss: `sudo tc qdisc add dev lo root netem loss 2%`.
- Audio on a real client: lip sync, crackling, and 7.1. So far it was only
  checked with moonlight-qt's SDL dummy audio driver.

## Known issues

- If a client disappears without quitting, the host stays silent until the
  session times out (`stream.timeout`, 60 s). It would be nicer to restore the
  default output sooner, e.g. when pings stop arriving.
- RADV reports `maxLevelIdc = 0`, so pixelforge writes level 1.0 into every
  SPS. `video/level.rs` patches the level on key frames. This should be
  reported to Mesa.
- Hybrid GPUs: pixelforge picks the first device that can encode. Mesa usually
  lists the compositor's GPU first, and the shared-memory fallback covers the
  rest. The proper fix is to choose the Vulkan device by DRM render node
  (`VK_EXT_physical_device_drm` against the PipeWire buffer's device), which
  needs an API in pixelforge.

## Input (M7)

Goal: use the desktop from Moonlight with keyboard, mouse and scroll. Touch
would be nice but isn't required.

Done when you can type, click, scroll and drag from Moonlight, no keys stay
stuck after a disconnect, and desktops without RemoteDesktop still work
view-only. Rough estimate: 3 to 4 days.

- **Portal:** a single combined session. RemoteDesktop `select_devices`
  (keyboard, pointer, maybe touchscreen) and ScreenCast `select_sources`,
  then one `start`, then `ConnectToEIS`. `reis` drives the input connection
  on its own thread. If RemoteDesktop isn't available (wlroots) or the user
  doesn't grant control, luna stays view-only. Old restore tokens won't match
  the new session type, so the picker will show up once after upgrading.
- **Control stream:** the `InputData` arm currently drops packets. Instead it
  should decode them (bring back moonshine's input parsing and its Windows VK
  to evdev table) and send events to the input thread over a channel.
- **Events:** keyboard (evdev keycodes, so host and client layouts must
  match), relative motion, absolute position, buttons, and scrolling
  including high-resolution scroll. Touch is a stretch goal. Gamepad, pen and
  UTF-8 text events get counted and logged once.
- **Absolute coordinates:** client window, then undo the letterbox (the
  scaler's transform), then capture pixels, then the desktop's logical pixels
  (display scale), then the EIS region of the shared monitor, matched by the
  stream's `mapping_id` if Plasma sends one.
- **Stuck keys:** release everything still held when the session ends or the
  client disconnects.

### Open questions

1. **Absolute mouse on a shared window.** The portal doesn't say where the
   window is on screen. We could (a) only send relative motion for windows,
   which works with Moonlight's game mouse mode, (b) only allow input when a
   screen is shared, or (c) assume the window is maximized. I lean towards
   (a), with full input for screens.
2. **Should input be on by default?** Probably yes, with `--view-only` to
   turn it off. That means any paired device can control the desktop.
3. **Does Plasma 6.6 remember the RemoteDesktop permission** with a restore
   token? If it doesn't, every start shows a dialog, and control should be
   opt-in (`--control`) instead.
4. **Gamepads** need uinput, which means a udev rule or the `input` group.
   That breaks the "no setup" idea. Leave them out, or add them later as
   opt-in?
5. **`mapping_id`:** does xdg-desktop-portal-kde set it on ScreenCast
   streams, so a monitor can be matched to its EIS region? If not, we have to
   guess from region size and position.
6. **Keyboard layouts:** EIS sends keycodes that go through the compositor's
   keymap. Is a host/client layout mismatch acceptable (Sunshine has the same
   limitation), or do we need keysym-based typing for UTF-8 text from phone
   keyboards?

## Testing setup

Each change gets tried against moonlight-qt from nixpkgs (it's in the dev
shell), which can be scripted:

```sh
moonlight pair <host> --pin 1234
moonlight stream <host> Desktop
moonlight quit <host>
```

The test machine runs Plasma 6.6.6 and PipeWire 1.6.6 on an RX 6700 XT (RADV
encodes H.264 and HEVC, and RDNA2 has no AV1 encoder). Streaming to the same
machine over loopback is fine for quick checks, but share a single window
rather than the screen, or you get a hall of mirrors.
