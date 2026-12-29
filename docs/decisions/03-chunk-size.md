# 3. Size of chunks

**Decided:** 256 KiB on average for programs, 64 KiB for the data of apps.

Files are cut where their content says so (FastCDC). Measured with
`cargo run --release -p hotdesk-store --example cuts`, on the update of Firefox to 162.0.2:

| Average | Chunks | List of files | Stored | Fetched by the update | Time |
| --- | --- | --- | --- | --- | --- |
| 64 KiB | 4,328 | 176 KB | 134.3 MiB | 77.9 MiB | 1.47 s |
| 128 KiB | 2,251 | 105 KB | 130.5 MiB | 77.2 MiB | 0.82 s |
| **256 KiB** | 1,161 | 68 KB | 128.6 MiB | 78.7 MiB | 0.86 s |
| 512 KiB | 641 | 49 KB | 126.5 MiB | 80.7 MiB | 0.90 s |
| 1 MiB | 394 | 41 KB | 125.2 MiB | 85.8 MiB | 0.91 s |

Smaller chunks barely help an update, and make more work. Data of apps changes a little at a
time and is saved every few seconds, so it gets smaller ones.

More than half of Firefox is fetched again, because its programs change throughout and
`omni.ja` is one packed file. Only one version of SuperTuxKart was available, so there is no
figure for a game.
