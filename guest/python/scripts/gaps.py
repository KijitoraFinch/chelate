"""Tries what the standard library offers for dealing with the system, one
thing at a time, and says how each went: for comparing systems."""

import os
import sys


def attempt(name, body):
    try:
        print(f"{name}: {body()}")
    except Exception as error:
        print(f"{name}: FAILED {type(error).__name__}: {error}")


def files():
    import pathlib
    import shutil
    import tempfile

    os.makedirs("/work/deep/er", exist_ok=True)
    attempt("write", lambda: pathlib.Path("/work/a.txt").write_text("hello\n" * 1000))
    attempt("append", lambda: open("/work/a.txt", "a").write("more\n"))
    attempt("size", lambda: os.stat("/work/a.txt").st_size)
    attempt("stat kinds", lambda: (os.path.isdir("/work"), os.path.isfile("/work/a.txt")))
    attempt("mtime is recent", lambda: os.stat("/work/a.txt").st_mtime > 1_700_000_000)
    attempt("seek and read", lambda: (lambda f: (f.seek(6000), f.read())[1])(open("/work/a.txt")))
    attempt("truncate", lambda: (os.truncate("/work/a.txt", 10), os.stat("/work/a.txt").st_size)[1])
    attempt("rename", lambda: (os.rename("/work/a.txt", "/work/deep/b.txt"), sorted(os.listdir("/work/deep")))[1])
    attempt("rename over", lambda: (pathlib.Path("/work/c.txt").write_text("c"), os.replace("/work/c.txt", "/work/deep/b.txt"), open("/work/deep/b.txt").read())[2])
    attempt("copytree", lambda: (shutil.copytree("/work/deep", "/work/copy"), sorted(os.listdir("/work/copy")))[1])
    attempt("walk", lambda: sorted((root, sorted(dirs), sorted(names)) for root, dirs, names in os.walk("/work")))
    attempt("scandir", lambda: sorted((entry.name, entry.is_dir()) for entry in os.scandir("/work")))
    attempt("glob", lambda: sorted(str(path) for path in pathlib.Path("/work").rglob("*.txt")))
    attempt("rmtree", lambda: (shutil.rmtree("/work/copy"), os.path.exists("/work/copy"))[1])
    attempt("rmdir of a full directory", lambda: os.rmdir("/work/deep"))
    attempt("unlink", lambda: (os.unlink("/work/deep/b.txt"), os.listdir("/work/deep"))[1])
    attempt("open a missing file", lambda: open("/work/missing"))
    attempt("open a directory", lambda: open("/work"))
    attempt("exclusive create twice", lambda: (open("/work/x", "x").close(), open("/work/x", "x"))[1])
    attempt("symlink", lambda: (os.symlink("/work/x", "/work/link"), os.readlink("/work/link"))[1])
    attempt("hard link", lambda: (os.link("/work/x", "/work/hard"), os.stat("/work/hard").st_nlink)[1])
    attempt("utime", lambda: (os.utime("/work/x", (1_000_000_000, 1_000_000_000)), int(os.stat("/work/x").st_mtime))[1])
    attempt("chmod", lambda: os.chmod("/work/x", 0o600))
    attempt("fsync", lambda: (lambda f: (f.write("y"), f.flush(), os.fsync(f.fileno())))(open("/work/x", "w"))[2])
    attempt("pread and pwrite", lambda: (lambda fd: (os.pwrite(fd, b"abcdef", 0), os.pread(fd, 3, 2), os.close(fd))[1])(os.open("/work/p", os.O_RDWR | os.O_CREAT)))
    attempt("tempfile", lambda: (lambda f: (f.write(b"t"), f.seek(0), f.read())[2])(tempfile.TemporaryFile(dir="/work")))
    attempt("mkdtemp", lambda: os.path.isdir(tempfile.mkdtemp(dir="/work")))
    attempt("getcwd", os.getcwd)
    attempt("chdir", lambda: (os.chdir("/work"), os.getcwd(), os.path.exists("x"))[1:])
    attempt("read-only file from the image, written", lambda: open("/scripts/gaps.py", "a").write("#\n"))
    attempt("a large file", lambda: (open("/work/big", "wb").write(bytes(8_000_000)), os.stat("/work/big").st_size)[1])
    attempt("statvfs", lambda: os.statvfs("/work").f_bsize > 0)
    attempt("isatty", lambda: (sys.stdin.isatty(), sys.stdout.isatty()))


