#!/usr/bin/env python3
import importlib.metadata
import sys

import pywatchman


def main() -> None:
    if len(sys.argv) != 3:
        raise SystemExit("usage: watchman_consumer.py SOCKET ROOT")
    if importlib.metadata.version("pywatchman") != "3.0.0":
        raise RuntimeError("expected pywatchman 3.0.0")

    client = pywatchman.client(sockpath=sys.argv[1])
    version = client.query("version")
    watch = client.query("watch-project", sys.argv[2])
    query = client.query("query", watch["watch"], {"fields": ["name"]})
    if "version" not in version or not isinstance(query.get("files"), list):
        raise RuntimeError("unexpected Watchman response")
    print("independent Python Watchman client passed")


if __name__ == "__main__":
    main()
