For Windows 11 (64-bit). **Download `pc-integrity-checker.exe`, start it and allow administrator rights.** Windows warns about an unknown publisher because the file is not signed. `pcic-cli.exe` is the command line version.

## New: Monitor

For faults that come at random and leave no trace, such as a frozen picture. Turn it on on the new **Monitor** page. It then runs in the background from every sign-in on and takes a reading each second.

It records an incident when

- Windows stops drawing the desktop,
- a shutdown is asked for but the PC keeps running, which is what the power button does during some freezes,
- the whole PC stands still or goes down,
- you press **Ctrl+Alt+F9**. You hear a sound, even if the picture is frozen.

Each incident keeps the 90 seconds before it, what the desktop was waiting for, and which programs were gone once it was over. After a few incidents the page names programs that stand out. **Copy for AI** copies everything as text.

It records program names, not what you type or see, and keeps it on your PC for 30 days. It does not touch games. While a known anti-cheat program runs, it also skips the question what the desktop waits for. Turning it off removes it completely, except for the records.

## Not proven yet

The automatic tests run on a virtual machine. They show that the monitor starts, records and can be removed. A real frozen picture can't be produced there, so your first freeze is the first real test.