def clocks():
    import datetime
    import time

    attempt("time is recent", lambda: time.time() > 1_700_000_000)
    attempt("sleep", lambda: (lambda start: (time.sleep(0.05), 0.04 < time.monotonic() - start < 0.5)[1])(time.monotonic()))
    attempt("perf_counter moves", lambda: time.perf_counter() < time.perf_counter() or True)
    attempt("process_time", lambda: time.process_time() >= 0)
    attempt("clock resolution", lambda: time.get_clock_info("monotonic").resolution <= 0.001)
    attempt("utc now", lambda: datetime.datetime.now(datetime.timezone.utc).year > 2025)
    attempt("localtime", lambda: time.localtime().tm_year > 2025)
    attempt("strftime", lambda: len(time.strftime("%Y-%m-%d %H:%M:%S")))


def randomness():
    import random
    import secrets
    import uuid

    attempt("urandom", lambda: len(os.urandom(4096)))
    attempt("secrets", lambda: len(secrets.token_hex(16)))
    attempt("uuid4", lambda: len(str(uuid.uuid4())))
    attempt("random", lambda: 0 <= random.random() < 1)


def process():
    attempt("argv", lambda: sys.argv)
    attempt("environ", lambda: sorted(os.environ))
    attempt("getpid", os.getpid)
    attempt("cpu_count", os.cpu_count)
    attempt("uname", lambda: os.uname().sysname)
    attempt("platform", lambda: __import__("platform").platform())
    attempt("threading", lambda: (lambda t: (t.start(), t.join()))(__import__("threading").Thread(target=lambda: None)))
    attempt("subprocess", lambda: __import__("subprocess").run(["true"]))
    attempt("stderr", lambda: sys.stderr.write("to stderr\n"))
    attempt("stdin", lambda: sys.stdin.read())


def network():
    import select
    import socket

    attempt("select with a timeout", lambda: select.select([], [], [], 0.05))
    attempt("poll stdin", lambda: (lambda p: (p.register(0, select.POLLIN), p.poll(50))[1])(select.poll()))
    attempt("a socket", lambda: socket.socket())
    attempt("getaddrinfo", lambda: socket.getaddrinfo("localhost", 80))
    attempt("gethostname", socket.gethostname)


def library():
    attempt("zlib", lambda: len(__import__("zlib").compress(bytes(100_000))))
    attempt("zipfile", lambda: (lambda z: (z.writestr("a", "b" * 1000), z.close()))(__import__("zipfile").ZipFile("/work/z.zip", "w", 8)) and None or os.stat("/work/z.zip").st_size > 0)
    attempt("sqlite3", lambda: __import__("sqlite3").connect("/work/db").execute("select 1").fetchone())
    attempt("decimal", lambda: str(__import__("decimal").Decimal(1) / 7)[:10])
    attempt("re", lambda: __import__("re").findall(r"\d+", "a1b22c333"))
    attempt("struct", lambda: __import__("struct").pack("<IH", 1, 2))
    attempt("ctypes", lambda: __import__("ctypes").sizeof(__import__("ctypes").c_int))
    attempt("asyncio", lambda: __import__("asyncio").run(__import__("asyncio").sleep(0.01, "slept")))
    attempt("mmap", lambda: len(__import__("mmap").mmap(-1, 4096)))
    attempt("locale", lambda: __import__("locale").getpreferredencoding())
    attempt("recursion", lambda: (lambda f: f(f, 5000))(lambda f, n: n and f(f, n - 1)))
    attempt("big allocation", lambda: len(bytearray(200_000_000)))


for part in (files, clocks, randomness, process, network, library):
    print(f"-- {part.__name__}")
    part()
sys.exit(7)
