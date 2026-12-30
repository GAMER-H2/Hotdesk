# 9. Programs on the drive of a PC, if the user wants

**Decided:** the user chooses for each PC whether programs are in memory, on the drive until they
log out, or on the drive for good. In memory is what counts until then.

- Only programs are meant. The files of the user, the data of apps, and even the lists of what is
  in it stay in memory. Programs are the same files that anyone can download.
- They aren't encrypted. A user can't make an encrypted folder without `root`, or without another
  layer that every read of a game would pass through. It does show which apps were used.
- The PC keeps the choice itself, in `~/.config/hotdesk/storage`, because it needs it before it
  reaches the server.
- The cache takes all but a tenth of the drive, and never its last 5 GB. What was used longest ago
  goes first.
- What is removed at the end of a session is also removed at the start of the next one, in case of
  a power cut in between.
