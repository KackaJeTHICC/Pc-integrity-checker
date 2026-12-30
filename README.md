# PC Integrity Checker

Tests a PC for real instead of asking its parts how they feel. Windows 11 first; the shared tests already run on Linux, and Debian support is planned.

## What it tests

| Part | How |
|---|---|
| RAM | Writes and re-reads patterns over all memory it can claim: address lines, moving inversions, random data, block moves, neighbour disturbance, bit fade |
| Drives | Reads every sector of all drives at the same time, around the cache, narrows errors down to single sectors, finds slow spots, compares health data before and after, and remembers it to show what got worse since the last check |
| Free space | Optional: writes known data, reads it back, compares every byte, deletes it |
| CPU | Known-answer math (integer, divide, unpacking, AVX2, AVX-512, AES, SHA, cache) on all cores, in pulses, and on one core at a time |
| Graphics | Video memory patterns, sustained compute with checked answers, PCIe transfers both ways. Watches heat, power limits and, on NVIDIA cards, PCIe retries |
| Power supply | CPU, RAM, graphics and drives loaded together |
| PCIe and devices | Link width and speed, broken devices, missing drivers, logged PCIe errors, USB 3 devices stuck at USB 2 speed |
| Windows | System files, component store, file systems, 90 days of crash and hardware error history, programs that crash, failed services, security settings |
| Updates | Windows Update, drivers from Windows Update, NVIDIA driver version, winget, CPU microcode and SSD firmware with known faults |
| Others | Battery wear, network loss and link speed, clock, screen refresh rate, screen, speaker and keyboard tests |

If the PC crashes during a test, the next start says which test it died in. A normal restart, such as one by Windows Update, is not counted as a crash.

While a run goes on, the app shows about how long the whole run still takes. It learns from earlier runs on the same PC, in `times.json` next to the reports folder.

A run that was stopped, closed or cut short can go on later. Finished checks are kept, the drive read goes on at the spot it had reached, and a check that was only half done starts again. After a crash you can also leave out the check that caused it.

## Monitor

Some faults show up at random and leave no trace, such as a frozen picture. The **Monitor** page turns on a background program that starts with every sign-in and takes a reading each second: whether Windows still draws the desktop, programs that hang, start or end, CPU, RAM, drives, graphics card, Windows errors, devices, screens and sleep. It writes an incident when

- the desktop stops being drawn,
- a shutdown is asked for but the PC keeps running, which is what the power button does during some freezes,
- the whole PC stands still or goes down,
- you press Ctrl+Alt+F9.

Each incident holds the 90 seconds before it, what the desktop was waiting for, and which programs were gone afterwards. It also notes in which order the secure screen opened, programs ended and the picture came back. After a few incidents the page names programs that stand out.

Windows also keeps the last minute or so of its graphics system in memory for the monitor: every picture that dwm.exe or a program hands over, and every signal of the driver and the screens. An incident writes it to a file, and the page says who stopped when. The file opens in Microsoft's Windows Performance Analyzer or GPUView.

It needs nothing from you during a freeze. An icon next to the clock shows that it runs, a sound after about 6 seconds says that a freeze is being recorded, and a message afterwards names the screen that held everything up.

To find out whose fault it is, it records every order from Windows to the graphics driver about the refresh signals, the signals themselves, and power changes. After 12 seconds it asks the card whether each output still runs, saves a snapshot of the Windows kernel (a few gigabytes, only with 25 GB free, stays on the PC), counts the card's interrupts and asks each output for a new refresh signal. **Delete all logs** in the settings removes everything the monitor recorded.

As an experiment that is off at first, the monitor can close the programs on a list one by one during a freeze until the picture is back. That gives a lead, not proof, and closed programs lose what was not saved. **Copy for AI** copies all of it as text.

## Use

1. Download `pc-integrity-checker.exe` from the [releases page](https://github.com/KackaJeTHICC/Pc-integrity-checker/releases), start it and allow administrator rights. Windows warns about an unknown publisher because the file is not signed.
2. Pick **Quick** for a first look or **Deep** for the real thing. Deep reads every sector of every drive, so let it run overnight.
3. Close other programs first. The less RAM they use, the more gets tested.
4. **Copy report for AI** copies everything as text, with instructions for an AI assistant: every result, what usually fixes it and how to test again. **Save report** puts a web page, a JSON file and that text in your Documents folder. Every run is also kept in `%LOCALAPPDATA%\PC Integrity Checker\reports`.

"No answer" means a check could not tell. It never counts as a pass.

## Safety

- No check writes to a drive directly. The free-space test creates files in its own folder and deletes them.
- Nothing is installed unless you turn on the monitor, which puts a copy of the app into `Program Files` and a task into the task scheduler. Turning it off removes both. It closes programs only if you allow that. It does not touch games, and reads no typing and no window contents.
- Nothing is repaired or changed. The app tells you what to do and leaves it to you.
- A load test can crash a PC that is already unstable. Save your work first.
- The report for AI names your parts, drivers, programs with updates or crashes, and device ids. Read it before you share it if that bothers you.
- Network use: pings to your router and 1.1.1.1, a request to www.msftconnecttest.com (or www.microsoft.com) for the time, Windows Update, winget, and NVIDIA's driver lookup if you have an NVIDIA card. No report is ever sent anywhere. Reports and drive history stay in `%LOCALAPPDATA%\PC Integrity Checker`.

## What it can't test

See the Limits page in the app. In short: RAM in use by Windows, power supply voltages, CPU temperature, and what PCIe cards other than graphics cards actually do.

## Build

Needs a current stable [Rust](https://rustup.rs). On Windows also the Visual Studio C++ build tools.

```
cargo build --release
cargo test --release
```

The programs end up in `target/release`. GitHub builds and tests every push on Windows. When the version in `Cargo.toml` has no release yet, a passing build publishes one, with the text of `RELEASE_NOTES.md`.

`pc-integrity-checker.exe` is the window and asks for administrator rights. `pcic-cli.exe` is the command line version; see `pcic-cli --help`.

## Code layout

- `src/checks`: tests that work on any system
- `src/platform/win`, `src/platform/linux.rs`: everything specific to one system
- `src/engine.rs`, `src/journal.rs`, `src/resume.rs`: running checks, surviving crashes and going on later
- `src/eta.rs`: how long a run takes
- `src/frames.rs`, `src/platform/win/trace.rs`: recording of the graphics system
- `src/monitor.rs`, `src/platform/win/watch.rs`: background monitoring
- `src/report.rs`, `src/ai.rs`: reports for people and for AI assistants
- `src/bin`: the window and the command line version

To add a check, implement `engine::Check` and add it to `checks::all` or to the platform's `checks`.
