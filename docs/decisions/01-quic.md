# 1. One QUIC connection per PC

**Decided:** LIFT runs over QUIC (Quinn), not over TLS on TCP.

A download and the pointer share one connection. With QUIC each stream has its own priority,
and a lost packet only holds up its own stream.

Measured on one Ryzen 7 3700X, with both ends on it:

| | QUIC | TLS over TCP |
| --- | --- | --- |
| Speed | 3.0 Gbit/s | 14.0 Gbit/s |
| Processor time per GiB, both ends | 8.4 s | 1.3 s |

An answer took 0.07 ms on an idle QUIC connection. During a download it took 0.93 ms, and
1 in 100 took 19.9 ms.

QUIC is enough for a gigabit network and costs much more processor time. If 10 gigabit
matters, chunks should move to a second connection over TCP. Nothing else would change.
