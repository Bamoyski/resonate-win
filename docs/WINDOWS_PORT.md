# Resonate for Windows (`resonate-win`)

A Windows port of [`caughtquick/resonate`](https://github.com/caughtquick/resonate) (MIT) for two
target devices:

| Device | Transport | Status |
| --- | --- | --- |
| **Bowers & Wilkins headphones** (Px7 S2e verified; Px7 S2, Px8, Px7 S3, Px8 S2/S3, Pi5–Pi8 model-aware) | BLE GATT RPC (WinRT via `bluest`) | Implemented: ANC, 2-band bass/treble or 5-band EQ depending on model, wear sensor + sensitivity, standby timer, action button, multipoint (BT only), battery/charging, audio-path detection |
| **Apple AirPods Pro 3** | A2DP audio; AAP over L2CAP PSM `0x1001` | Discovery + audio-path tracking + Winsock AAP probe. Control channel is **not usable on stock Windows user mode** (see below) |

Upstream protocol codecs (`protocols::bw`, `protocols::aap`, `protocols::apple_models`) are vendored
**verbatim** from upstream (MIT, Copyright (c) 2026 Abhijit Sipahimalani) and covered by the
included `LICENSE`. No GPL code from `ntpods`/`librepods` was used or linked.

## Build

```powershell
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
cargo test  --manifest-path resonate-win\Cargo.toml
cargo build --release --manifest-path resonate-win\Cargo.toml
# binary: resonate-win\target\release\resonate.exe
```

Requires stable Rust (tested with 1.100.1, MSVC toolchain). The upstream Linux crate
(`resonate/`) is left untouched and still builds on Linux; this port is a separate crate that
reuses the pure protocol modules so the Linux build is not disturbed.

## Usage

### GUI (`resonate-gui.exe`)

Double-click `resonate-win\target\release\resonate-gui.exe` (or the **Resonate** desktop shortcut).
It starts `resonate.exe daemon` automatically if needed, connects to the Px7 S2e (BLE), and shows a
dark dashboard that polls the daemon every 700 ms:

* Device card: model, audio path badge (`Wired · USB-C audio`, `Wireless · Bluetooth A2DP`, ...), WASAPI mix format, battery + charging, Disconnect/Refresh/Scan.
* Listening mode: Off / Noise Cancellation / Transparency (confirmed by read-back before the button changes).
* Tone controls: Bass and Treble sliders in 0.5 dB steps (−6…+6 dB), **live** — no Apply button. Releasing the slider (or pausing 350 ms after a keyboard step) sends only the band(s) that changed, one request in flight at a time (extra moves coalesce to the latest value), and the read-back-confirmed values are shown underneath. Reset to flat also goes through read-back. Sending every drag frame is deliberately avoided: that would flood the BLE request channel, trigger firmware busy/error-3 retries, and potentially wear flash if the headphone persists tone settings. If a write is rejected the sliders snap back to the confirmed values. For 5-band models (`five_band`) this card is replaced by a **5-band equalizer** card with five sliders, Apply and Reset to flat.
* Wear detection card: a plain On/Off choice with a live explanation (“Pauses when you take them off · resumes when you put them on”, or the warning when off), sensitivity as Low / Normal / High with a one-line description of the selected level, and a “Headphones confirm: …” line. Generated from read-back state.
* Standby timer: Never / 15 min / 30 min / 1 h / 2 h.
* Action button: ANC / Listening mode or Voice assistant.
* Multipoint: shown only on wireless audio paths; hidden with an explanation on wired USB-C/analog.
* Name: local alias reset.
* Device scanner with Connect buttons.
* AirPods sessions show an "audio only" panel explaining the AAP limitation.

The GUI and CLI share the same daemon, so changes made in either are reflected in the other.

### CLI (`resonate.exe`)

```powershell
$exe = "resonate-win\target\release\resonate.exe"
& $exe connect "Px7 S2e"     # opens/keeps the BLE GATT control session
& $exe status                # pretty JSON state (or: & $exe status --json)
& $exe battery
& $exe anc anc               # off | anc | transparency | toggle | get
& $exe eq "bass 2 treble -1" # dB in -6..+6 (wire tenths of dB, -60..+60); "flat" resets
& $exe wear-sensor on        # on | off | low | normal | high
& $exe standby 30m           # minutes, "30m", "1h", or "never"
& $exe button voice          # anc | voice
& $exe multipoint            # list; connect <target>; disconnect <target> (hidden on wired paths)
& $exe rename "My Px7"       # local alias only (Px7 S2e has no rename RPC)
& $exe devices               # BLE scan + connected devices
& $exe watch --format compact
& $exe daemon start|stop|restart|status|install|uninstall
```

The CLI auto-starts the background daemon (`resonate daemon`, owning the named pipe
`\\.\pipe\resonate`) if it is not running. `daemon install` writes a logon script into the user's
Startup folder; `daemon uninstall` removes it. Settings persist in
`%APPDATA%\resonate\settings.json`.

## Architecture

```
CLI (main.rs) ── line-delimited JSON over \\.\pipe\resonate ── daemon (ipc.rs + manager.rs)
                                                                  │
                    ┌─────────────────────────────────────────────┼──────────────────────────┐
                    ▼                                             ▼                          ▼
       transport::bw_gatt (bluest/WinRT)              transport::l2cap (Winsock probe)   audio.rs (registry)
       B&W GATT chars: request / response / notify     AAP PSM 0x1001 best-effort probe   MMDevices render endpoints
                    │                                                                      USB enum tree
                    ▼
       protocols::bw (verbatim upstream codec)
```

* **IPC** replaces upstream D-Bus (`org.headbridge.Manager`). Every D-Bus method maps 1:1 to a
  command name (`status`, `anc`, `eq`, `wear-sensor`, `standby`, `button`, `multipoint`, ...).
* **BLE transport** (`src/transport/bw_gatt.rs`) uses `bluest` (WinRT GATT). Responses are matched
  to waiters per `(namespace, id)`; unsolicited notifications update state on each daemon tick.
* **Audio path** (`src/audio.rs`) is independent of BLE control. It reads
  `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render\*` (DeviceState,
  friendly name, `WAVEFORMATEX` from `PKEY_AudioEngine_DeviceFormat`) and scans the USB enum tree.
  The model is `AudioPath { BtA2dp, UsbAudio, Analog, Disconnected }`.

## Wired vs. wireless (Px7 S2e)

| Audio path | How detected | BLE control | Multipoint | Reported mix format |
| --- | --- | --- | --- | --- |
| `bt_a2dp` | active render endpoint matching the model name, or a connected session with no matching endpoint | yes | available | endpoint format if matched |
| `usb_audio` | matching USB device in `HKLM\SYSTEM\CurrentControlSet\Enum\USB` (`FriendlyName`/`DeviceDesc`/`Mfg` contains the model token) | **intended yes** — transport is independent; *unverified on hardware* | hidden/rejected (`Multipoint is hidden on wired audio paths`) | parsed from the endpoint's `{f19f064d-082c-4e27-bc73-6882a1bb8e4c},0` DWORD format (sample rate/channels/bits) |
| `analog` (3.5 mm) | **not detectable on Windows**: the Px7 S2e is passive on the 3.5 mm cable, radio off, BLE down. Reported as `disconnected` with an explanatory `audioDetail` | no (headphone unpowered) | n/a | n/a |
| `disconnected` | none of the above | no | n/a | n/a |

Notes:

* Because USB-C audio keeps the headphone powered, the design keeps the BLE GATT control session up
  while audio flows over USB. This is implemented (BLE transport has no audio-path dependency) but
  **has not yet been verified against physical Px7 S2e hardware**; the test matrix below records
  what must be checked.
* `audioDetail` for USB includes the WASAPI shared-mode mix format string, e.g.
  `48000 Hz, 2 ch, 16 bit (...)`. If the headphone is connected over USB but Windows has not yet
  activated the endpoint, the path is still `usb_audio` with a note, so the CLI can prompt the user.
* Multipoint is hidden in the sense that both `multipoint` commands are rejected while the path is
  `usb_audio` or `analog`; switch to Bluetooth to manage it.

## Model-aware B&W support

The B&W model is resolved from hints, in priority order: an explicit user selector naming a model
(`connect "Px7 S3"`), the advertised BLE name, the Windows audio endpoint / USB descriptor names,
then the Px7 S2e-safe fallback. `LE_BWHP` alone is treated as generic and never pins a model.
`src/bw_models.rs` owns the class rules:

| Class | Models | ANC wire profile | EQ | Safety |
| --- | --- | --- | --- | --- |
| `original_px8` | Px7 S2e, Px7 S2, Px8 (original), unknown/generic `LE_BWHP` | off=1, anc=2, transparency=3 | 2-band bass/treble (`0x04:0x17–0x1A`) | wire `0` refused; 5-band commands `0x04:0x29–0x2C` blocked |
| `five_band` | Px7 S3, Px8 S2, Px8 S3 | standard off=0, anc=1, transparency=2 | 5-band EQ (`0x04:0x29` set, `0x04:0x2A` read) | ANC error-6 fallback may switch profile |
| `in_ear` | Pi5, Pi6, Pi7, Pi8 | standard 0/1/2 | 2-band tone | no 5-band |

Every setter is still confirmed by read-back. The GUI shows a 5-band equalizer card for
`five_band` models and the live 2-band tone card otherwise. Only the Px7 S2e has been verified on
physical hardware; other models follow the same documented RPC protocol but are untested here.

Without a Bluetooth radio the BLE control channel is unavailable: BLE commands fail within about
3 seconds with `Bluetooth radio unavailable` instead of hanging, while the wired USB-C audio path
is still detected from the Windows registry and shown (`audioPath: usb_audio`, mix format, sink).

## Px7 S2e safety rules (enforced in code and tests)

1. **ANC wire profile** — Px7 S2e uses the `OriginalPx8` profile (`off=1`, `anc=2`,
   `transparency=3`). `anc_wire_is_allowed()` refuses wire `0` for Px7 S2e/S2 regardless of the
   selected profile, and the error-6 profile flip is disabled for Px7 S2e so a rejected command can
   never be retried with wire `0`.
2. **No 5-band EQ** — Px7 S2e has 2-band bass/treble only. `is_forbidden_5band_command()` blocks
   `0x04:0x29`, `0x04:0x2A`, `0x04:0x2B`, `0x04:0x2C` at the transport entry point, and
   `plan_tone_args()` rejects 3–5 numeric token inputs. Every setter confirms with a read-back
   (`BASS_GET 0x04:0x18`, `TREBLE_GET 0x04:0x1A`, `ANC_GET 0x03:0x01`, `WEAR_GET 0x0A:0x01`,
   `WEAR_SENSITIVITY_GET 0x0A:0x03`, `SLEEP_GET 0x02:0x06`, `BUTTON_GET 0x08:0x2B`) after 250 ms,
   retrying read-back on device error `3` up to two extra times.
3. **Wear sensor busy window** — if the first read-back after `WEAR_SET`/`WEAR_SENSITIVITY_SET`
   disagrees or returns error, one extra GET is issued after another 250 ms.
4. **Auto-pause does not double-fire** — the Px7 S2e firmware pauses/resumes on its own wear
   sensor. `auto-pause on` for B&W is accepted but reports `firmwareManaged: true` and keeps the
   Windows media-key coordinator disabled. Only Apple sessions can enable the coordinator (ported
   pure state machine: 400 ms debounce, 10-minute resume window, generation counter).
5. **Multipoint timing** — after `PAIRED_DEVICE_CONNECT`/`DISCONNECT` the list is re-queried after
   300 ms; list results are cached for 15 s unless forced.
6. **Battery/charging/ANC reads** — telemetry refreshes every 5 s (daemon tick), plus on connect.

## AirPods Pro 3: AAP status and the honest limitation

AirPods control (ANC modes, transparency, adaptive, battery per bud/case, ear detection, conversation
awareness, one-bud ANC, chime volume, adaptive volume, microphone selection, hardware rename) uses
the Apple Accessory Protocol over raw L2CAP PSM `0x1001` framed as upstream `protocols::aap`
documents. On Windows:

* Winsock `AF_BTH` exposes RFCOMM (`SOCK_STREAM`, `BTHPROTO_RFCOMM`); raw L2CAP PSMs are not
  available to user-mode sockets. Projects that provide full AirPods control on Windows
  (`ntpods`) do so with a test-signed kernel driver, which also requires Test Mode and Secure Boot
  off. That project is GPL-3.0 and was **not** used as code here.
* This port therefore performs a **real probe** (Winsock socket `AF_BTH`/`SOCK_STREAM`/
  `BTHPROTO_L2CAP` to PSM `0x1001`) when an AirPods device is selected. The daemon reports the
  resulting Winsock error verbatim (e.g. `10043 WSAESOCKTNOSUPPORT` or `10047 WSAEAFNOSUPPORT`)
  and marks the session `connected (audio only; AAP unavailable)`.
* Bluetooth A2DP audio works normally through Windows; `devices`, `connect`, `status`,
  `watch`, audio-path detection and the auto-pause coordinator integration are present. AAP
  controls return a clear error naming this limitation rather than pretending to succeed.
* The pure AAP helpers (`aap_bootstrap_frames`, handshake/features/subscribe frames, setting
  encoders, battery/in-ear parsers) are compiled and unit-tested, ready for a driver-backed
  channel or a future user-mode transport. `protocols::apple_models` includes AirPods Pro 3 model
  identification.

## Verification status

Verified in this repository (automated, no headphone required):

* `cargo test`: 56 tests pass — upstream B&W/AAP/apple_models codec tests, auto-pause state
  machine tests, ANC wire-0 refusal and profile tests, model-class resolution tests, 5-band command
  block tests, tone-argument planner tests, standby parsing, mix-format parsing, BT address parsing,
  IPC JSON round-trip.
* `cargo build`: debug and release binaries build on Windows MSVC.
* Manual smoke test on this machine (no headphone attached): `daemon start`, `daemon status`,
  `status`, `anc anc` (correct "no session" failure), `devices` (no devices found), `daemon stop`,
  `daemon status` — all through the real named pipe.

Not yet verified (needs physical hardware):

| # | Scenario | Expected |
| --- | --- | --- |
| 1 | Px7 S2e paired in Windows, BLE GATT session opens | `connect` succeeds, telemetry populates |
| 2 | ANC off/anc/transparency | Read-back confirms 1/2/3; no wire 0 on the air |
| 3 | `eq "bass 2 treble -1"`, `eq flat` | Only `0x04:0x17–0x1A` on the air, values confirmed |
| 4 | Wear sensor off/on and low/normal/high | Busy-window retry confirms state |
| 5 | Standby + action button remap | Confirmed by read-back |
| 6 | Bluetooth multipoint list/connect/disconnect | List renders; 300 ms re-query |
| 7 | USB-C audio to PC | `audioPath=usb_audio`, mix format text present, BLE GATT session remains usable (ANC/EQ setters still confirm) |
| 8 | 3.5 mm analog cable | Radio off; reported as `disconnected` with analog explanation (no false BLE state) |
| 9 | AirPods Pro 3 | A2DP audio + audio path; `connect` prints exact Winsock probe error; AAP controls unavailable |

## Layout

```
resonate-win/
├── Cargo.toml
├── LICENSE                      (MIT, upstream copyright)
├── docs/WINDOWS_PORT.md         (this file)
└── src/
    ├── main.rs                  CLI + daemon lifecycle
    ├── lib.rs
    ├── ipc.rs                   named-pipe JSON-lines server/client
    ├── manager.rs               B&W control, AirPods probe, command dispatch
    ├── bw_models.rs             B&W model classes, ANC/EQ safety rules, EQ planner
    ├── state.rs                 ResonateState + JSON shape (+ audioPath/audioDetail)
    ├── audio.rs                 audio-path detection, mix format, AutoPauseCoordinator, media keys
    ├── settings.rs              %APPDATA%\resonate\settings.json
    ├── cli.rs                   clap surface (from upstream)
    ├── protocols/               vendored verbatim: bw.rs, aap.rs, apple_models.rs, mod.rs
    └── transport/
        ├── bw_gatt.rs           bluest/WinRT BLE GATT client
        ├── l2cap.rs             Winsock AAP probe + bootstrap frames
        └── mod.rs
```
