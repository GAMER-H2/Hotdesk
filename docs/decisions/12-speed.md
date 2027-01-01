# 12. Files come as fast as the network allows

**Decided:** LIFT looks at how long packets take and not at each one that is lost, and a PC asks for much at once.

A log of Cyberpunk 2077 over Wi-Fi showed 16 MB/s on average and never more than 33, with the server, both drives and both processors
idle. 1 packet in 500 was lost. Measured over a simulated Wi-Fi of 500 Mbit/s with the same losses, 3 ms of way and packets in bursts:

| Tried | Large file | Packets lost in queues |
| --- | --- | --- |
| Before: Cubic, one request at a time | 9 MB/s | none |
| Cubic, 16 requests at a time, larger buffers, fewer confirmations | 9 MB/s | none |
| BBR | 58 MB/s | 200,000 in 5 s, and small reads take 3 times as long |
| Our own, see `pace.rs` in LIFT | 58 MB/s | a few |

With that, the questions themselves were the limit, so the rest is about asking less often:

| | Before | Flow control | All of it |
| --- | --- | --- | --- |
| Rest of an open file | 9 MB/s | 34 | 60 |
| Large file from the start | 9 MB/s | 24 | 42 |
| 64 KB here and there, 4 at once | 51 ms | 10 | 10 |
| Each of 1,256 small files | 13.8 ms | 13.7 | 1.1 |

- An answer says what the file is now, so there is no second question for each part. 8 parts of 1 MB are on the way at once, and 1 while an app
  waits for something else.
- The kernel reads ahead 512 KB instead of 128.
- After 3 questions about a folder of a game, its whole list comes, and after 3 small files, all the others in it.
- Files are compressed if it helps. Proton and Steam shrink to 40 %. The archives of Cyberpunk, 80 of its 81 GB, only to 97 %, so
  compressing and bundling alone would have changed nothing for it.
- What is remembered counts for 10 seconds, only for games, and only if nobody changed it for 40 seconds. Changes from the same app
  count at once. The test `games` of the rig tries to catch it being wrong.

`cargo test -p hotdesk-rig --test speed -- --ignored --nocapture` measures it again.
