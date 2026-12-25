For Windows 11 (64-bit). **Download `pc-integrity-checker.exe`, start it and allow administrator rights.** Windows warns about an unknown publisher because the file is not signed. `pcic-cli.exe` is the command line version.

## New

- All drives are read at the same time. The drive read now takes as long as your slowest drive, not as long as all of them added up.
- Drive temperature is watched during the read, with a warning if a drive gets too hot.
- CPU answers are compared with fixed, known values. Before, they were only compared between cores, so a mistake shared by all cores could slip through.
- Three more CPU tests: unpacking data, AVX2 integer math and the SHA unit. Unstable CPUs often fail at unpacking first.
- New check for program crashes. Many different programs crashing on bad memory access points at RAM or CPU.
- A warning before testing on battery.

## Fixed

- If the PC crashed within ten minutes of a normal restart, the crash was mistaken for that restart.
- A clock that was off by months gave no answer, because the secure connection failed first. It is now measured without one.
- winget could hang the whole run. It now gets three minutes.
- PCIe retries in the first second of a graphics test were not counted.

## Not proven yet

The automatic tests run on a virtual machine without a real graphics card, drive health data, PCIe links or USB devices. Those parts have not run against real hardware there. If one of them shows something odd, please report it.

Save your work before a test. Load tests can crash a PC that is already unstable, which is the point.
