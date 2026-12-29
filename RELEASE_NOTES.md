For Windows 11 (64-bit). **Download `pc-integrity-checker.exe`, start it and allow administrator rights.** Windows warns about an unknown publisher because the file is not signed. `pcic-cli.exe` is the command line version.

## New: the monitor records the graphics system

Turn on the monitor on the **Monitor** page, if you have not yet. If it already runs, starting this version updates it.

Windows now keeps the last minute or so of its graphics system in memory for the monitor: every picture that dwm.exe (it draws the desktop) and the programs hand over, and every signal of the graphics driver and the screens. When the picture freezes, when you press **Ctrl+Alt+F9** or when a shutdown is asked for, such as with the power button, it goes into a file. A second one follows after the picture is back.

The incident then says in plain lines who stopped and when: dwm.exe, one program, the driver, or one screen. If dwm.exe hung inside one step, it names the step. **Copy for AI** includes it. The files (`.etl`) open in Microsoft's Windows Performance Analyzer. The last 6 are kept.

It listens to Windows and touches no other program. It uses 48 MB of RAM while the monitor is on.

## Also

- The waiting state of the desktop is asked again for every incident that is more than 4 seconds apart.

## Not proven yet

The tests stop the desktop of a virtual machine on purpose and check that the recording is there. A virtual machine has no AMD or NVIDIA driver, so what the recording shows on real cards is only known after the first one from a real PC.
