# resonate-win

Windows port of [Resonate](https://github.com/caughtquick/resonate) (MIT) — daemon + CLI + GUI for
**Bowers & Wilkins headphones** (wired USB-C / analog and Bluetooth, controlled over BLE GATT) and
**Apple AirPods Pro 3**.

New here? See [QUICKSTART.md](QUICKSTART.md) for the two-minute setup.

![Welcome screen](docs/screenshots/gui-welcome.png)
![Connected dashboard](docs/screenshots/gui-tone.png)

B&W support is **model-aware**: the headphone model is resolved from an explicit selector, the
advertised BLE name, or Windows audio/USB endpoint names, and the protocol class follows:

| Class | Models | ANC wire profile | EQ |
| --- | --- | --- | --- |
| `original_px8` | Px7 S2e, Px7 S2, Px8 (original) | off=1 / anc=2 / transparency=3; wire `0` never sent | 2-band bass/treble only; 5-band commands blocked |
| `five_band` | Px7 S3, Px8 S2, Px8 S3 | standard 0/1/2 | 5-band EQ (`0x04:0x29` set / `0x04:0x2A` read) |
| `in_ear` | Pi5, Pi6, Pi7, Pi8 | standard 0/1/2 | 2-band tone, no 5-band |

Unknown `LE_BWHP` devices fall back to the Px7 S2e-safe `original_px8` rules. Only the Px7 S2e has
been verified on real hardware so far; the other models use the same documented B&W RPC protocol
but are untested here.

```powershell
cargo test  --manifest-path resonate-win\Cargo.toml
cargo build --release --manifest-path resonate-win\Cargo.toml
# GUI (double-click):
resonate-win\target\release\resonate-gui.exe
# CLI:
resonate-win\target\release\resonate.exe status
```

Prebuilt Windows binaries (`resonate.exe`, `resonate-gui.exe`) are attached to the GitHub release;
local copies live in `dist/`. They need no Rust toolchain (the usual MSVC runtime is required).

The GUI (`resonate-gui.exe`) and CLI (`resonate.exe`) must sit side by side in the same folder.
The GUI starts the daemon itself and polls it over the named pipe; every control is confirmed by
read-back before the dashboard updates.

Verified on physical **Px7 S2e over USB-C** (wired, charging): the GUI connected automatically,
reported `Wired · USB-C audio`, `48000 Hz, 2 ch, 24 bit`, battery/charging, Transparency, Bass
+4.5 dB / Treble +1.5 dB, wear sensor Low, standby 15 min, action button ANC — while ANC
off/anc/transparency, EQ, wear-sensor and button/standby changes were each confirmed by read-back.

Full details, architecture, wired/wireless behaviour and the hardware verification matrix are in
[`docs/WINDOWS_PORT.md`](docs/WINDOWS_PORT.md).
