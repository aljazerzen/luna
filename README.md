# luna

luna streams a screen or a single window of your Wayland desktop to
[Moonlight](https://moonlight-stream.org/). You pick what to share, type in
the PIN Moonlight shows you, and that's it. No config file, no web UI.

You get video, plus the desktop's sound if you share a whole screen. Input
from the client isn't supported yet, so for now it's view-only.

## Requirements

- A Wayland desktop with PipeWire and the xdg-desktop-portal ScreenCast
  portal. I develop it on KDE Plasma 6. GNOME and wlroots-based desktops
  should work, but I haven't tried them.
- A GPU that can encode with Vulkan Video: AMD RDNA2 or newer, NVIDIA RTX, or
  Intel Arc. H.264 and HEVC work, and AV1 if your GPU supports it.
- Moonlight 6 or newer on the client.

## Usage

```sh
nix run github:aljazerzen/luna
```

Or build it yourself, see [Compile from source](#compile-from-source).

1. On the first start, a dialog asks which screen or window to share. luna
   remembers your choice, and `luna --reselect` brings the dialog back.
   Plasma recognises windows by app and title, so if a window's title keeps
   changing (say, a browser tab playing music), you may get asked again.
   Screens are always recognised.
2. In Moonlight, pick this computer (or add it by IP address) and pair. Type
   the PIN into the terminal, or reply to the notification luna shows.
3. Start **Desktop**.

The stream uses whatever resolution you set in Moonlight. If the shared
window has a different size or aspect ratio, it gets scaled to fit with black
bars around it. You can resize the window while streaming.

When you share a screen, the desktop's sound comes along in the channel
layout you picked in Moonlight (stereo, 5.1 or 7.1). Unless "Play audio on
host" is turned on in Moonlight, the computer itself goes quiet during the
stream. luna does this by adding an output called "Moonlight (luna)", making
it the default, and switching back when the stream ends. Shared windows have
no sound, since there's no way to tell which sounds belong to the window.

If Moonlight can't connect, your firewall probably needs these ports open:
TCP 47984, 47989 and 48010, and UDP 47998 to 48000. On NixOS:

```nix
networking.firewall = {
  allowedTCPPorts = [ 47984 47989 48010 ];
  allowedUDPPortRanges = [ { from = 47998; to = 48000; } ];
};
```

luna exits when the shared window is closed, or when you stop sharing from
the desktop's screen-sharing indicator.

### Options

| Option | Description |
|---|---|
| `--reselect` | Forget the saved screen or window and show the picker again. |
| `--unpair-all` | Forget all paired devices. |
| `--name <NAME>` | Name shown in Moonlight. Defaults to the hostname. |
| `--address <ADDR>` | Address to listen on. Use `::` for both IPv4 and IPv6. |

Set `RUST_LOG=luna=debug` for verbose logs.

### Starting with the desktop

The Nix package comes with a systemd user unit:

```sh
systemctl --user enable --now luna
```

When running as a service there's no terminal, so luna asks for the pairing
PIN in a notification instead. Plasma lets you type the reply right into it.

## Compile from source

You need:

- Rust 1.85 or newer (the crate uses edition 2024)
- a C compiler, `clang`/`libclang` (for bindgen), `cmake` and `pkg-config`
- development headers for PipeWire and Opus
- the Vulkan loader

On Debian or Ubuntu that's roughly:

```sh
sudo apt install build-essential clang libclang-dev cmake pkg-config \
  libpipewire-0.3-dev libopus-dev libvulkan1
```

On Fedora:

```sh
sudo dnf install gcc clang clang-devel cmake pkgconf-pkg-config \
  pipewire-devel opus-devel vulkan-loader
```

On Arch:

```sh
sudo pacman -S base-devel clang cmake pkgconf libpipewire opus vulkan-icd-loader
```

With Nix, `nix develop` (or direnv) gives you a shell with everything in it.

Then build and run:

```sh
cargo build --release
./target/release/luna
```

To run it as a service without Nix, copy `contrib/luna.service` to
`~/.config/systemd/user/`, replace `@bindir@` with the directory you put the
binary in, and enable it as shown above.

The compute shader in `shaders/scale.comp` ships precompiled as `scale.spv`.
You only need `glslc` if you change it:

```sh
glslc shaders/scale.comp -o shaders/scale.spv
```

## Where things are stored

All state lives in `~/.local/state/luna/`:

- `cert.pem`, `key.pem`: the host certificate. Paired devices identify the
  host by it.
- `clients.toml`: the host ID and the list of paired devices.
- `restore_token`: the saved screen or window choice.
- `audio_default`: exists only during a stream and holds the default output
  to switch back to. If luna crashes, it switches back on the next start.

## How it works

The portal hands luna a PipeWire stream of DMA-BUFs, and the GPU encodes
them in place with Vulkan Video via
[pixelforge](https://crates.io/crates/pixelforge). If the sizes don't match,
a compute shader scales the frame first. When DMA-BUFs aren't available, luna
falls back to shared memory. Sound is recorded from PipeWire and encoded to
Opus.

Everything on the GameStream side (pairing, RTSP, the control, video and
audio streams, FEC) comes from
[moonshine](https://github.com/hgaiser/moonshine). [PLAN.md](PLAN.md) has
what's still left to do.

## Troubleshooting

- **Moonlight can't connect.** Open the firewall ports listed above.
- **"TCP port 47989 is not available".** Another luna, Sunshine or Moonshine
  instance is already running.
- **Two GPUs.** luna encodes on the first GPU that supports Vulkan Video
  encoding. Mesa lists the GPU your desktop runs on first, so this is usually
  the right one. If not, pick one with `MESA_VK_DEVICE_SELECT=<vendor>:<device>`
  (get the IDs from `MESA_VK_DEVICE_SELECT=list vulkaninfo`). If the encoding
  GPU can't use the desktop's buffers, luna falls back to copying frames
  through shared memory on its own.

## Debugging

- `LUNA_DUMP=out.h265 luna` writes each session's encoded stream to a file.
- `LUNA_FORCE_SHM=1 luna` captures through shared memory instead of DMA-BUFs.
- `LUNA_TEST_IMPORT_FAILURE=1 luna` makes DMA-BUF imports fail on purpose, to
  test the shared-memory fallback. Set the client to the shared window's exact
  size so the frames take the zero-copy path.
- `cargo run --release --example portal_dump` records the capture to a file,
  no client needed.

## License

BSD-2-Clause. The GameStream protocol code is derived from moonshine,
Copyright (c) 2024 Hans Gaiser. See [LICENSE.moonshine](LICENSE.moonshine).

---

luna was written with the help of LLM coding models.
