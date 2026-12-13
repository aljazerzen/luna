# Research notes

These are the notes I wrote before starting luna. They're kept for reference
and are out of date in places: the milestone numbers changed, and the order
ended up different (audio came before input).

Goal: a single binary. The user runs `luna`, picks a screen or window in the KDE
portal dialog, and types the Moonlight PIN once. Nothing else is configured.
Target: KDE Plasma 6 (Wayland) + PipeWire. Other portal desktops are a bonus.

## Research findings

| Thing | Status (Dec 2026) | Relevance |
|---|---|---|
| **hgaiser/moonshine** (Rust, BSD-2, v0.22) | Full GameStream host: pairing/TLS, serverinfo, RTSP/SDP, ENet control, encrypted input, RTP video + Reed-Solomon FEC, Opus audio, mDNS. Video via `pixelforge` (Vulkan Video, DMA-BUF in). | Protocol stack we can reuse. **It cannot mirror an existing desktop.** Each stream runs in its own headless compositor (`ferriscope`). Issue #168 was answered with "run a nested DE". |
| **Sunshine** (C++, GPL-3) | Stable since v2026.914: `portal` capture (xdg-desktop-portal) and `kwin` capture (zkde_screencast). Hardcodes `SOURCE_TYPE_MONITOR`, so it **cannot capture windows**. Input goes through uinput (udev rules, input group). Needs web-UI credentials, an apps list, and so on. | Baseline you can use today. It does not meet the "PIN + selection only" goal. |
| Local host | Plasma/KWin 6.6.6, PipeWire 1.6.6, ScreenCast portal v5 (types monitor/window/virtual), RemoteDesktop portal v2 (has `ConnectToEIS`), RX 6700 XT (RADV: Vulkan encode H.264/H.265, no AV1) | Everything the plan needs is present. |
| Rust crates | `ashpd` 0.14 (portals), `pipewire` 0.10, `reis` 0.7 (libei/EIS), `pixelforge` 0.15 | All maintained. |

## Approach: fork moonshine, swap the frame source and the input sink

The difficult part is the protocol: pairing crypto, RTSP quirks, FEC, the
Moonlight control stream, and reference-frame invalidation. moonshine already
has this in Rust under a permissive license. The changes we need are at clean
boundaries:

```
moonshine:  ferriscope compositor ──DMA-BUF──▶ pixelforge ─▶ packetizer/FEC ─▶ Moonlight
                    ▲ ferriscope seat events ◀── control stream (input)
luna:       portal ScreenCast ─PipeWire DMA-BUF─▶ [scale/letterbox] ─▶ pixelforge ─▶ (same)
                    ▲ portal RemoteDesktop → EIS (reis) ◀── control stream (input)
            PipeWire sink-monitor capture ─▶ Opus (same)
```

**Keep:** `tls`, `clients`, `webserver` (`/serverinfo`, `/pair`, `/applist`,
`/launch`, `/resume`, `/cancel`), `rtsp`, `session/stream/{video,audio,control}`,
packetizer, FEC, the Windows-VK→evdev keymap, and mDNS.
**Delete:** compositor/ferriscope, sandbox/bubblewrap, app scanners, web UI,
browser streaming, PyroWave, the pulse server, and virtual gamepads (gamepads
can be added later via uinput if wanted).

### Zero-config UX
- `luna` starts and checks for a saved restore token. If there is none, it opens
  one portal session (RemoteDesktop + ScreenCast). KDE shows a single dialog for
  "pick screen/window + allow input". `persist_mode=2` saves the token, so later
  starts open no dialog. `luna --reselect` forgets the token.
- The certificate and key are generated automatically in `~/.local/share/luna`.
  mDNS `_nvstream._tcp` advertising means Moonlight finds the host without
  typing an IP.
- Pairing: Moonlight shows a PIN. luna asks for it in the terminal (stdin) and in
  a KDE notification with inline reply. There is no web UI and no password.
