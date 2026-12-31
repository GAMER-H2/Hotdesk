#!/usr/bin/python3
"""Uses files in the ways that programs do. Runs as an app, in the home folder of the server."""
import ctypes, errno, fcntl, mmap, os, socket, sqlite3, stat, sys, threading, time, traceback

os.makedirs("work")
os.chdir("work")


def put(p, d, mode="wb"):
    with open(p, mode) as f:
        f.write(d)


def get(p):
    with open(p, "rb") as f:
        return f.read()


def fails(code, f, *a, **k):
    try:
        f(*a, **k)
    except OSError as e:
        assert e.errno == code, e
    else:
        raise AssertionError(f"{f} should fail with {errno.errorcode[code]}")


def basics():
    put("a", b"hello")
    assert get("a") == b"hello" and os.stat("a").st_size == 5
    put("a", b" world", "ab")
    assert get("a") == b"hello world"
    with open("a", "r+b") as f:
        f.seek(6)
        f.write(b"W")
        f.truncate(8)
        f.flush()
        assert os.fstat(f.fileno()).st_size == 8
        f.seek(0)
        assert f.read() == b"hello Wo"
    os.truncate("a", 3)
    assert get("a") == b"hel"
    put("a", b"x")
    assert get("a") == b"x"
    fails(errno.ENOENT, open, "nothing")
    fails(errno.EEXIST, os.open, "a", os.O_CREAT | os.O_EXCL)
    os.close(os.open("nothing", os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o640))
    assert stat.S_IMODE(os.stat("nothing").st_mode) == 0o640


def names():
    put("new", b"new")
    os.rename("new", "a")
    assert get("a") == b"new" and not os.path.exists("new")
    os.makedirs("d/e/f")
    put("d/e/f/x", b"deep")
    os.rename("d/e", "moved")
    assert get("moved/f/x") == b"deep" and os.listdir("d") == []
    fails(errno.ENOTEMPTY, os.rmdir, "moved")
    os.rmdir("d")
    os.symlink("moved/f", "link")
    assert os.readlink("link") == "moved/f" and get("link/x") == b"deep"
    assert os.lstat("link").st_size == 7
    # How some programs lock.
    os.link("a", "a.lock")
    assert os.stat("a").st_nlink == 2 and get("a.lock") == b"new"
    os.unlink("a.lock")
    assert os.stat("a").st_nlink == 1
    odd = b"\xff odd \n name"
    put(odd, b"odd")
    assert odd in os.listdir(b".") and get(odd) == b"odd"
    for i in range(1200):
        os.close(os.open(f"moved/many{i}", os.O_CREAT, 0o600))
    assert len(os.listdir("moved")) == 1201
    assert sum(e.stat().st_size for e in os.scandir("moved")) >= 0
    for i in range(1200):
        os.unlink(f"moved/many{i}")
    assert os.listdir("moved") == ["f"]


def rights():
    os.chmod("a", 0o751)
    os.utime("a", (1000, 2000.5))
    s = os.stat("a")
    assert (stat.S_IMODE(s.st_mode), s.st_atime, s.st_mtime) == (0o751, 1000, 2000.5)
    assert (s.st_uid, s.st_gid) == (os.getuid(), os.getgid())
    os.chown("a", os.getuid(), os.getgid())
    os.chmod("a", 0o400)
    fails(errno.EACCES, open, "a", "wb")
    assert get("a") == b"new"
    put("run", b"#!/bin/sh\nexit 7\n")
    os.chmod("run", 0o755)
    assert os.waitstatus_to_exitcode(os.system("./run")) == 7


def gone():
    f = open("temp", "w+b")
    f.write(b"still here")
    f.flush()
    os.unlink("temp")
    assert os.fstat(f.fileno()).st_size == 10
    f.write(b"!")
    f.seek(0)
    assert f.read() == b"still here!"
    put("temp", b"another")
    f.seek(0)
    assert f.read() == b"still here!" and get("temp") == b"another"
    f.close()


def memory():
    put("map", bytes(1 << 20))
    with open("map", "r+b") as f:
        m = mmap.mmap(f.fileno(), 0)
        m[0:5] = b"first"
        m[700000:700004] = b"last"
        m.flush()
        with open("map", "rb") as g:
            assert g.read(5) == b"first"
            g.seek(700000)
            assert g.read(4) == b"last"
        m[10:12] = b"ok"
        m.close()
    assert get("map")[10:12] == b"ok"


