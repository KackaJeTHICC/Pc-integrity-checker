First release, for Windows 11 (64-bit).

**Download `pc-integrity-checker.exe`, start it and allow administrator rights.** Windows warns about an unknown publisher because the file is not signed. `pcic-cli.exe` is the command line version.

## What works

27 checks: full drive surface read, RAM patterns, CPU and graphics calculations with checked answers, PCIe transfers, everything loaded at once, drivers, updates, Windows files, crash history, network, battery and more. If the PC crashes during a test, the next start says which test it died in.

## What has not been proven yet

The automatic tests run on a virtual Windows Server machine. It has no real graphics card, no SMART data, no PCIe links and no battery, so those parts have not run against real hardware yet. If one of them shows something odd, please report it.

## Before you start

Save your work. Load tests can crash a PC that is already unstable, which is the point. Drives are only read, unless you turn on the free-space write test, which uses its own files and deletes them.
