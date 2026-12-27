For Windows 11 (64-bit). **Download `pc-integrity-checker.exe`, start it and allow administrator rights.** Windows warns about an unknown publisher because the file is not signed. `pcic-cli.exe` is the command line version.

## New

- **Continue an unfinished run.** If you close the app, press Stop, or the PC crashes or restarts, the next start offers to go on. Finished checks are kept. The drive read goes on at the spot it had reached, so a big hard drive can be read over several evenings. Any other check that was only half done starts again.
- After a crash you can continue without the check that caused it. The crash stays in the final report.
- **Report for AI.** "Copy report for AI" on the Results page copies everything as text: every result, what usually fixes it, what an AI must ask you first, and how to test again. Paste it into any AI assistant. "Save report" also saves it as a file, and every run keeps one.
- Command line: `--resume` and `--ai FILE`.

Runs that were cut short in 0.3.0 or older can't be continued, because those versions did not store enough.

## Not proven yet

The automatic tests run on a virtual machine without a real graphics card, drive health data, PCIe links or USB devices. If one of those parts shows something odd, please report it.

Save your work before a test. Load tests can crash a PC that is already unstable, which is the point.
