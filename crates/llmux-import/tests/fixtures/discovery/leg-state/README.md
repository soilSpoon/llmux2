# Leg state fixtures

Shapes of the runtime leg state file (`llmux-leg-state.toml`, #292) as the
scan reads it with `--leg-state`. All rows are invented; no production file
was read or copied.

| File | What it holds | Expected effect on a `tier: "free"` catalog row |
| --- | --- | --- |
| `cantrust-balance-402.toml` | one `parked` row, `reason = "balance_402"`, for `tencent/hy3` | that id is `billed`, `park=balance_402` |
| `cantrust-mixed.toml` | `balance_402` park, `subscription_only` park, `active`, `manual` park, `candidate` row carrying `balance_402` | only `tencent/hy3` changes; the rest stay `free` |
| `cantrust-deployment-id.toml` | one `parked` row, `reason = "balance_402"`, id `cantrust-hy3` (a deployment id, not a catalog id) | no row changes; `--leg-state` names `cantrust-hy3` on stderr |

A `parked` row counts as evidence whatever its `parked_until`. No code
writes such a row yet, on `main` or on this branch, so a real state file
holds no `balance_402` row today. The writer is a separate PR after #301.
