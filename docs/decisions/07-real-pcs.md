# 7. A session on the login screen, kept in memory

**Decided:** on a real PC, Hotdesk is one more session of its login screen. It runs as the user
who logs in, without a service or root, and keeps its working data in memory.

The PC keeps its own system, so trying Hotdesk risks nothing, and logging out leaves nothing
behind but the package and the key of the PC. After a power cut there is nothing to clean up.

The price is that programs are fetched again in every session, and have to fit in memory. That is
fine for apps on a wired network but not for large games, so [programs can be on the
drive](09-storage.md) if the user prefers that.
