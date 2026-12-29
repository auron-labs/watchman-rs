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
    query = client.query(
        "query",
        watch["watch"],
        {
            "fields": ["name"],
            "expression": ["name", "consumer.txt", "wholename"],
        },
    )
    if (
        not isinstance(version.get("version"), str)
        or not version["version"]
        or query.get("files") != ["consumer.txt"]
        or query.get("is_fresh_instance") is not True
    ):
        raise RuntimeError("unexpected Watchman response")
    client.close()
    print("independent Python Watchman client passed")


if __name__ == "__main__":
    main()
