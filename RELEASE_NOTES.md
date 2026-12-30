For Windows 11 (64-bit). **Download `pc-integrity-checker.exe`, start it and allow administrator rights.** Windows warns about an unknown publisher because the file is not signed. `pcic-cli.exe` is the command line version.

If the monitor is on, starting this version updates it.

## New

- **You can tell that the monitor works.** It has an icon next to the clock. During a freeze you hear a sound after about 6 seconds, which means it is being recorded. Afterwards a message names the screen that held everything up. You never have to open the app during a freeze.
- The experiment that closes programs during a freeze now tries AMD's `AMDRSSrcExt.exe` first and alone. It is still off unless you tick it.

## Fixed

- A stalled screen was not named if it had been quiet for a moment before the freeze.
- A recording that a shutdown attempt cut off is now looked at when the monitor starts again.

## Not proven yet

The tests stop the desktop of a virtual machine on purpose. Naming a screen is built on two real recordings from one PC.
