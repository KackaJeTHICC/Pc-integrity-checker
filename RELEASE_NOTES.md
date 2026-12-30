For Windows 11 (64-bit). **Download `pc-integrity-checker.exe`, start it and allow administrator rights.** Windows warns about an unknown publisher because the file is not signed. `pcic-cli.exe` is the command line version.

If the monitor is on, starting this version updates it.

## New

- **The monitor looks for the exact step that fails in a freeze.** It records every order from Windows to the graphics driver to turn a screen's refresh signal on or off, and through which drivers the order came. It also records the raw signals, what each waiting picture waits for, and power changes. The incident then says "Where it broke": Windows, or the driver and card.
- After 7 seconds of a freeze it asks the card whether each output still runs, saves a snapshot of the Windows kernel, counts the card's interrupts, and asks each output for a new refresh signal. That last request can end the freeze.
- **Delete all logs** in the settings and its size. It asks once before it deletes.

## Fixed

- **Copy for AI** and **Copy report for AI** never reached the clipboard. The text stayed inside the app.

## Good to know

- The kernel snapshot takes a few gigabytes and can hold private data from memory. The app never sends it anywhere. The last two are kept, and only if 25 GB are free.
- The recordings now use about 96 MB of RAM instead of 48 MB.

## Not proven yet

None of the new questions was tried in a real freeze or on a real AMD card so far. The app can't look inside AMD's driver, so it may not tell a driver fault from a fault of the card.
