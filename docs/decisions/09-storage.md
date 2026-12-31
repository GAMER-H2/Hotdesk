# 9. Programs and games on the drive of a PC, if the user wants

**Decided:** the user chooses for each PC whether programs are in memory, on the drive until they
log out, or on the drive for good. In memory is what counts until then.

- Only programs are meant, so the system of the server without the home folders. Nearly all of it is the same files
  that anyone can download.
- Games in the home folder count as programs, but nothing else there: only files of 128 KiB and more, in the folders where
  Steam, Prism Launcher and Bottles keep games, and in `~/Games`. See [10](10-home-folder.md).
- Two things that games make again and again are kept too: what shaders became for this graphics card, and the copy that
  Steam's container makes of its system for each start. The rest of `~/.cache` may be private, and stays in memory.
- They aren't encrypted. A user can't make an encrypted folder without `root`, or without another
  layer that every read of a game would pass through. It does show which apps were used.
- The PC keeps the choice itself, in `~/.config/hotdesk/storage`, because it needs it before it
  reaches the server.
- The cache takes all but a tenth of the drive, and never its last 5 GB. What was used longest ago
  goes first.
- What is removed at the end of a session is also removed at the start of the next one, in case of
  a power cut in between.
