# 10. The home folder stays on the server

**Decided:** an app on a PC works in the real home folder of its login, over the network. Nothing is copied
back and forth.

Before, each app had a folder of its own, which was copied to the PC and saved every 10 seconds. Two apps could
not share anything, large files took too long, and a crash lost the last seconds.

- Every call an app makes is done on the server's files. What was read stays in the memory of the PC while
  the file is unchanged. Small writes are collected for a moment and sent together.
- `fsync` only returns when the server has the data on its drive, so databases such as those of Firefox are safe.
- `~/.cache` is on the PC. Browsers write there all the time, and can make it again.
- An app is open on one PC at a time for each login. Most can't share their data between two copies that run.
- Locks only count on one PC.

**Games** are too large to read over the network each time. If [programs may be on the drive](09-storage.md), so
may what was read of them.

- A copy belongs to one state of a file: its number, size and both times. The server sets the time of the last change itself, so no
  program can hide one. A change makes another copy, and the old one goes when room is needed.
- While a file is open, the PC asks at most once a second whether it is still the same, as the kernel does for its own copy.
- A part is only kept if the file is the same after reading it, and hasn't changed for 40 seconds. The kernel can take 35 to notice
  what a program writes through a mapping.
- A file that is open for more than 5 seconds is fetched to its end, slowly enough that the game doesn't wait for it.
- Room for a file can be reserved, so a full drive is noticed before a long download and not after it.
- Writing always goes to the server.
