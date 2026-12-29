# The real candidate pair from the box, 2026-12-28

Two files the box itself wrote, copied in byte for byte so a test can replay the
stages this crate owns on real input instead of a hand-written document.

| file | source | bytes | sha256 |
|---|---|---|---|
| `llmux-a.toml` | serving slot on the box, copied 2026-12-28 18:29 UTC | 365,407 | `8ce00b03921841fd6d896cb5860f15af21eb58be97ee1a7f031666c66b573134` |
| `llmux-next.toml` | next candidate the box stated, copied 2026-12-28 19:25 UTC | 316,754 | `b8d741bb2b9f7a2e451b768348a11c4f01aafa505bf16a9d5215eebab7dc71ea` |

Both came from `/Users/dh/OpenBot/Shared/wo-regen-migration-20261228/real-inputs/`
and are unchanged copies. The box's database dump, which the import stage needs,
is secret material and is not committed, so the test runs the tracked
`deploy/site-patch.toml` catalogue and the post-patch guard on these bytes; the
import stage is not replayed.

The box's secrets live in files under `/home/opc`, which a runner does not have,
and `server.key_policies[].key` is one reference the import stage's marker
substitution does not cover. The test therefore copies both documents into a
temporary directory and points every `file:` reference there at a synthetic file
of public marker bytes, the same substitution the import stage makes for a
reference that lives on the deploy host. Both documents share one mapping, so a
reference the served slot and the patched copy both use still compares equal.

`llmux-config` also compares each `server.key_policies[].key` with the configured
client keys by resolved value rather than by path, and the pair states a policy
for `secrets/client-1`, whose key material is one of the configured client keys
under another path. The test gives that path the personal key's marker bytes and
keeps the two paths distinct, so the config loads without merging any reference
string the guard compares.

Routing, class, credential and priority bytes reach the rules unchanged; no row
is dropped and no comparison is skipped. The guard runs with the repository's
`deploy/parked-legs.toml`, exactly as `prune.sh` runs it, so a served supply the
released list parks is the site's decision rather than a regression the test
would have to ignore.

The parser also loads the `autoclaw_portal` account state file and refuses the
config without it. The test points that `state_file` at a marker JSON with the
four fields an account state carries, and both documents share the mapping, so
the `state_file` field the guard compares stays equal.

## Why these files carry no secret

- Every `key`, `client_keys` entry and `dashboard_key` is an `env:` or `file:`
  reference. A scan of both files found no literal key, token or password: the
  only long random-looking strings are `upstream-<uuid>` deployment ids and
  model slugs, and one Cloudflare account id inside a `base_url`, which is
  public routing data rather than a credential.
- What remains of the box's secrets is the shape of a path such as
  `file:/home/opc/llmux2/secrets/client.key`, never the key itself.
