#!/usr/bin/env python3
"""Host-side replacement for `podman exec omniroute node -` + dump-omniroute.js.

Contract (the same shape as the container dump the prune consumed):
  * stdout: one JSON object, keys = the eight OmniRoute tables, values = arrays
    of row objects with the table's own column names.
  * every `enc:v1:<iv-hex>:<ct-hex>:<tag-hex>` string is decrypted in place, at
    the top level and inside JSON-encoded string columns (the dump's `key_value`
    `dashboardMfa/state` carries one nested occurrence).
  * stderr: one line of counts only. No value, no key is ever printed.
  * exit 0 only when every encrypted field decrypted. A failed authentication
    tag means the derived key is wrong, and a wrong key must stop the prune
    instead of feeding a snapshot of ciphertext to the importer.
  * the database is opened read-only and read inside one transaction, so the
    eight tables come from one consistent view of a live WAL database.

Environment (values are never printed):
  OMNIROUTE_DATA_DIR       directory holding storage.sqlite and server.env
                           (default /opt/omniroute/data)
  PRODUCER_DB              full path of the SQLite file
                           (default: $OMNIROUTE_DATA_DIR/storage.sqlite)
  PRODUCER_KEY             file holding the passphrase: a
                           `STORAGE_ENCRYPTION_KEY=` line, else the first
                           non-empty line (default: $OMNIROUTE_DATA_DIR/server.env)
  STORAGE_ENCRYPTION_KEY   the passphrase itself (wins over PRODUCER_KEY)

Host facts this file depends on (measured on the box 2026-12-29): stdlib
`sqlite3` is 3.34.1 and refuses the live schema (`malformed database schema
(memory_fts_au)`); APSW 3.51.0.0 from the vendored wheel reads it read-only
(the wheel name, version and sha256 are in deploy/producer/HOST.md);
`cryptography` 36.0.1 provides AES-GCM; `hashlib.scrypt` is present. Node's
`crypto.scryptSync(pass, salt, 32)` defaults to N=16384, r=8, p=1.
"""
import hashlib
import json
import os
import sys

SALT = b"omniroute-field-encryption-v1"
TABLES = (
    "provider_connections",
    "provider_nodes",
    "api_keys",
    "combos",
    "model_combo_mappings",
    "key_value",
    "model_context_overrides",
    "model_capability_overrides",
)


def data_dir():
    return os.environ.get("OMNIROUTE_DATA_DIR", "/opt/omniroute/data")


def database_path(directory):
    return os.environ.get("PRODUCER_DB") or os.path.join(directory, "storage.sqlite")


def clean(value):
    value = value.strip()
    if len(value) >= 2 and value[0] == value[-1] and value[0] in "\"'":
        value = value[1:-1]
    return value


def read_key(directory):
    key = os.environ.get("STORAGE_ENCRYPTION_KEY")
    if key:
        return key, "env"
    path = os.environ.get("PRODUCER_KEY") or os.path.join(directory, "server.env")
    with open(path, "rb") as handle:
        lines = handle.read().decode("utf-8", "replace").splitlines()
    for line in lines:
        text = line.strip()
        if text.startswith("STORAGE_ENCRYPTION_KEY="):
            return clean(text.split("=", 1)[1]), path
    for line in lines:
        text = line.strip()
        if text and not text.startswith("#"):
            return clean(text), path
    raise SystemExit("dump-omniroute: %s carries no passphrase" % path)


class FieldCipher:
    def __init__(self, passphrase):
        from cryptography.hazmat.primitives.ciphers.aead import AESGCM

        self._aead = AESGCM(
            hashlib.scrypt(passphrase.encode(), salt=SALT, n=16384, r=8, p=1, dklen=32)
        )
        self.ok = 0
        self.failed = 0
        self.nested_cells = 0

    def decrypt(self, value):
        try:
            iv_hex, ct_hex, tag_hex = value[7:].split(":")
            plain = self._aead.decrypt(
                bytes.fromhex(iv_hex), bytes.fromhex(ct_hex) + bytes.fromhex(tag_hex), None
            )
        except Exception:  # noqa: BLE001 - any failure means the key or the field shape is wrong
            self.failed += 1
            return value
        self.ok += 1
        return plain.decode("utf-8")

    def walk(self, value):
        if isinstance(value, str):
            if value.startswith("enc:v1:"):
                return self.decrypt(value)
            if value[:1] in ("[", "{"):
                try:
                    document = json.loads(value)
                except ValueError:
                    return value
                self.nested_cells += 1
                return json.dumps(self.walk(document), separators=(",", ":"), ensure_ascii=False)
            return value
        if isinstance(value, (list, tuple)):
            return [self.walk(item) for item in value]
        if isinstance(value, dict):
            return {name: self.walk(item) for name, item in value.items()}
        return value


def main():
    import apsw

    directory = data_dir()
    passphrase, source = read_key(directory)
    database = database_path(directory)
    cipher = FieldCipher(passphrase)
    connection = apsw.Connection(
        database, flags=apsw.SQLITE_OPEN_READONLY | apsw.SQLITE_OPEN_URI
    )
    cursor = connection.cursor()
    cursor.execute("BEGIN")  # one view across all eight tables of a live WAL db
    document = {}
    counts = []
    for table in TABLES:
        # Column names come from the schema, never from the cursor: APSW finalises
        # a SELECT that returns no row, and `getdescription()` then raises
        # ExecutionCompleteError. A table with zero rows is `[]`, exactly what the
        # container dump writes, and the repository's own import fixture already
        # carries one (`model_combo_mappings: 0`). An empty table is not a failure.
        names = [info[1] for info in cursor.execute("PRAGMA table_info(%s)" % table)]
        cursor.execute("SELECT * FROM %s" % table)
        rows = []
        for row in cursor:
            record = dict(zip(names, row))
            for name in names:
                record[name] = cipher.walk(record[name])
            rows.append(record)
        document[table] = rows
        counts.append("%s=%d" % (table, len(rows)))
    cursor.execute("COMMIT")
    connection.close()
    sys.stderr.write(
        "rows: %s decrypt_ok=%d decrypt_fail=%d nested_cells=%d key_from=%s\n"
        % (" ".join(counts), cipher.ok, cipher.failed, cipher.nested_cells, source)
    )
    # The check precedes the write. A caller that redirects stdout publishes
    # whatever arrives before the process exits, so a wrong key or a tampered
    # tag must leave stdout empty instead of handing ciphertext to the filter.
    if cipher.failed:
        raise SystemExit(
            "dump-omniroute: %d encrypted field(s) did not authenticate; the derived key is wrong "
            "and the snapshot must not be written" % cipher.failed
        )
    sys.stdout.write(json.dumps(document, separators=(",", ":"), ensure_ascii=False))


if __name__ == "__main__":
    main()