def locks():
    with open("a.lck", "w") as f:
        fcntl.lockf(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if (pid := os.fork()) == 0:
            with open("a.lck", "w") as g:
                try:
                    fcntl.lockf(g, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except OSError:
                    os._exit(3)
            os._exit(0)
        assert os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]) == 3
    s = socket.socket(socket.AF_UNIX)
    s.bind("sock")
    s.listen()
    c = socket.socket(socket.AF_UNIX)
    c.connect("sock")
    os.mkfifo("pipe")
    assert stat.S_ISFIFO(os.stat("pipe").st_mode)


def database():
    for mode in "delete", "wal":
        d = sqlite3.connect("db", isolation_level=None)
        assert d.execute(f"pragma journal_mode={mode}").fetchone()[0] == mode
        d.execute("create table if not exists t (n, x)")
        d.execute("delete from t")
        other = sqlite3.connect("db", isolation_level=None)
        start = time.time()
        for i in range(100):
            d.execute("insert into t values (?, ?)", (i, os.urandom(500)))
            assert other.execute("select count(*) from t").fetchone()[0] == i + 1
        print(f"  100 transactions with {mode}: {time.time() - start:.2f} s")
        assert d.execute("pragma integrity_check").fetchone()[0] == "ok"
        other.close()
        d.close()


def big():
    data = os.urandom(20_000_000)
    start = time.time()
    put("big", data)
    wrote = time.time() - start
    start = time.time()
    assert get("big") == data
    print(f"  20 MB written in {wrote:.2f} s, and read in {time.time() - start:.2f} s")
    # Many small writes, all over the place.
    want = bytearray(data[:1_000_000])
    put("bits", want)
    with open("bits", "r+b", buffering=0) as f, open("bits", "rb", buffering=0) as g:
        start = time.time()
        for i in range(3000):
            at = i * 7919 % 999_000
            f.seek(at)
            f.write(b"%06d" % i)
            want[at : at + 6] = b"%06d" % i
            if i % 100 == 0:
                g.seek(at)
                assert g.read(6) == b"%06d" % i
        print(f"  3000 small writes: {time.time() - start:.2f} s")
    assert get("bits") == want


def together():
    bad = []

    def one(n):
        try:
            for i in range(60):
                put(f"t{n}.new", b"%d %d" % (n, i))
                os.replace(f"t{n}.new", f"t{n}")
                assert get(f"t{n}") == b"%d %d" % (n, i)
        except BaseException as e:
            bad.append(e)

    all = [threading.Thread(target=one, args=(n,)) for n in range(8)]
    [t.start() for t in all]
    [t.join() for t in all]
    assert not bad, bad


def room():
    """Steam takes room for a whole game before it has any of it."""
    with open("room", "w+b", buffering=0) as f:
        f.write(b"start")
        begun = time.time()
        os.posix_fallocate(f.fileno(), 0, 200 << 20)
        assert time.time() - begun < 2 and os.fstat(f.fileno()).st_size == 200 << 20
        assert os.fstat(f.fileno()).st_blocks * 512 >= 200 << 20
        f.seek(150 << 20)
        f.write(b"later")
        f.seek(0)
        assert f.read(7) == b"start\0\0"
        keep_size, punch_hole = 1, 2
        call = ctypes.CDLL(None, use_errno=True).fallocate
        assert call(f.fileno(), keep_size | punch_hole, ctypes.c_long(0), ctypes.c_long(100 << 20)) == 0
        f.seek(0)
        assert f.read(5) == bytes(5) and os.fstat(f.fileno()).st_blocks * 512 < 120 << 20
        f.seek(150 << 20)
        assert f.read(5) == b"later"
    os.remove("room")


# Seen only when it is complete.
sys.stdout = sys.stderr = open("../result.new", "w")
try:
    for f in basics, names, rights, gone, memory, locks, database, big, room, together:
        start = time.time()
        f()
        print(f"  {f.__name__}: {time.time() - start:.2f} s")
    print("all good.")
except BaseException:
    traceback.print_exc()
    print("this went wrong.")
sys.stdout.close()
os.rename("../result.new", "../result")
