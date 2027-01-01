#!/usr/bin/python3
# What a game does while it loads.
import concurrent.futures as cf, os, random, threading, time
again = os.path.exists("ready")
said = open("said", "w")
def line(what, n, t, each=None):
    print(f"  {what:35} {n / t / 1e6:6.1f} MB/s in {t:5.2f} s" + (f", {each:.2f} ms each" if each else ""), file=said, flush=True)
def whole(p):
    with open(p, "rb") as f: return len(f.read())
def tree(top, threads=1):
    t, all = time.monotonic(), [os.path.join(d, f) for d, _, fs in os.walk(top) for f in fs]
    with cf.ThreadPoolExecutor(threads) as x: n = sum(x.map(whole, all))
    t = time.monotonic() - t
    line(f"{len(all)} files in {top[6:]}, {threads} at once", n, t, t / len(all) * 1000)
def pieces(p, size, count, threads, seed):
    f, r = os.open(p, os.O_RDONLY), random.Random(seed)
    at = [r.randrange(0, 400_000_000 // size) * size for _ in range(count)]
    def one(a):
        t = time.monotonic(); os.pread(f, size, a); return time.monotonic() - t
    t = time.monotonic()
    with cf.ThreadPoolExecutor(threads) as x: took = sorted(x.map(one, at))
    line(f"{size >> 10} KB here and there, {threads} at once", size * count, time.monotonic() - t, sum(took) / count * 1000)
    os.close(f)
if not again:
    open("ready", "w").close()
    while not os.path.exists("go"): time.sleep(0.05)
t, f = time.monotonic(), open("Games/big1", "rb", buffering=0)
n = 0
while n < 40_000_000: n += len(f.read(1 << 20))
line("one large file, from the start", n, time.monotonic() - t)
f.close()
pieces("Games/big2", 65536, 150, 1, 1)
pieces("Games/big2", 65536, 500, 4, 2)
tree("Games/libs")
tree("Games/small")
if not again:
    f = open("Games/big3", "rb"); f.read(1)
    open("holds", "w").close(); time.sleep(10)
    # Something small while the rest comes.
    f2 = os.open("Games/big2", os.O_RDONLY)
    took = []
    for i in range(100):
        t = time.monotonic(); os.pread(f2, 4096, 410_000_000 + i * 1_000_000); took.append(time.monotonic() - t); time.sleep(0.01)
    took.sort(); print(f"  4 KB meanwhile                      {took[50] * 1000:6.1f} ms, one in 20 takes {took[95] * 1000:.1f}", file=said, flush=True)
open("end", "w").close(); open("bye", "w").close()
