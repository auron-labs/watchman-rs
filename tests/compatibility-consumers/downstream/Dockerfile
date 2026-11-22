FROM rust:1.100.0-bookworm AS rust
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --locked --release -p watchman -p unison-fsmonitor && \
    rustc --version > /rust-version.txt && cargo --version >> /rust-version.txt

FROM node:24.3.0-bookworm-slim AS node

FROM ubuntu:24.04
ENV DEBIAN_FRONTEND=noninteractive
# ponytail: record OS package versions; pin an Ubuntu snapshot for exact rebuilds.
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl git perl python3 python3-venv python3-dev build-essential \
    libpcre3 libpcre2-8-0 libssl3t64 libstdc++6 zstd && rm -rf /var/lib/apt/lists/*
COPY --from=node /usr/local/ /usr/local/
COPY --from=rust /src/target/release/watchman /opt/rust/bin/watchman
COPY --from=rust /src/target/release/unison-fsmonitor /opt/rust/bin/unison-fsmonitor
COPY --from=rust /rust-version.txt /opt/rust/version.txt
COPY docs/compatibility-profile.json /opt/profile.json
RUN curl -fsSL https://archive.ubuntu.com/ubuntu/pool/universe/w/watchman/watchman_4.9.0-7build4_amd64.deb \
      -o /tmp/watchman.deb && \
    python3 -c 'import hashlib,json,pathlib; p=json.load(open("/opt/profile.json"))["oracle"]; assert hashlib.sha256(pathlib.Path("/tmp/watchman.deb").read_bytes()).hexdigest()==p["package_sha256"]' && \
    apt-get update && apt-get install -y --no-install-recommends \
      /tmp/watchman.deb unison python3-pywatchman && \
    mkdir -p /opt/original/bin && mv /usr/bin/watchman /opt/original/bin/watchman && \
    python3 -c 'import hashlib,json,pathlib; p=json.load(open("/opt/profile.json"))["oracle"]; assert hashlib.sha256(pathlib.Path("/opt/original/bin/watchman").read_bytes()).hexdigest()==p["executable_sha256"]' && \
      rm -rf /tmp/watchman.deb /var/lib/apt/lists/*
WORKDIR /opt/suite
COPY tests/compatibility-consumers/downstream/ ./
RUN curl -fsSL "$(python3 -c 'import json; print(json.load(open("buck2.json"))["url"])')" \
      -o /tmp/buck2.zst && \
    python3 -c 'import hashlib,json,pathlib; pin=json.load(open("buck2.json")); assert hashlib.sha256(pathlib.Path("/tmp/buck2.zst").read_bytes()).hexdigest()==pin["sha256"]' && \
    zstd -d -q /tmp/buck2.zst -o /opt/buck2 && chmod 755 /opt/buck2 && \
    rm /tmp/buck2.zst && /opt/buck2 --version
RUN test -x /usr/bin/watchman-make && install -m 755 /usr/bin/watchman-make /opt/suite/watchman-make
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
files = ['/opt/rust/bin/watchman', '/opt/rust/bin/unison-fsmonitor', '/opt/original/bin/watchman',
         '/opt/suite/watchman-make', '/opt/suite/package-lock.json',
         '/opt/original_modern/bin/watchman', '/opt/suite/modern-original.json',
         '/opt/buck2', '/opt/suite/buck2.json',
         '/opt/suite/requirements.txt', '/opt/suite/fsmonitor-watchman']
pin = json.load(open('/opt/suite/buck2.json'))
manifest = {'sha256': {p: hashlib.sha256(pathlib.Path(p).read_bytes()).hexdigest() for p in files},
            'python_packages': {d.metadata['Name']: d.version for d in importlib.metadata.distributions()},
            'git': subprocess.check_output(['git','--version'], text=True).strip(),
            'unison': subprocess.check_output(['unison','-version'], text=True).strip(),
             'rust': pathlib.Path('/opt/rust/version.txt').read_text(),
             'python': sys.version,
             'node': subprocess.check_output(['node','--version'], text=True).strip(),
             'buck2': {'release_date': pin['release_date'], 'source_commit': pin['source_commit'],
                        'version': subprocess.check_output(['/opt/buck2','--version'], text=True).strip(),
                        'url': pin['url'], 'compressed_sha256': pin['sha256'],
                        'binary_sha256': hashlib.sha256(pathlib.Path('/opt/buck2').read_bytes()).hexdigest()},
             'os_packages': subprocess.check_output(['dpkg-query','-W'], text=True)}
pathlib.Path('/opt/manifest.json').write_text(json.dumps(manifest, indent=2)+'\n')
PY
ENTRYPOINT ["/opt/venv/bin/python3", "/opt/suite/run.py"]
