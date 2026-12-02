"""Long-lived guest process. Only its memory contains the secret and random pages."""
import hashlib
import os
import sys

secret = os.urandom(24)
pages = bytearray(os.urandom(32 * 1024 * 1024))
for line in sys.stdin.buffer:
    print(hashlib.sha256(secret).hexdigest(), hashlib.sha256(pages).hexdigest(),
          line.strip().decode(), flush=True)
