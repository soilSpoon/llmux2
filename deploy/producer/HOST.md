# Host-side snapshot producer

`dump-omniroute.py` is the host-side replacement for the container dump
(`podman exec omniroute node -` + `dump-omniroute.js`). It reads the live
OmniRoute database through APSW, decrypts the `enc:v1:` fields in place — the
top-level ones and the one nested inside a JSON string column — and prints
exactly the object the tracked `export-filter` and `snapshot-record` stages
consume. `refresh-export-host.conf` is the drop-in that runs it, then those two
stages, and records the manifest with `--source host-sqlite-dump`.

Both files are released into a site's `bin/`; nothing starts them. The container
pair (`dump-omniroute.js` + `refresh-export.conf`) stays in the release until a
site cuts over, so an unmigrated site keeps working.

## Why the host needs its own dump

Measured on the box (AlmaLinux 9 aarch64, 2026-12-29):

| fact | value | consequence |
|---|---|---|
| `node` / `npm` | absent | the container's dump has no host path |
| `sqlite3` CLI | absent | no shell dump |
| stdlib `sqlite3` | 3.34.1 | **refuses the live schema** (`malformed database schema (memory_fts_au)`) |
| `python3` | 3.9.25 (`/usr/bin/python3`) | the host's scripting language, same as the other `~/llmux2/bin/*.py` tools |
| `cryptography` | 36.0.1 (RPM) | AES-256-GCM, no extra dependency |
| `hashlib.scrypt` | present | key derivation, no extra dependency |
| journal mode | `wal`, hot 65 MB `-wal` | a file copy would be stale; the producer reads through a connection in one transaction |
| `/opt/omniroute` | `root:root 750` | `opc` cannot traverse it, so the dump runs under `sudo -n` (the box's existing pattern) |

APSW 3.51.0.0 is the only working modern-SQLite path found. It is **site data**,
not a released file: it is a compiled extension wheel for the host's CPython
3.9 aarch64, it is 7.1 MB, and committing a binary wheel to the repository would
make the reviewed source and the installed bytes differ in a way this repository
cannot audit. Record the digest, vendor it on the host, and let the release
carry only the script.

## The wheel: exact provenance

| field | value |
|---|---|
| file | `apsw-3.51.0.0-cp39-cp39-manylinux_2_28_aarch64.whl` |
| version | `3.51.0.0` |
| size | 7,110,531 B |
| sha256 | `fff3fe7cb35d0c2a76e5d606bf141d23f202b82c1c9a092fb2dc3f429ef0f4de` |
| source | PyPI (`https://pypi.org/project/apsw/3.51.0.0/`) |

Re-download and re-check before installing (the box check deleted its scratch
copy, so the digest must be proven again on the machine that installs it):

```sh
cd ~/llmux2
python3 -m pip download --no-deps --only-binary=:all: \
  --platform manylinux_2_28_aarch64 --python-version 39 \
  --implementation cp --abi cp39 \
  apsw==3.51.0.0 -d vendor-wheel
printf '%s  %s\n' \
  fff3fe7cb35d0c2a76e5d606bf141d23f202b82c1c9a092fb2dc3f429ef0f4de \
  vendor-wheel/apsw-3.51.0.0-cp39-cp39-manylinux_2_28_aarch64.whl \
  | sha256sum -c -
```

A digest mismatch stops here: the producer is the only path that turns
ciphertext into the snapshot, so the SQLite library it uses is part of that
contract.

## Install

The release installs `bin/dump-omniroute.py` and `bin/refresh-export-host.conf`
(mode `0600`, like the other data files). What is left is the wheel, the
directory the drop-in puts on `PYTHONPATH`, and the site's own copy of the
drop-in.

```sh
cd ~/llmux2
mkdir -p vendor
python3 -m zipfile -e \
  vendor-wheel/apsw-3.51.0.0-cp39-cp39-manylinux_2_28_aarch64.whl vendor
chmod -R a+rX vendor                        # the dump runs under sudo -n
PYTHONPATH="$HOME/llmux2/vendor" python3 -c \
  'import apsw; print(apsw.apswversion())'   # must print 3.51.0.0
```

The drop-in names `/opt/omniroute/data` as `OMNIROUTE_DATA_DIR` and
`~/llmux2/bin/dump-omniroute.py`. A site whose root or database path differs
edits those two names in its copy; the script's defaults are the same values.

## Cutover (site owner's decision, one unit)

1. Prove the dump by hand, before any unit changes:

   ```sh
   sudo -n /usr/bin/env PYTHONPATH="$HOME/llmux2/vendor" \
     OMNIROUTE_DATA_DIR=/opt/omniroute/data \
     /usr/bin/python3 -B "$HOME/llmux2/bin/dump-omniroute.py" \
     > "$HOME/llmux2/probe-dump.json"
   echo "exit $?"   # 0, and stderr reports decrypt_fail=0
   "$HOME/llmux2/bin/llmux2-deploy" export-filter \
     --input "$HOME/llmux2/probe-dump.json" --output "$HOME/llmux2/probe-filtered.json"
   shred -u "$HOME/llmux2/probe-dump.json" "$HOME/llmux2/probe-filtered.json"
   ```

   `decrypt_fail` must be `0`. The script exits non-zero and writes **no**
   JSON on stdout when any field fails to authenticate, so a wrong key or
   tampered tag stops the step instead of publishing ciphertext.

2. Install the drop-in beside the prune unit and reload:

   ```sh
   mkdir -p ~/.config/systemd/user/llmux2-prune.service.d
   cp ~/llmux2/bin/refresh-export-host.conf \
      ~/.config/systemd/user/llmux2-prune.service.d/refresh-export.conf
   systemctl --user daemon-reload
   ```

   This **replaces** the container drop-in at that same path. Keep the old
   content first if a rollback must be one step:
   `cp ~/.config/systemd/user/llmux2-prune.service.d/refresh-export.conf
   ~/llmux2/refresh-export.conf.container`

3. Run the unit once and check the manifest names the host producer:

   ```sh
   systemctl --user start llmux2-prune.service
   "$HOME/llmux2/bin/llmux2-deploy" freshness --snapshot \
     "$HOME/llmux2/export.snapshot.json" --max-age 86400
   python3 -c 'import json,sys;
   print(json.load(open(sys.argv[1]))["source"])' \
     "$HOME/llmux2/export.snapshot.json.manifest.json"   # host-sqlite-dump
   ```

## Rollback

Restore the container drop-in and reload; the container keeps running until
`omniroute` is removed, and the released `dump-omniroute.js` is still installed:

```sh
cp ~/llmux2/refresh-export.conf.container \
   ~/.config/systemd/user/llmux2-prune.service.d/refresh-export.conf
systemctl --user daemon-reload
```

If the container is already gone, the rollback is a retained snapshot: prune
consumes `export.snapshot.json` and its manifest, so a site with a fresh retained
snapshot runs without any producer at all until the host path is fixed.

## What the producer never does

* It never prints a passphrase, a key or a field value: stderr carries table
  row counts and `decrypt_ok`/`decrypt_fail`/`nested_cells`/`key_from` only.
* It never writes the database: the connection is `SQLITE_OPEN_READONLY` and
  the eight tables are read inside one `BEGIN`/`COMMIT`.
* It never derives a key different from the container's: `scrypt(pass,
  b"omniroute-field-encryption-v1", N=16384, r=8, p=1, dklen=32)`, matching
  `crypto.scryptSync` with Node's defaults.
* It never decides what to keep: `export-filter.toml` and
  `snapshot-record` do that, in tracked code.

## Environment

| name | default | meaning |
|---|---|---|
| `OMNIROUTE_DATA_DIR` | `/opt/omniroute/data` | directory holding `storage.sqlite` and `server.env` |
| `PRODUCER_DB` | `$OMNIROUTE_DATA_DIR/storage.sqlite` | the database file, for a site whose path differs |
| `PRODUCER_KEY` | `$OMNIROUTE_DATA_DIR/server.env` | file carrying `STORAGE_ENCRYPTION_KEY=`, else its first non-empty non-comment line |
| `STORAGE_ENCRYPTION_KEY` | — | the passphrase itself; wins over `PRODUCER_KEY` |

The names match what `producer.env` declares and what the prune wrapper
preflights, so a site can describe the host producer with the same two
variables it already uses for the container.
