# The real candidate pair from the box, 2026-12-28

Two files the box itself wrote, copied in byte for byte so a future replay can
run the stages this crate owns on real input instead of a hand-written document.

| file | source | bytes | sha256 |
|---|---|---|---|
| `llmux-a.toml` | serving slot on the box, copied 2026-12-28 18:29 UTC | 365,407 | `8ce00b03921841fd6d896cb5860f15af21eb58be97ee1a7f031666c66b573134` |
| `llmux-next.toml` | next candidate the box stated, copied 2026-12-28 19:25 UTC | 316,754 | `b8d741bb2b9f7a2e451b768348a11c4f01aafa505bf16a9d5215eebab7dc71ea` |

Both came from `/Users/dh/OpenBot/Shared/wo-regen-migration-20261228/real-inputs/`
and are unchanged copies; the hashes above are of the committed bytes.

The box's database dump, which its import stage reads, is secret material and is
not committed. A replay has to run the stage order `prune.sh` runs: the importer
writes the candidate from the box's export with the serving slot as the trusted
copy, the tracked `deploy/site-patch.toml` applies the declared rules, and the
guard decides the result. The lanes, classes, credentials, priorities, expiries
and rules here are the box's own.

The box's secrets live in files under `/home/opc`, which a runner does not have,
and `server.key_policies[].key` is one reference an import stage's marker
substitution does not cover. A replay copies both documents into a temporary
directory and points every `file:` reference there at a file of public marker
bytes, and the `autoclaw_portal` `state_file` at a marker JSON. Both documents
share one mapping, so a reference the served slot and the candidate both use
still compares equal.

`llmux-config` also compares each `server.key_policies[].key` with the configured
client keys by resolved value rather than by path, and the pair states a policy
for `secrets/client-1`, whose key material is one of the configured client keys
under another path. A replay gives that path the personal key's marker bytes and
keeps the two paths distinct, so the config loads without merging any reference
string the guard compares.

Routing, class, credential and priority bytes reach the rules unchanged; no row
is dropped and no comparison is skipped.

## Why this directory carries no test

The replay that was written for these bytes — import from the repository's
synthetic export, then `deploy/site-patch.toml`, then the trusted guard — does
not pass, and the refusal is about the input, not about the guard's rule: the
synthetic export defines 26 credentials, while 14 patched deployments name one
of the box's own (`opendesign-key`, `alibaba-key`, `packet-key`,
`openrouter-key`, …), so the candidate is not loadable before the free-route
guard reads a lane. Reproducing the box's catalogue needs the box's own export,
which is secret material. The test was therefore not committed, and these bytes
stay here as the input for the run that does have it.

## Why these files carry no secret

- Every `key`, `client_keys` entry and `dashboard_key` is an `env:` or `file:`
  reference. A scan of both files found no literal key, token or password: the
  only long random-looking strings are upstream model identifiers and
  credential IDs.
- `server.key_policies[].key` values are `file:` references as well.
- Credential `state_file` values are box paths, not contents; the test supplies
  public marker state and never reads an account.
