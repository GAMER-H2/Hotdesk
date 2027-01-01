# 11. The overlay is part of the screen, not a window

**Decided:** Performance is drawn by Porthole above all windows, like the notices, and each PC has its own.

- A window would be covered by a game in full screen, or make it leave full screen. Nothing changes for the game
  this way, except that its pictures can't go to the screen without a copy while the overlay is above them.
- The server starts it, and only for logins with `sudo`. The PC measures itself only while it is open.
- Both ends read `/proc` and `/sys`, with no other programs. That needs no rights in the container.
- What is sent is counted where it is sent, so the names of files are known. Names are only looked up while someone looks.
- The log is in the home folder of whoever opened it, because that is where people find things, and belongs to them.
  It is CSV, for any spreadsheet.
- If the PC loses the server, the log goes on for a minute with empty cells for the PC, which shows when that was.
