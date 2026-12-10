# UnMixer

An audio mixer in the spirit of [jack_mixer](https://rdio.space/jackmixer/), written in
Rust, with a window and a text mode.

- **macOS**: built directly on CoreAudio — no JACK and no third-party virtual audio
  driver required.
- **Linux and FreeBSD**: a JACK client (JACK itself, or PipeWire through its JACK
  interface): see [Linux and FreeBSD](#linux-and-freebsd).

(UnMixer was called MacMixer while it only ran on macOS.)

## Features (macOS)

- **Input channels** with fader, balance, mute, solo, stereo meter with peak hold and a
  numeric peak value (click to reset, optional auto-reset).
- **Sources chosen from a menu**:
  - any CoreAudio input device (stereo pair or single mono channel);
  - any running application, captured directly with CoreAudio process taps.
    "Exclusive" (on by default) silences the app's own output so it is only heard
    through the mixer.
- **Output channels**, each with its own output device, fader, meter and mute.
  Every input channel can be sent to any combination of outputs.
- **Virtual devices**: with "Virtual device" ticked, an output channel is also published
  as an audio device named "UnMixer: <output name>" that any other application can
  select as its input. This uses UnMixer's own small audio driver; the devices exist
  only while UnMixer is running. They are stereo, 44.1 to 192 kHz: the rate can be set
  in UnMixer's settings, in Audio MIDI Setup or by the application using the device.
- **Coupled devices**: each virtual device is also published combined with the system
  output device, as "UnMixer: <output name> + <system output>" (an aggregate device).
  Applications that can only open one audio device (DAWs, plug-in hosts) use that one:
  the mixer signal arrives on its last two inputs, the speakers are its first outputs.
  Can be turned off in the settings.
- **Settings**: latency (device buffer size), virtual device sample rate and peak
  auto-reset time.
- Channels grow with the window height.
- The whole setup is saved automatically to
  `~/Library/Application Support/UnMixer/config.json`.

## Requirements (macOS)

- macOS 14.2 or later (process taps).
- A Rust toolchain (`cargo`) and the Xcode command line tools. `install.sh` offers to
  install them if they are missing.

## Install (macOS)

**With the installer**: download `UnMixer-<version>.pkg` from the
[releases](https://github.com/phijazz/unmixer/releases) and open it. It installs the
application and the virtual audio driver (Apple silicon only). The package is not signed
with an Apple developer certificate, so macOS refuses a plain double-click the first
time: right-click the file and choose Open, or allow it in System Settings → Privacy &
Security.

**From source**:

```sh
./install.sh
```

This builds a release binary, wraps it in `UnMixer.app`, ad-hoc signs it and copies it
to `/Applications`. It then offers to install the virtual audio driver into
`/Library/Audio/Plug-Ins/HAL` (administrator password required; the system audio
service restarts, so sound stops for a moment in all applications). The driver is
optional: without it everything works except the "Virtual device" option. On first use macOS asks for permission to use the microphone
(device inputs) and to capture audio from other applications.

To build the bundle without installing: `./bundle.sh` (result in `target/UnMixer.app`).
Run the app from the bundle rather than with `cargo run`: the permission prompts are
attached to the bundle.

`./package.sh` builds the graphical installer (`target/UnMixer-<version>.pkg`).

To uninstall the application, the command and the driver: `unmixer --uninstall`
(or `./uninstall.sh` from the sources). It asks whether to keep the saved setup.

## Linux and FreeBSD

There the mixer is a JACK client named `UnMixer`: every input channel has two input
ports, every output channel two output ports. The source menu lists the other clients'
ports and connects them; the output menu connects an output channel to the system
playback ports or to another client. Connections can also be made from any patchbay
(qpwgraph, QjackCtl, Carla…): UnMixer wires a channel when its source is chosen or
(re)appears, and leaves it alone afterwards.

The macOS-only features are absent: application capture (applications already are
clients that can be picked as sources), virtual devices (the output ports are visible
to every application), and the latency setting (it belongs to the audio server).

Packages:

- **Arch Linux** and derivatives: `cd packaging/arch && makepkg -si` builds and
  installs `unmixer-git` from the repository.
- **FreeBSD**: copy `packaging/freebsd/audio/unmixer` into the ports tree (or use it
  in place) and run `make install clean`.

Or by hand:

```sh
cargo build --release
target/release/unmixer          # window
target/release/unmixer --tui    # text mode
```

To uninstall: `sudo pacman -R unmixer-git` on Arch, `pkg delete unmixer` on FreeBSD.

Needed at run time: a JACK library — `pipewire-jack` with PipeWire, or `jack2`. The
configuration is kept in `~/.config/unmixer/config.json`.

Tested on Linux with PipeWire. The FreeBSD build has not been tried yet.

## Text mode

The same mixer runs in a terminal, with the same configuration file:

```sh
unmixer --tui
```

(On macOS the installers put the `unmixer` command in `/usr/local/bin`; it is the
program inside `UnMixer.app`.)

The display is refreshed ten times per second.

Arrows select a channel and move its level, `Enter` picks the source or the output
device, `m`/`s` mute and solo, `1`-`9` toggle the sends, `i`/`o` add channels, `,`
opens the settings and `?` lists every key. The mouse works too (click, wheel,
double click in a meter for 0 dB).

Run either the window or the text mode, not both at once: they would fight over the
virtual devices. macOS asks for the microphone and audio-capture permissions on behalf
of the terminal application.

## Layout

- `src/` — the application (`engine.rs` mixing and device I/O, `tap.rs` application
  capture, `vdev.rs` driver client, `mac.rs` the macOS
  backend, `jack.rs` the JACK/PipeWire backend, `main.rs` the window, `tui.rs` text mode).
- `driver/` — the virtual audio driver, a CoreAudio AudioServerPlugIn
  (`cargo test -p unmixer-driver` runs its tests).

## Not there yet

- MIDI control, pre-fader metering.
- Virtual devices are stereo only.

## License

BSD 2-Clause, see [LICENSE](LICENSE).
