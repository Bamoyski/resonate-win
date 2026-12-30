# resonate-win

Windows GUI port of [Resonate](https://github.com/caughtquick/resonate) (MIT) for
**Bowers & Wilkins headphones** (wired USB-C / analog and Bluetooth, controlled over BLE GATT)
and **Apple AirPods Pro 3**.

[![Downloads](https://img.shields.io/github/downloads/Bamoyski/resonate-win/total.svg)](https://github.com/Bamoyski/resonate-win/releases)
[![Latest release](https://img.shields.io/github/v/release/Bamoyski/resonate-win.svg)](https://github.com/Bamoyski/resonate-win/releases/latest)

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

**AirPods Pro 3** are discovered over Classic Bluetooth when they are connected to Windows. The
app shows the active audio path, per-bud/case battery, charging and in-ear state decoded from
Apple's BLE proximity advertisement, and runs the Windows auto-pause coordinator. ANC and listening
modes need the Apple Accessory Protocol, which stock Windows does not expose to user-mode programs
(see [docs/WINDOWS_PORT.md](docs/WINDOWS_PORT.md)); those controls remain unavailable.

## License

MIT — see [LICENSE](LICENSE). The upstream copyright (Resonate, and the HeadBridge notice it
derives from) is preserved, with the Windows port modifications added.

`Resonate.exe` statically links many crates; every license text is reproduced in
[THIRD-PARTY-LICENSES.md](THIRD-PARTY-LICENSES.md) (generated with
`tools/gen_third_party_licenses.ps1`, which also fails the build script if a non-permissive
license ever sneaks into the Windows dependency tree). The Segoe UI font is read from the
running Windows installation at runtime and is not redistributed.

## Security & VirusTotal

`Resonate.exe` is **unsigned**, so heuristic engines may flag it.

- SHA-256 (v0.3.6 build): `2183547559b9f7819a595cc6f738a99972dadc347d5a73129c18d46cbb5f8e83`
- VirusTotal report: [virustotal.com/gui/file/2183547559…5f8e83](https://www.virustotal.com/gui/file/2183547559b9f7819a595cc6f738a99972dadc347d5a73129c18d46cbb5f8e83)
- Result at the time of writing: **1 of 69 vendors** flagged it — only Trapmine, with the label
  `Suspicious.low.ml.score`. Microsoft, Kaspersky, BitDefender, ESET, Sophos, Trend Micro,
  Symantec, SentinelOne and the other 61 engines reported it clean.

**What "Trapmine" means on VirusTotal:** VirusTotal is an aggregator that runs one file
through dozens of independent engines. *Trapmine* is one of those engines, from the security
company of the same name. It is a machine-learning / static-heuristic detector, not a signature
of a specific malware family: it scores a file from its structure and code patterns. Unsigned,
freshly compiled executables are a classic trigger for heuristic engines (a Rust binary packs a
lot of runtime code into one file, which looks statistically unusual). A detection label from
such an engine is a confidence score, not proof of a virus.

How to judge a report like this:

1. Look at **how many engines** flagged the file out of the total, not just the first line.
2. Read the **detection names**: generic ML names (e.g. "ML.Attribute.HighConfidence") are
   typical false positives; a specific family name repeated across reputable engines is not.
3. **Verify the hash** matches the release you downloaded (above), and if you want certainty,
   build from source with `cargo build --release`.

## Compatibility

- **Windows 10 or 11, x64.** On ARM64 Windows (Snapdragon PCs, Surface Pro X) the x64 build runs through Windows' built-in x64 emulation.
- **No Visual C++ redistributable needed** — the C runtime is linked statically.
- **Graphics:** OpenGL 3.3+ is used when available (lowest memory, ~113 MB). In VMs, remote-desktop sessions or machines without OpenGL, the app automatically relaunches with the Direct3D 12 renderer (including the WARP software fallback), so it still opens.
- **Bluetooth:** any Bluetooth LE adapter for headphone control. Without one, wired-audio information still works.
- **No installer, no admin rights** — one exe you can run from any folder.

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
