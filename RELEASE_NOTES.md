For Windows 11 (64-bit). **Download `pc-integrity-checker.exe`, start it and allow administrator rights.** Windows warns about an unknown publisher because the file is not signed. `pcic-cli.exe` is the command line version.

If the monitor is on, starting this version updates it.

## New

- The recording names the screen that holds everything up. If an output stops refreshing while a new picture waits for it, dwm.exe gets stuck and all screens stand still. The app now says which monitor that was, its refresh rate and its connection, and counts it over several freezes.
- Screens with no refresh signal at all are listed too.

## Fixed

- A long freeze was noted as over after about 21 seconds, because Windows stops answering the question the monitor asks. No answer no longer counts as recovered.

This comes from the first real freeze the monitor caught: one of three screens stopped, and the desktop waited 22 minutes for it.

## Not proven yet

The rule for naming a screen is built on one real recording. A stopped output says where it hangs, not why: driver, card, cable and monitor all remain possible.
