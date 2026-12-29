# The 2026-12-29 box candidate, with the duplicated alias cleared

`llmux-dup-alias-cleared.toml` is the box's own next candidate from
`Shared/wo-omniroute-removal-20261229/raw/p1diag/llmux-next.toml`, copied in
byte for byte except for one edit:

| file | sha256 | bytes |
|---|---|---|
| box `llmux-next.toml` (post-site-patch) | `dd46abb22b94bd4580a1b6a2328e144f9f4f313f1c5c52816bc430043140503a` | 217,771 |
| `llmux-dup-alias-cleared.toml` | `4ce561f3853783a3c6425527ba0d09735523d21076521a35bc942e50b1139873` | 217,743 |

The edit clears the scorched spelling so the declared rule can put it back:

```diff
-aliases = ["cfpd/zai-org/glm-4.7-flash"]
+aliases = []
 name = "cfp/zai-org/glm-4.7-flash"
```

`deploy/site-patch.toml` declares
`[alias_any] "cfp/zai-org/glm-4.7-flash" = ["cfpd/zai-org/glm-4.7-flash"]`.
The box ran that rule on an input where both models carried no aliases; the
model `glm-4.7-flash` already answers to `cfpd/zai-org/glm-4.7-flash`, so the
patched candidate had one spelling owned twice and `llmux-server --check`
refused it with `model names and aliases must be nonempty and globally unique`.
Clearing that one array is the inverse of the rule, so a test can run the
tracked stage on the box's input and observe the duplicate come back.

Nothing else is edited: the other alias arrays the stage had written stay, so
the test also exercises a rerun over real output.

## Why this file carries no secret

- Every `key`, `client_keys` entry, `dashboard_key`, oauth `refresh_token`,
  autoclaw `app_id`/`app_key` is an `env:` or `file:` reference. A scan for
  literal keys found none; the long random-looking strings are upstream model
  identifiers and credential ids.
- `server.key_policies[].key` values are `file:` references.
- The one `state_file` is a box path, not contents.

The test copies both this file and the tracked `deploy/site-patch.toml` into a
temporary directory and points every `file:` reference at a file of public
marker bytes. `llmux-config` compares a key policy with `server.client_keys` by
resolved value, so `secrets/client-1` receives the same marker bytes as
`secrets/client-personal.key`; every other reference gets its own marker. The
autoclaw `state_file` receives a marker JSON. No account is read and no
credential leaves the temp directory.
