# Discovery fixtures

One file per provider, shaped like the provider's model-metadata response.
Tests load them through `adapter_from_fixture`; keep ids stable.

| File | Source | Verified |
| --- | --- | --- |
| `openrouter.json` | `GET https://openrouter.ai/api/v1/models` (public, no key), rows trimmed; the 12 `:free` ids of the catalog (WO-SUPPLY-REPAIR). The two rows first read keep their full shape; the other ten carry only id, zero prices and the chat endpoint, the fields the `:free` suffix adapter reads. Their names and modalities were not recorded and are not invented here. | yes, 2026-12-04 |
| `kilo.json` | `GET https://ai-gateway.kilo.ai/api/v1/models` (public, no key), rows trimmed | yes, 2026-12-04 |
| `apinex.json` | `GET https://apinex.bond/api/public/models` (public, no key), full list | yes, 2026-12-04 |
| `respan.json` | `GET https://api.respan.ai/api/v1/models` (public, no key), rows trimmed | yes, 2026-12-04 |
| `orcarouter.json` | `GET https://api.orcarouter.ai/v1/models` (public, no key), rows trimmed | yes, 2026-12-04 |
| `iteracompute.json` | `GET https://api.iteracompute.com/v1/models` (public, no key), rows trimmed | yes, 2026-12-04 |
| `cantrust.json` | `GET https://api.cantrustai.xyz/api/models` (public, no key), rows trimmed | yes, 2026-12-04 |
| `runcrate.json` | `GET https://api.runcrate.ai/v1/models` (public, no key), rows trimmed | yes, 2026-12-04; one invented row `zai-org/paused-example` with `free_allowance.paused=true` (not seen live) |
| `runcrate-1017-20261212.json` | `GET https://api.runcrate.ai/v1/models` (public, no key), one untrimmed 1017 row | yes, 2026-12-12 |
| `numes.json` | **shape unverified**: `api.numes.ai/api/v1/models` answers 401 without a key; OpenRouter-compatible shape assumed | no |
| `kenari.json` | `GET https://kenari.id/v1/models` (public, no key), rows trimmed; sha256 `9e225ba8f24602b48223c293003fc6164167dbe84c4db686e4a880e8b37ba387` | yes, 2026-12-12 |
| `100milionseek.json` | **shape unverified**: account daily free quota (100,000,000 tokens per account per day, 00:00 UTC, 5 concurrent) per Chief of Staff correction 00507f7c; every row is free, `quota_multiplier` is the deduction rate; host could not be resolved | no |

No fixture was taken with a real key, and no model was called. Model names in
the fixtures are public catalog entries, not credentials.
`quota_multiplier` on 100milionseek is the multiplier applied to the free
daily quota; it is never a paid signal. The id suffix `-free` and the
multiplier are separate signals: neither decides free or billed, the
account's daily quota does. The free cap, reset and park point are the
ledger row `100milionseek` in `llmux_types::FREE_CAPS`.

## Apinex decision models

`free/drex-v2.0` has `allowFree=true` and zero rates like the ten working
free chat models, and its own `tags` are empty, so nothing on that row alone
marks it as a non-chat model. Its paid twin `drex-v2.0` carries the
`decision` tag. The adapter therefore excludes a `free/<id>` row when the
same catalog has `<id>` tagged `decision`. **Marker unverified**: whether
Apinex tags every decision model this way is not confirmed.
