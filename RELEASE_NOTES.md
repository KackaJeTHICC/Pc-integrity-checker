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

## New: it finds the culprit during a freeze

Tick **Find the culprit during a freeze** on the Monitor page. If the desktop stays frozen for 8 seconds, the monitor closes background programs one by one, 4 seconds apart, until the picture is back, and names the one that did it. Give it about a minute before you press the power button. You can change the list. It never closes the program in front or Windows itself. Closed programs lose what was not saved, so this is off until you tick it.

This works only if Windows itself stops drawing. If the picture gets lost later, in the graphics driver or card, the monitor can't see that by itself, so press Ctrl+Alt+F9.

## Not proven yet

The automatic tests run on a virtual machine. There the desktop is stopped on purpose, and the monitor has to notice and name the program that was made the culprit. A real freeze like yours can't be produced there, so your first freeze is the first real test.
