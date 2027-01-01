#!/usr/bin/python3
# What is remembered of a game must never be wrong.
import os, time, traceback
out = open("result", "w")
def wait(p):
    while not os.path.exists(p): time.sleep(0.05)
def read(p):
    with open(p, "rb") as f: return f.read()
def text(i): return f"file {i}\n".encode() * (i % 50 + 1)
def main():
    os.chdir("Games/pack")
    names = [f"f{i:03}" for i in range(300)]
    for i, n in enumerate(names): assert read(n) == text(i), n
    assert os.stat("f010").st_size == len(text(10))
    print("all files are right", file=out)
    # Nothing is there, and then there is.
    for i in range(6): assert not os.path.exists(f"none{i}")
    with open("none3", "wb") as f: f.write(b"now")
    assert read("none3") == b"now" and "none3" in os.listdir() and not os.path.exists("none4")
    os.rename("none3", "none4")
    assert read("none4") == b"now" and not os.path.exists("none3")
    os.remove("none4")
    assert not os.path.exists("none4") and sorted(os.listdir()) == names + ["sub"]
    # Gone, but still open.
    f = open("f020", "rb", buffering=0)
    os.remove("f020")
    assert os.fstat(f.fileno()).st_nlink == 0 and f.read() == text(20) and not os.path.exists("f020")
    f.close()
    # Replaced, but still open.
    f = open("f021", "rb", buffering=0)
    with open("new", "wb") as n: n.write(b"another")
    os.replace("new", "f021")
    assert f.read() == text(21) and read("f021") == b"another" and os.stat("f021").st_size == 7
    f.close()
    # Changed by someone else who has it open.
    f = os.open("f022", os.O_RDONLY)
    with open("f022", "r+b") as g: g.write(b"FILE")
    assert os.pread(f, 9999, 0) == b"FILE" + text(22)[4:]
    with open("f022", "ab") as g: g.write(b"end")
    assert os.fstat(f).st_size == len(text(22)) + 3 and os.pread(f, 9999, 0) == b"FILE" + text(22)[4:] + b"end"
    os.truncate("f022", 2)
    assert os.pread(f, 9999, 0) == b"FI" and os.stat("f022").st_size == 2
    os.close(f)
    os.chmod("f023", 0o600)
    assert os.stat("f023").st_mode & 0o777 == 0o600
    os.link("f024", "other")
    with open("other", "ab") as g: g.write(b"more")
    time.sleep(1.1)
    assert read("f024") == text(24) + b"more" and os.stat("f024").st_size == len(text(24)) + 4
    os.remove("other")
    os.rename("sub", "moved")
    assert read("moved/deep") == b"deep\n" and not os.path.exists("sub")
    # A large one, which is on the drive.
    big = read("../big")
    f = os.open("../big", os.O_RDWR)
    os.pwrite(f, b"patched", 1_000_000)
    assert os.pread(f, 9, 999_999) == big[999_999:1_000_000] + b"patched" + big[1_000_007:1_000_008]
    os.close(f)
    assert read("../big") == big[:1_000_000] + b"patched" + big[1_000_007:]
    print("changes from here are seen", file=out)
    f, g = os.open("f030", os.O_RDONLY), os.open("f031", os.O_RDONLY)
    h = os.open("../still", os.O_RDONLY); os.pread(h, 10, 0)
    open("../../edit", "w").close(); wait("../../edited")
    time.sleep(10.5)
    assert read("f032") == b"edited on the server" and read("f033") == b"replaced on the server"
    assert not os.path.exists("f034") and read("fresh") == b"fresh"
    print("changes from there are seen", file=out)
    assert os.fstat(f).st_size == len(text(30)) and os.pread(f, 9999, 0) == text(30)
    open("../../restart", "w").close(); wait("../../restarted")
    assert os.pread(g, 9999, 0) == text(31) and os.fstat(g).st_size == len(text(31))
    assert os.pread(h, 10, 2_000_000) == b"still" * 2 and read("f200") == text(200)
    print("all good.", file=out)
try: main()
except BaseException: traceback.print_exc(file=out); print("failed.", file=out)
out.flush()
time.sleep(1)
