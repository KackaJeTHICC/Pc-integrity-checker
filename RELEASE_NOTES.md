For Windows 11 (64-bit). **Download `pc-integrity-checker.exe`, start it and allow administrator rights.** Windows warns about an unknown publisher because the file is not signed. `pcic-cli.exe` is the command line version.

If the monitor is on, starting this version updates it.

## Fixed

- The readable log of a recording (`frames-*.txt`) kept the oldest entries and left out the newest. It now shows the seconds around the stall, or the last two minutes if nothing stalled.
- A step of the desktop was reported as stuck although only its end was missing in the recording.
- A screen whose refresh signal always stays on gets no orders from Windows. If its signal stops, the monitor now says so instead of calling it unclear.
- "Where it broke" names the drivers an order came through.

## Better

- The history of refresh signals reaches back several times further.
- The card's interrupts are counted for at least 2 seconds during a freeze.
