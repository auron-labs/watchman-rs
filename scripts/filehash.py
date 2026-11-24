"""Streamed SHA-256 of a file; hashlib.file_digest needs Python 3.11 and CI lints on 3.10."""

import hashlib


def sha256_file(path):
    digest = hashlib.sha256()
    with open(path, "rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()
