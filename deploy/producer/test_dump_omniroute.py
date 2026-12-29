#!/usr/bin/env python3
"""Contract test for `dump-omniroute.py`, run by the producer-host-dump workflow.

The test builds a synthetic eight-table database whose fields carry `enc:v1:`
values (one occurrence nested inside a JSON string column), encrypts them
independently of the script with the published key schedule (scrypt N=16384,
r=8, p=1 over a 32-byte key, AES-256-GCM), and runs the script the way the
drop-in does. The cases prove:

  1. all eight tables come out with every field decrypted, byte for shape;
  2. a wrong key or a tampered tag exits non-zero and writes no snapshot, so
     ciphertext can never reach the importer;
  3. no passphrase and no plaintext secret reaches stderr;
  4. `OMNIROUTE_DATA_DIR`, `PRODUCER_DB` and `PRODUCER_KEY` are the names the
     drop-in and a site's `producer.env` use.

The synthetic values below are examples, not site data.
"""
import hashlib
import json
import os
import re
import sqlite3
import subprocess
import sys
import tempfile

from cryptography.hazmat.primitives.ciphers.aead import AESGCM

SALT = b"omniroute-field-encryption-v1"
PASSPHRASE = "synthetic-passphrase-not-a-secret"
SECRET = "synthetic-api-key-value"
SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "dump-omniroute.py")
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
EXPECTED = {
    "provider_connections": [{"id": "provider_connections-1", "payload": "plain-provider_connections"}],
    "provider_nodes": [{"id": "provider_nodes-1", "payload": "plain-provider_nodes"}],
    "api_keys": [{"id": "api_keys-1", "secret": SECRET}],
    "combos": [{"id": "combos-1", "payload": "plain-combos"}],
    "model_combo_mappings": [{"id": "model_combo_mappings-1", "payload": "plain-model_combo_mappings"}],
    "key_value": [{"key": "dashboardMfa", "value": '{"state":"mfa-enabled"}'}],
    "model_context_overrides": [{"id": "model_context_overrides-1", "payload": "plain-model_context_overrides"}],
    "model_capability_overrides": [
        {"id": "model_capability_overrides-1", "payload": "plain-model_capability_overrides"}
    ],
}


def derived_key(passphrase):
    return hashlib.scrypt(passphrase.encode("utf-8"), salt=SALT, n=16384, r=8, p=1, dklen=32)


def encrypt(passphrase, plaintext):
    """The producer's inverse: same key schedule, a fresh 96-bit nonce."""
    iv = os.urandom(12)
    sealed = AESGCM(derived_key(passphrase)).encrypt(iv, plaintext.encode("utf-8"), None)
    return "enc:v1:%s:%s:%s" % (iv.hex(), sealed[:-16].hex(), sealed[-16:].hex())


def build(path, passphrase=PASSPHRASE, empty=()):
    """A synthetic eight-table database. `empty` names tables left at zero rows,
    the shape the repository's own import fixture already carries."""
    connection = sqlite3.connect(path)
    for table in TABLES:
        if table == "key_value":
            columns = "key TEXT, value TEXT"
        elif table == "api_keys":
            columns = "id TEXT, secret TEXT"
        else:
            columns = "id TEXT, payload TEXT"
        connection.execute("CREATE TABLE %s (%s)" % (table, columns))
    for table in TABLES:
        if table in empty:
            continue
        if table == "key_value":
            value = json.dumps({"state": encrypt(passphrase, "mfa-enabled")})
            connection.execute("INSERT INTO key_value (key, value) VALUES (?, ?)", ("dashboardMfa", value))
        elif table == "api_keys":
            connection.execute(
                "INSERT INTO api_keys (id, secret) VALUES (?, ?)",
                ("api_keys-1", encrypt(passphrase, SECRET)),
            )
        else:
            connection.execute(
                "INSERT INTO %s (id, payload) VALUES (?, ?)" % table,
                ("%s-1" % table, encrypt(passphrase, "plain-%s" % table)),
            )
    connection.commit()
    connection.close()


def run(directory, extra=None):
    environment = {
        name: value
        for name, value in os.environ.items()
        if name not in ("STORAGE_ENCRYPTION_KEY", "PRODUCER_DB", "PRODUCER_KEY", "OMNIROUTE_DATA_DIR")
    }
    environment["OMNIROUTE_DATA_DIR"] = directory
    environment.update(extra or {})
    return subprocess.run(
        [sys.executable, "-B", SCRIPT], capture_output=True, text=True, env=environment
    )


def failures_in(stderr):
    match = re.search(r"decrypt_fail=(\d+)", stderr)
    assert match, "the producer must report its decrypt counts: %s" % stderr
    return int(match.group(1))


def case_round_trip():
    with tempfile.TemporaryDirectory() as directory:
        build(os.path.join(directory, "storage.sqlite"))
        result = run(directory, {"STORAGE_ENCRYPTION_KEY": PASSPHRASE})
        assert result.returncode == 0, "the producer failed: %s" % result.stderr
        observed = json.loads(result.stdout)
        assert observed == EXPECTED, "the decrypted dump differs from the expected shape"
        assert failures_in(result.stderr) == 0, result.stderr
        assert "nested_cells=1" in result.stderr, "the nested JSON column was not exercised: %s" % result.stderr
        assert PASSPHRASE not in result.stderr, "the passphrase leaked to stderr"
        assert SECRET not in result.stderr, "a plaintext secret leaked to stderr"


