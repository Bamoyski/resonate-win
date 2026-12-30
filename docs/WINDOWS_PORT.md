# Resonate for Windows (`resonate-win`)

A Windows GUI port of [`caughtquick/resonate`](https://github.com/caughtquick/resonate) (MIT) for
two target devices. Since v0.3.0 it ships as a **single `Resonate.exe`** with no CLI and no
background service: the GUI process hosts the device manager itself.

| Device | Transport | Status |
| --- | --- | --- |
| **Bowers & Wilkins headphones** (Px7 S2e verified; Px7 S2, Px8, Px7 S3, Px8 S2/S3, Pi5–Pi8 model-aware) | BLE GATT RPC (WinRT via `bluest`) | Implemented: ANC, 2-band bass/treble or 5-band EQ depending on model, wear sensor + sensitivity, standby timer, action button, multipoint (BT only), battery/charging, audio-path detection |
| **Apple AirPods Pro 3** (also AirPods 1–4, Pro 1/2, Max) | Classic A2DP audio; BLE proximity advertisements for battery; AAP over L2CAP PSM `0x1001` | Classic discovery + audio-path tracking + per-bud/case battery, charging and in-ear state from the BLE beacon + Winsock AAP probe. The AAP control channel is **not usable on stock Windows user mode** (see below) |

Upstream protocol codecs (`protocols::bw`, `protocols::aap`, `protocols::apple_models`) are vendored
**verbatim** from upstream (MIT, Copyright (c) 2026 Abhijit Sipahimalani) and covered by the
included `LICENSE`. No GPL code from `ntpods`/`librepods` was used or linked.

## Build

```powershell
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
cargo test  --manifest-path resonate-win\Cargo.toml
cargo build --release --manifest-path resonate-win\Cargo.toml
# binary: resonate-win\target\release\Resonate.exe
```

Requires stable Rust (tested with 1.100.1, MSVC toolchain). The upstream Linux crate
(`resonate/`) is left untouched and still builds on Linux; this port is a separate crate that
reuses the pure protocol modules so the Linux build is not disturbed.

## Usage

Double-click `Resonate.exe` (or the **Resonate** desktop shortcut). The app hosts the device
manager in-process, connects to the Px7 S2e (BLE), and refreshes the dashboard every 700 ms:

* Device card: model, audio path badge (`Wired · USB-C`, `Wireless · Bluetooth`, ...), WASAPI mix format, battery ring + charging, Disconnect/Refresh/Scan.
* Listening mode: Off / Noise Cancellation / Transparency (confirmed by read-back before the button changes).
* Tone controls: Bass and Treble sliders in 0.5 dB steps (−6…+6 dB), **live** — no Apply button. Releasing the slider (or pausing 350 ms after a keyboard step) sends only the band(s) that changed, one request in flight at a time (extra moves coalesce to the latest value), and the read-back-confirmed values are shown underneath. Reset to flat also goes through read-back. Sending every drag frame is deliberately avoided: that would flood the BLE request channel, trigger firmware busy/error-3 retries, and potentially wear flash if the headphone persists tone settings. If a write is rejected the sliders snap back to the confirmed values. For 5-band models (`five_band`) this card is replaced by a **5-band equalizer** card with five sliders, Apply and Reset to flat.
* Wear detection card: a plain On/Off choice with a live explanation (“Pauses when you take them off · resumes when you put them on”, or the warning when off), sensitivity as Low / Normal / High with a one-line description of the selected level, and a “Headphones confirm: …” line. Generated from read-back state.
* Standby timer: Never / 15 min / 30 min / 1 h / 2 h.
* Action button: ANC / Listening mode or Voice assistant.
* Multipoint: shown only on wireless audio paths; hidden with an explanation on wired USB-C/analog.
* Name: local alias reset.
* Device scanner with Connect buttons.
* AirPods sessions show an "audio-only" panel with per-bud/case battery and in-ear state (from Apple's BLE beacon) and explain the AAP limitation.

Settings persist in `%APPDATA%\resonate\settings.json`.

## Architecture

```
Resonate.exe (eframe GUI, gui_main.rs)
        │  in-process dispatch (ipc::Request/Response envelope)
        ▼
manager.rs (DeviceManager) ── tick loop: telemetry, notifications, audio path
        │
        ├──────────────────────────────┬──────────────────────────────┐
        ▼                              ▼                              ▼
transport::bw_gatt (bluest/WinRT)   transport::l2cap (Winsock)   audio.rs (registry)
B&W GATT chars: request/response     AAP PSM 0x1001 probe         MMDevices render endpoints
transport::bt_classic (Win32 BT API) transport::apple_ble (BLE)   USB enum tree
Classic AirPods discovery            Apple proximity battery/ear
        │
        ▼
protocols::bw (verbatim upstream codec)
```

* **In-process manager** replaces upstream D-Bus (`org.headbridge.Manager`) *and* the interim
  named-pipe daemon: the GUI calls `DeviceManager::dispatch` directly with the same
  request/response envelope (`status`, `anc`, `eq`, `wear-sensor`, `standby`, `button`,
  `multipoint`, ...).
* **BLE transport** (`src/transport/bw_gatt.rs`) uses `bluest` (WinRT GATT). Responses are matched
  to waiters per `(namespace, id)`; unsolicited notifications update state on each manager tick.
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
6. **Battery/charging/ANC reads** — telemetry refreshes every 5 s (manager tick), plus on connect.

## AirPods Pro 3: AAP status and the honest limitation

AirPods control (ANC modes, transparency, adaptive, ear detection, conversation awareness, one-bud
ANC, chime volume, adaptive volume, microphone selection, hardware rename) uses the Apple Accessory
Protocol over raw L2CAP PSM `0x1001` framed as upstream `protocols::aap` documents. On Windows:

* **Discovery** uses the Win32 Bluetooth API (`transport::bt_classic`) to enumerate connected
  Classic (BR/EDR) audio devices. AirPods pair over Classic A2DP and stop advertising a named BLE
  beacon once connected, so a BLE-only scan never finds them. The BR/EDR address is used for the
  AAP probe, and the Apple `VID 0x004C`/`PID` stored for the pairing (e.g. `0x2027` = AirPods Pro 3)
  identifies the model.
* **Battery, charging and in-ear state** are decoded from Apple's BLE proximity-pairing
  advertisement (manufacturer data `0x004C`, TLV `0x07`, length `0x19`; cleartext prefix only) in
  `transport::apple_ble`. This is read-only BLE scanning and works on stock Windows while audio
  runs over Classic A2DP. The paired model id selects the matching advertisement (strongest RSSI
  wins) and the state refreshes every 5 s while the AirPods session is active. Nibbles are 10 %
  steps, so battery is approximate; a closed case stops advertising and "case unknown" is normal.
* **Winsock limitation:** `AF_BTH` exposes RFCOMM (`SOCK_STREAM`, `BTHPROTO_RFCOMM`); raw L2CAP
  PSMs are not available to user-mode sockets. Projects that provide full AirPods control on
  Windows (`ntpods`) do so with a test-signed kernel driver, which also requires Test Mode and
  Secure Boot off. That project is GPL-3.0 and was **not** used as code here.
* This port therefore performs a **real probe** (Winsock socket `AF_BTH`/`SOCK_STREAM`/
  `BTHPROTO_L2CAP` to PSM `0x1001`) on the Classic address when an AirPods device is selected. The
  app reports the resulting Winsock error (e.g. `10043 WSAESOCKTNOSUPPORT`, `10047 WSAEAFNOSUPPORT`
  or `10050 WSAENETDOWN`) and marks the session `connected (audio only; AAP unavailable)`.
* Bluetooth A2DP audio works normally through Windows; device discovery, connect, status,
  audio-path detection and the auto-pause coordinator integration are present. AAP controls
  return a clear error naming this limitation rather than pretending to succeed.
* The pure AAP helpers (`aap_bootstrap_frames`, handshake/features/subscribe frames, setting
  encoders, battery/in-ear parsers) are compiled and unit-tested, ready for a driver-backed
  channel or a future user-mode transport. `protocols::apple_models` includes AirPods Pro 3 model
  identification.

## Verification status

Verified in this repository (automated, no headphone required):

* `cargo test`: 68 tests pass — upstream B&W/AAP/apple_models codec tests, auto-pause state
  machine tests, ANC wire-0 refusal and profile tests, model-class resolution tests, 5-band command
  block tests, tone-argument planner tests, standby parsing, mix-format parsing, BT address parsing,
  Apple proximity advertisement parsing, Classic address normalization, feedback/issue URL tests,
  IPC JSON round-trip.
* `cargo build`: the single GUI binary builds on Windows MSVC.
* Manual smoke test on this machine (no headphone attached): `Resonate.exe` launches standalone,
  hosts the device manager in-process, shows the guided welcome screen and responds to window
  events; the wired USB-C audio path is detected from the registry without any Bluetooth radio.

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
| 9 | AirPods Pro 3 connected to Windows over Classic A2DP | Discovered via Win32 Classic enumeration (verified with real AirPods Pro 3: `F8:D3:F0:B1:97:29`); session `Apple · audio only`, `bt_a2dp`, battery left/right from the BLE beacon, in-ear true; Winsock probe error reported; AAP controls unavailable |

## Layout

```
resonate-win/
├── Cargo.toml
├── LICENSE                      (MIT, upstream copyright)
├── docs/WINDOWS_PORT.md         (this file)
├── docs/screenshots/            (GUI previews)
└── src/
    ├── gui_main.rs              the whole app: eframe GUI + in-process worker
    ├── lib.rs
    ├── ipc.rs                   Request/Response envelope (no transport any more)
    ├── manager.rs               B&W control, AirPods probe, command dispatch, tick loop
    ├── bw_models.rs             B&W model classes, ANC/EQ safety rules, EQ planner
    ├── state.rs                 ResonateState + JSON shape (+ audioPath/audioDetail)
    ├── audio.rs                 audio-path detection, mix format, AutoPauseCoordinator, media keys
    ├── settings.rs              %APPDATA%\resonate\settings.json
    ├── protocols/               vendored verbatim: bw.rs, aap.rs, apple_models.rs, mod.rs
    └── transport/
        ├── bw_gatt.rs           bluest/WinRT BLE GATT client (+ Classic Apple merge in scan)
        ├── bt_classic.rs        Win32 Classic Bluetooth audio device enumeration, Apple PID lookup
        ├── apple_ble.rs         Apple BLE proximity-pairing parser (battery/ear/model)
        ├── l2cap.rs             Winsock AAP probe + bootstrap frames
        └── mod.rs
```
