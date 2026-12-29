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
| `/opt/omniroute` | `root:root 750` | `opc` cannot traverse it, so the dump runs as root |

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

## Root boundary

The drop-in is installed and edited by the deploy account (`opc`), and its dump
step runs as `root` (the database's directory is not traversable by `opc`).
Everything that root loads must therefore live where `opc` cannot write. The
first version of this file did the opposite — `sudo -n /usr/bin/env
PYTHONPATH="$root/vendor"` plus `"$root/bin/dump-omniroute.py"` — and that
handed `opc` a way to run any code as root simply by editing `~/llmux2`.

The producer's root side is now one fixed path:

| path | owner | mode | why |
|---|---|---|---|
| `/usr/local/lib/llmux2-producer/dump-omniroute.py` | `root:root` | `0644` | the reviewed script, outside every `opc`-writable directory |
| `/usr/local/lib/llmux2-producer/vendor/` | `root:root` | `go-w,go+rX` | the APSW extension, loaded by root only |
| `/usr/local/libexec/llmux2-dump-omniroute` | `root:root` | `0755` | sets `PYTHONPATH` and the data directory itself, then execs python |
| `/etc/sudoers.d/llmux2-dump-omniroute` | `root:root` | `0440` | one rule, no arguments, no caller environment |

`refresh-export-host.conf` names exactly one of them and nothing else:
`/usr/bin/sudo -n /usr/local/libexec/llmux2-dump-omniroute > "$raw"`.

The rule grants no arguments and no `SETENV`, and sudo's default
`env_reset` drops the caller's environment, so `PYTHONPATH` and
`OMNIROUTE_DATA_DIR` come from the root-owned wrapper and can be changed only
by root. The deploy account keeps only what it needs: `~/llmux2` for the
snapshot, the filter and the manifest. The database and key permissions stay as
they are; nothing is widened for `opc`.

## Install

The release installs `bin/dump-omniroute.py` and `bin/refresh-export-host.conf`
(mode `0600`, like the other data files). The release runs as the deploy
account, so the dump is then copied once into the root-owned location above.
Provisioning commands use the site's existing `sudo -n` right; the narrow rule
at the end replaces the producer's own root step.

```sh
cd ~/llmux2
mkdir -p vendor
python3 -m zipfile -e \
  vendor-wheel/apsw-3.51.0.0-cp39-cp39-manylinux_2_28_aarch64.whl vendor
PYTHONPATH="$HOME/llmux2/vendor" python3 -c \
  'import apsw; print(apsw.apswversion())'   # must print 3.51.0.0
```

```sh
sudo -n install -d -o root -g root -m 0755 \
  /usr/local/lib/llmux2-producer /usr/local/lib/llmux2-producer/vendor
sudo -n install -o root -g root -m 0644 \
  ~/llmux2/bin/dump-omniroute.py \
  /usr/local/lib/llmux2-producer/dump-omniroute.py
sudo -n cp -a ~/llmux2/vendor/. /usr/local/lib/llmux2-producer/vendor/
sudo -n chown -R root:root /usr/local/lib/llmux2-producer
sudo -n chmod -R u+rwX,go+rX,go-w /usr/local/lib/llmux2-producer

sudo -n tee /usr/local/libexec/llmux2-dump-omniroute >/dev/null <<'WRAPPER'
#!/bin/sh
set -eu
PYTHONPATH=/usr/local/lib/llmux2-producer/vendor
OMNIROUTE_DATA_DIR=/opt/omniroute/data
export PYTHONPATH OMNIROUTE_DATA_DIR
exec /usr/bin/python3 -B /usr/local/lib/llmux2-producer/dump-omniroute.py
WRAPPER
sudo -n chown root:root /usr/local/libexec/llmux2-dump-omniroute
sudo -n chmod 0755 /usr/local/libexec/llmux2-dump-omniroute

sudo -n tee /etc/sudoers.d/llmux2-dump-omniroute >/dev/null <<'RULE'
opc ALL=(root) NOPASSWD: /usr/local/libexec/llmux2-dump-omniroute
RULE
sudo -n chown root:root /etc/sudoers.d/llmux2-dump-omniroute
sudo -n chmod 0440 /etc/sudoers.d/llmux2-dump-omniroute
sudo -n visudo -cf /etc/sudoers.d/llmux2-dump-omniroute   # must say "parsed OK"
```

A site whose root or database path differs edits the two names **in the
wrapper**, as root; the released script and drop-in keep their defaults
(`/opt/omniroute/data`, `$OMNIROUTE_DATA_DIR/storage.sqlite`).

The boundary is checkable, and worth checking after every release:

```sh
sudo -n /usr/bin/test -O /usr/local/libexec/llmux2-dump-omniroute &&
sudo -n /usr/bin/test -O /usr/local/lib/llmux2-producer/dump-omniroute.py &&
sudo -n /usr/bin/test -O /usr/local/lib/llmux2-producer/vendor
# -O is "owned by the effective user"; here that is root, and opc cannot write
# any of the three, nor /etc/sudoers.d/llmux2-dump-omniroute.
```

## Cutover (site owner's decision, one unit)

1. Prove the dump by hand, before any unit changes:

   ```sh
   sudo -n /usr/local/libexec/llmux2-dump-omniroute \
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

3. Clear the producer declarations the container needed. `producer.env` is read
   by `prune.sh` as the deploy account, so it must not name the root-only
   database or key: `check_producer` requires every declared `PRODUCER_DB` /
   `PRODUCER_KEY` path to be readable by `opc`, and `/opt/omniroute` is not.
   Delete those two lines (and `PRODUCER_CONTAINER` / `PRODUCER_IMAGE`) from
   `producer.env`; the host producer's data directory lives in the root-owned
   wrapper instead. The snapshot and manifest checks in `prune.sh` are untouched.

4. Run the unit once and check the manifest names the host producer:

   ```sh
   systemctl --user start llmux2-prune.service
   "$HOME/llmux2/bin/llmux2-deploy" freshness \
     --snapshot "$HOME/llmux2/export.snapshot.json" \
     --config "$HOME/llmux2/llmux-a.toml" \
     --now "$(date +%s)" \
     --max-age 86400
   python3 -c 'import json,sys;
   print(json.load(open(sys.argv[1]))["source"])' \
     "$HOME/llmux2/export.snapshot.json.manifest.json"   # host-sqlite-dump
   ```

   `--config` is the active slot config, the same file the drop-in resolves from
   `active.json`; `freshness` requires all four arguments.

## Rollback

Restore the container drop-in and reload; the container keeps running until
`omniroute` is removed, and the released `dump-omniroute.js` is still installed:

```sh
cp ~/llmux2/refresh-export.conf.container \
   ~/.config/systemd/user/llmux2-prune.service.d/refresh-export.conf
systemctl --user daemon-reload
```

The container path needs its `PRODUCER_*` declarations back in `producer.env`,
which is why step 3 above is a copy of the old file first.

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
* It never treats an empty table as an error: a table with zero rows is `[]`,
  the same object the container dump writes. Column names come from the schema,
  because APSW finalises a `SELECT` that returns no row.

## Environment

| name | default | meaning |
|---|---|---|
| `OMNIROUTE_DATA_DIR` | `/opt/omniroute/data` | directory holding `storage.sqlite` and `server.env`; set by the root-owned wrapper |
| `PRODUCER_DB` | `$OMNIROUTE_DATA_DIR/storage.sqlite` | the database file, for a site whose path differs |
| `PRODUCER_KEY` | `$OMNIROUTE_DATA_DIR/server.env` | file carrying `STORAGE_ENCRYPTION_KEY=`, else its first non-empty non-comment line |
| `STORAGE_ENCRYPTION_KEY` | — | the passphrase itself; wins over `PRODUCER_KEY` |

`PRODUCER_DB` and `PRODUCER_KEY` exist inside the root wrapper for a site whose
database or key file is somewhere else. They are **not** `producer.env`
declarations: that file is read by `prune.sh` as `opc`, and a root-only path
there is refused before the run. The dump's own defaults need neither.
