# PC Integrity Checker

Tests a PC for real instead of asking its parts how they feel. Windows 11 first; the shared tests already run on Linux, and Debian support is planned.

## What it tests

| Part | How |
|---|---|
| RAM | Writes and re-reads patterns over all memory it can claim: address lines, moving inversions, random data, block moves, neighbour disturbance, bit fade |
| Drives | Reads every sector around the cache, narrows errors down to single sectors, finds slow spots, compares health data before and after |
| Free space | Optional: writes known data, reads it back, compares every byte, deletes it |
| CPU | Known-answer math (integer, divide, AVX2, AVX-512, AES, cache) on all cores, in pulses, and on one core at a time |
| Graphics | Video memory patterns, sustained compute with checked answers, PCIe transfers both ways |
| Power supply | CPU, RAM, graphics and drives loaded together |
| PCIe and devices | Link width and speed, broken devices, missing drivers, logged PCIe errors |
| Windows | System files, component store, file systems, 90 days of crash and hardware error history, failed services, security settings |
| Updates | Windows Update, drivers from Windows Update, NVIDIA driver version, winget |
| Others | Battery wear, network loss and link speed, clock, screen refresh rate, screen, speaker and keyboard tests |

If the PC crashes during a test, the next start says which test it died in.

## Safety

- No check writes to a drive directly. The free-space test creates files in its own folder and deletes them.
- Nothing is installed, repaired or changed. The app tells you what to do and leaves it to you.
- A load test can crash a PC that is already unstable. Save your work first.
- Network use: pings to your router and 1.1.1.1, a request to www.microsoft.com for the time, Windows Update, winget, and NVIDIA's driver lookup if you have an NVIDIA card. No report is ever sent anywhere.

## What it can't test

See the Limits page in the app. In short: RAM in use by Windows, power supply voltages, CPU temperature, and what PCIe cards other than graphics cards actually do.

## Build

Needs [Rust](https://rustup.rs) 1.89 or newer.

```
cargo build --release
```

`pc-integrity-checker.exe` is the window and asks for administrator rights. `pcic-cli.exe` is the command line version; see `pcic-cli --help`.

## Code layout

- `src/checks`: tests that work on any system
- `src/platform/win`, `src/platform/linux.rs`: everything specific to one system
- `src/engine.rs`, `src/journal.rs`: running checks and surviving crashes
- `src/bin`: the window and the command line version

To add a check, implement `engine::Check` and add it to `checks::all` or to the platform's `checks`.
