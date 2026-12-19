# resonate-win

Windows GUI port of [Resonate](https://github.com/caughtquick/resonate) (MIT) for
**Bowers & Wilkins headphones** (wired USB-C / analog and Bluetooth, controlled over BLE GATT)
and **Apple AirPods Pro 3**.

One exe, no CLI and no background service: **`Resonate.exe`** is the whole app. Double-click it
and the in-process device manager handles everything. It also updates itself: it checks the latest
GitHub release on start and offers a one-click **Download & install**.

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

## Build

```powershell
cargo test  --manifest-path resonate-win\Cargo.toml
cargo build --release --manifest-path resonate-win\Cargo.toml
# single binary:
resonate-win\target\release\Resonate.exe
```

Prebuilt Windows binary is attached to the GitHub release; a local copy lives in `dist/`. It needs
no Rust toolchain (the usual MSVC runtime is required).

Full details, architecture, wired/wireless behaviour and the hardware verification matrix are in
[`docs/WINDOWS_PORT.md`](docs/WINDOWS_PORT.md).