- One app in the applist, "Desktop". Launch means stream the selected source.
- Optional: a systemd **user** unit for autostart. Bound to the graphical
  session; it can't work at the login screen, which is by design.

## Milestones and estimates (one experienced dev, focused)

| # | Milestone | Est. |
|---|---|---|
| M0 | Spike: `ashpd` combined RD+SC session on Plasma, PipeWire DMA-BUF negotiation (modifiers), dump frames; `reis` moves the mouse. Go/no-go. | 1–2 d |
| M1 | Fork moonshine, strip it, add a portal frame source feeding the existing pipeline. Stream a monitor at native res to Moonlight, client res = source res. | 3–5 d |
| M2 | Vulkan scale/letterbox pass (source to client resolution, handles window resizes without a new session). SHM/memfd fallback when no DMA-BUF. | 2–4 d |
| M3 | Input via EIS: keyboard, relative and absolute mouse, scroll (hi-res), maybe touch. | 2–3 d |
| M4 | Audio: PipeWire default-sink monitor to the existing Opus path; silence when idle. | 1–2 d |
| M5 | UX polish: restore token, PIN prompt/notification, mDNS, `--reselect`, user unit, Nix flake. | 2–3 d |
| M6 | Hardening: explicit/implicit sync, source loss (window closed, so the stream ends cleanly), reconnect/resume, GNOME/Hyprland smoke tests. | 3–5 d |

MVP (M0 to M4) in about 2 to 3 weeks, polished (M0 to M6) in 4 to 5. With
LLM help on a fork with clear boundaries it'll probably go faster. Either
way, M0 decides whether this is worth doing.

## Feasibility

I think it's likely to work, because every hard piece already exists. The protocol is in moonshine,
Plasma capture works (Sunshine's `portal` backend runs on KDE), the input
permission path is the portal's EIS, and the hardware encoder works on this GPU.

### Risks and mitigations
1. **DMA-BUF import, modifiers and sync (KWin to Vulkan).** This is the most likely
   time sink: tearing or garbage on some drivers (cf. moonshine #306, missing
   fence). Mitigations: offer only the modifiers the Vulkan import reports; use
   `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` for implicit sync; fall back to SHM.
2. **Absolute mouse for *window* capture.** The portal gives no window position on
   screen, so absolute coordinates can't be mapped reliably. For windows, use
   relative motion (Moonlight's default mouse mode works), or map through the EIS
   region when KWin exposes one. Monitor capture is not affected.
3. **Vulkan Video required.** RDNA2+/RTX/Arc only. Older GPUs would need a
   VAAPI/ffmpeg encoder backend, which is not free. RDNA2 has no AV1, so
   H.265/H.264 only.
4. **Scaling** is not in pixelforge. It needs a small blit/compute pass (M2).
   Until then, require client res = source res.
5. **Fork drift.** moonshine moves fast. Alternative: upstream a "desktop
   source" mode behind a feature flag, since the maintainer is open to desktop
   use cases (#168), and keep luna as a thin wrapper. Decide after M1.
6. **Firewall.** TCP 47984/47989/48010 and UDP 47998–48000/48010 must be open.
   That is the one thing that can't be zero-config (NixOS has the firewall on by
   default). Print a clear hint at startup.
7. First-time source selection needs someone at the host (portal dialog). This
   is acceptable and matches the stated UX.

### Other desktops
Any compositor with a ScreenCast portal gets video: GNOME, Hyprland/wlroots
(xdpw), COSMIC. Input works where RemoteDesktop+EIS exists (GNOME 45+, KDE
6.1+). xdpw has no RemoteDesktop, so view-only, or uinput later. X11 is out of
scope.

## Try Sunshine first
Sunshine ≥ v2026.914 with `capture = portal` (or `kwin`) and `encoder = vulkan`
gives monitor streaming on Plasma today. It costs web-UI setup, uinput
permissions, and no window capture. Worth 15 min as a latency/quality baseline
to compare luna against.
