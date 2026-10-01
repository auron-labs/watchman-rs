FROM rust:1.98.1-bookworm AS rust
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --locked --release -p watchman && \
    rustc --version > /rust-version.txt && cargo --version >> /rust-version.txt

FROM node:24.3.0-bookworm-slim AS node

FROM ubuntu:24.04
ENV DEBIAN_FRONTEND=noninteractive
# ponytail: record OS package versions; pin an Ubuntu snapshot for exact rebuilds.
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl git perl python3 python3-venv python3-dev build-essential \
    libpcre3 libpcre2-8-0 libssl3t64 libstdc++6 && rm -rf /var/lib/apt/lists/*
COPY --from=node /usr/local/ /usr/local/
COPY --from=rust /src/target/release/watchman /opt/rust/bin/watchman
COPY --from=rust /rust-version.txt /opt/rust/version.txt
COPY docs/compatibility-profile.json /opt/profile.json
RUN curl -fsSL https://archive.ubuntu.com/ubuntu/pool/universe/w/watchman/watchman_4.9.0-7build4_amd64.deb \
      -o /tmp/watchman.deb && \
    python3 -c 'import hashlib,json,pathlib; p=json.load(open("/opt/profile.json"))["oracle"]; assert hashlib.sha256(pathlib.Path("/tmp/watchman.deb").read_bytes()).hexdigest()==p["package_sha256"]' && \
    apt-get update && apt-get install -y /tmp/watchman.deb && \
    mkdir -p /opt/original/bin && mv /usr/bin/watchman /opt/original/bin/watchman && \
    python3 -c 'import hashlib,json,pathlib; p=json.load(open("/opt/profile.json"))["oracle"]; assert hashlib.sha256(pathlib.Path("/opt/original/bin/watchman").read_bytes()).hexdigest()==p["executable_sha256"]' && \
    rm -rf /tmp/watchman.deb /var/lib/apt/lists/*
WORKDIR /opt/suite
COPY tests/compatibility-consumers/downstream/ ./
RUN python3 - <<'PY'
import hashlib, io, json, pathlib, urllib.request, zipfile
pin = json.load(open('modern-original.json'))
data = urllib.request.urlopen(pin['url'], timeout=60).read()
assert hashlib.sha256(data).hexdigest() == pin['sha256']
with zipfile.ZipFile(io.BytesIO(data)) as archive:
    for name in ('bin/watchman', 'bin/watchmanctl', 'lib/libglog.so.1',
                 'lib/libgflags.so.2.3', 'lib/libsnappy.so.1'):
        member, = [m for m in archive.namelist() if m == name or m.endswith('/'+name)]
        # Upstream's binaries contain absolute /usr/local/lib dependencies.
        target = pathlib.Path('/opt/original_modern' if name.startswith('bin/') else '/usr/local') / name
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(archive.read(member))
        target.chmod(0o755)
PY
RUN /opt/original_modern/bin/watchman --version
RUN python3 -m venv /opt/venv && /opt/venv/bin/pip install --require-hashes -r requirements.txt && \
    npm ci --ignore-scripts --no-audit --no-fund && \
    cp /usr/share/git-core/templates/hooks/fsmonitor-watchman.sample /opt/suite/fsmonitor-watchman && \
    chmod +x /opt/suite/fsmonitor-watchman
ENV PATH=/opt/venv/bin:/usr/local/bin:/usr/bin:/bin
RUN python3 - <<'PY'
import hashlib, importlib.metadata, json, pathlib, subprocess, sys
files = ['/opt/rust/bin/watchman', '/opt/original/bin/watchman', '/opt/suite/package-lock.json',
         '/opt/original_modern/bin/watchman', '/opt/suite/modern-original.json',
         '/opt/suite/requirements.txt', '/opt/suite/fsmonitor-watchman']
manifest = {'sha256': {p: hashlib.sha256(pathlib.Path(p).read_bytes()).hexdigest() for p in files},
            'python_packages': {d.metadata['Name']: d.version for d in importlib.metadata.distributions()},
            'git': subprocess.check_output(['git','--version'], text=True).strip(),
            'rust': pathlib.Path('/opt/rust/version.txt').read_text(),
            'python': sys.version,
            'node': subprocess.check_output(['node','--version'], text=True).strip(),
            'os_packages': subprocess.check_output(['dpkg-query','-W'], text=True)}
pathlib.Path('/opt/manifest.json').write_text(json.dumps(manifest, indent=2)+'\n')
PY
ENTRYPOINT ["/opt/venv/bin/python3", "/opt/suite/run.py"]
