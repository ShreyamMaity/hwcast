# Third-party notices

## PawnIO modules (embedded in hwcast.exe)

`hwcast.exe` embeds three unmodified, signed modules from
[PawnIO.Modules](https://github.com/namazso/PawnIO.Modules) release 0.2.11:
`LpcIO.bin`, `AMDFamily17.bin` and `IntelMSR.bin`. They are licensed under the GNU Lesser
General Public License v2.1; the full text is in
`LICENSES/PawnIO.Modules-LGPL-2.1.txt`. Their source code is available at
https://github.com/namazso/PawnIO.Modules. They are loaded at runtime into the
separately installed [PawnIO](https://pawnio.eu) driver, and you can swap them
for other builds by running `scripts/fetch-modules.ps1` and rebuilding.

## LibreHardwareMonitor (reference)

The Super I/O register layout, ITE chip channel counts, Ryzen temperature
decoding and Gigabyte board label tables were written by following
[LibreHardwareMonitor](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor)
(Mozilla Public License 2.0). No LibreHardwareMonitor code is distributed with
hwcast; it is credited here and in `src/superio.rs`, `src/cpu.rs` and
`src/board.rs`.

## gputaskman (reference)

The GPU process view (per-process memory and load from the Windows GPU performance
counters, runtime and model identification, GGUF size estimates and the rules for
asking local model servers for their status) follows the approach of
[gputaskman](https://github.com/shanselman/gputaskman) by Scott Hanselman (MIT
License). No gputaskman code is distributed with hwcast; it is credited here, in the
README and in `docs/gpu-processes.md`.

## Rust crates

| Crate | License |
|---|---|
| [nvml-wrapper](https://github.com/Cldfire/nvml-wrapper) | MIT OR Apache-2.0 |
| [serde_json](https://github.com/serde-rs/json) | MIT OR Apache-2.0 |
| [windows-sys](https://github.com/microsoft/windows-rs) | MIT OR Apache-2.0 |

Transitive dependencies are listed in `Cargo.lock`.
