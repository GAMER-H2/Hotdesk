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

**Open:** large data in the home folder, such as games of Steam, is read over the network each time the PC
has forgotten it. It may need a cache on the drive.