def case_empty_tables():
    # One empty table must be the container dump's empty array, and the
    # repository's own import fixture already carries an empty table
    # (`model_combo_mappings: 0`).
    with tempfile.TemporaryDirectory() as directory:
        build(os.path.join(directory, "storage.sqlite"), empty=("model_capability_overrides",))
        result = run(directory, {"STORAGE_ENCRYPTION_KEY": PASSPHRASE})
        assert result.returncode == 0, "an empty table stopped the producer: %s" % result.stderr
        observed = json.loads(result.stdout)
        assert observed["model_capability_overrides"] == [], observed["model_capability_overrides"]
        for table in TABLES:
            if table != "model_capability_overrides":
                assert observed[table] == EXPECTED[table], table
        assert failures_in(result.stderr) == 0, result.stderr

    # Every table empty: the same contract with no row anywhere to describe a
    # single column, so no metadata may be requested from a finished cursor.
    with tempfile.TemporaryDirectory() as directory:
        build(os.path.join(directory, "storage.sqlite"), empty=TABLES)
        result = run(directory, {"STORAGE_ENCRYPTION_KEY": PASSPHRASE})
        assert result.returncode == 0, "an all-empty database stopped the producer: %s" % result.stderr
        observed = json.loads(result.stdout)
        assert list(observed) == list(TABLES), observed
        assert all(observed[table] == [] for table in TABLES), observed
        assert failures_in(result.stderr) == 0, result.stderr


def case_wrong_key_stops_without_a_snapshot():
    with tempfile.TemporaryDirectory() as directory:
        build(os.path.join(directory, "storage.sqlite"), passphrase="a-different-passphrase")
        result = run(directory, {"STORAGE_ENCRYPTION_KEY": PASSPHRASE})
        assert result.returncode != 0, "a wrong key must stop the producer: %s" % result.stderr
        assert result.stdout.strip() == "", "a wrong key wrote a snapshot of ciphertext to stdout"
        assert failures_in(result.stderr) > 0, result.stderr
        assert "must not be written" in result.stderr, result.stderr


def case_tampered_tag_stops_without_a_snapshot():
    with tempfile.TemporaryDirectory() as directory:
        database = os.path.join(directory, "storage.sqlite")
        build(database)
        connection = sqlite3.connect(database)
        value = connection.execute("SELECT secret FROM api_keys").fetchone()[0]
        tampered = value[:-1] + ("0" if value[-1] != "0" else "1")
        connection.execute("UPDATE api_keys SET secret = ?", (tampered,))
        connection.commit()
        connection.close()
        result = run(directory, {"STORAGE_ENCRYPTION_KEY": PASSPHRASE})
        assert result.returncode != 0, "a tampered tag must stop the producer: %s" % result.stderr
        assert result.stdout.strip() == "", "a tampered tag wrote a snapshot of ciphertext to stdout"
        assert failures_in(result.stderr) == 1, result.stderr


def case_environment_names():
    with tempfile.TemporaryDirectory() as directory:
        data = os.path.join(directory, "omniroute-data")
        os.makedirs(data)
        database = os.path.join(data, "storage.sqlite")
        build(database)
        with open(os.path.join(data, "server.env"), "w", encoding="utf-8") as handle:
            handle.write('SERVER_PORT=4000\nSTORAGE_ENCRYPTION_KEY="%s"\n' % PASSPHRASE)
        result = run(data)
        assert result.returncode == 0, result.stderr
        assert ("key_from=%s" % os.path.join(data, "server.env")) in result.stderr, result.stderr
        assert PASSPHRASE not in result.stderr, "the passphrase leaked to stderr"

        key_file = os.path.join(directory, "producer.key")
        with open(key_file, "w", encoding="utf-8") as handle:
            handle.write("  %s  \n" % PASSPHRASE)
        moved = os.path.join(directory, "live.sqlite")
        os.rename(database, moved)
        result = run(
            os.path.join(directory, "no-such-directory"),
            {"PRODUCER_DB": moved, "PRODUCER_KEY": key_file},
        )
        assert result.returncode == 0, result.stderr
        assert ("key_from=%s" % key_file) in result.stderr, result.stderr
        assert json.loads(result.stdout) == EXPECTED


CASES = (
    ("round_trip", case_round_trip),
    ("empty_tables", case_empty_tables),
    ("wrong_key", case_wrong_key_stops_without_a_snapshot),
    ("tampered_tag", case_tampered_tag_stops_without_a_snapshot),
    ("environment_names", case_environment_names),
)


def main():
    failed = 0
    for name, case in CASES:
        try:
            case()
        except Exception as error:  # noqa: BLE001 - any escape is a failed case
            failed += 1
            print("FAIL %s: %s" % (name, error))
        else:
            print("PASS %s" % name)
    if failed:
        raise SystemExit("%d producer contract case(s) failed" % failed)
    print("all %d producer contract cases passed" % len(CASES))


if __name__ == "__main__":
    main()
