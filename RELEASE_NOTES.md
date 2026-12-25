For Windows 11 (64-bit). **Download `pc-integrity-checker.exe`, start it and allow administrator rights.** Windows warns about an unknown publisher because the file is not signed. `pcic-cli.exe` is the command line version.

## New checks

- Drive health is remembered. The next check says if bad sectors, media errors or cable errors grew since the last one, and how fast an SSD wears out.
- Graphics cards are watched during all graphics tests: temperature, power and heat limits. On NVIDIA cards also PCIe packets that had to be sent again, which exposes a bad seat or riser cable.
- USB 3 devices that run at USB 2 speed.
- Intel 13th and 14th generation desktop CPUs on microcode that lets them damage themselves, and Samsung 980 PRO and 990 PRO drives on firmware with known faults.
- The result of the Windows restart memory test shows up in the crash and error history.

## Fixed

- A slow spot on a drive could go unnoticed, because the drive answered the second read from its own cache.
- A drive that could not be read to the end, or returned errors in the speed test, could pass without a word.
- Stopping the surface read at the wrong moment could turn an unreadable spot into a mere warning.
- A restart by Windows Update during a long test counted as a crash.
- Badly broken RAM made the RAM test run almost forever. It now stops once there is no doubt.
- AMD and Intel Arc cards showed the link inside the card instead of the one to the mainboard.
- Laptops got a warning for using half the PCIe lanes, which is normal there.
- A flood of messages from one device in the Windows log could hide errors from others.
- The report is stored the moment a run ends, even if the window is minimised.
- "Save report" finds the Documents folder when OneDrive has moved it.
- Windows 11 26H1 and 26H2 are known.

## Not proven yet

The automatic tests run on a virtual machine without a real graphics card, drive health data, PCIe links or USB devices. Those parts have not run against real hardware there. If one of them shows something odd, please report it.

Save your work before a test. Load tests can crash a PC that is already unstable, which is the point.
