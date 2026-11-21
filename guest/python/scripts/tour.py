"""A walk through the standard library, and the parts of the system under it:
files, clocks, randomness, and plain computing."""

import datetime
import hashlib
import json
import os
import random
import shutil
import sys
import time

print(f"python {sys.version.split()[0]} on {sys.platform}")
print("2 ** 100 =", 2**100)

library = os.path.dirname(os.__file__)
modules = [name for name in os.listdir(library) if name.endswith(".py")]
print(f"the standard library at {library} has more than 100 modules: {len(modules) > 100}")

print("sha256 of 'chelate' starts with", hashlib.sha256(b"chelate").hexdigest()[:16])

started = time.monotonic()
primes = [n for n in range(2, 100_000) if all(n % d for d in range(2, int(n**0.5) + 1))]
print(f"{len(primes)} primes below 100000 (took {time.monotonic() - started:.2f} s)")

os.makedirs("/work", exist_ok=True)
with open("/work/notes.json", "w") as notes:
    json.dump({"largest": primes[-1], "count": len(primes)}, notes)
with open("/work/notes.json") as notes:
    print("a file written and read back:", json.load(notes))

os.utime("/work/notes.json", (1_000_000_000, 1_000_000_000))
shutil.copytree("/work", "/copy")
print("a copy keeps its date:", os.stat("/copy/notes.json").st_mtime == 1_000_000_000)

print("the year is past 2025:", datetime.datetime.now().year > 2025)
print("the system's random numbers differ:", random.SystemRandom().random() != random.SystemRandom().random())

for line in sys.stdin:
    print("from stdin:", line.rstrip())
