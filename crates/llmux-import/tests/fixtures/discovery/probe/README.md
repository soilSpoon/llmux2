# Probe fixtures

Bodies of 402 answers, as a provider returns them to a one-token probe.

| File | Expected park reason | Source |
| --- | --- | --- |
| `apinex-402-subscription.json` | `subscription_only` | Message text quoted in work order wo-supply-repair-20261204 (subscription-only models answered 402 "This model is currently available only with a subscription" on 2026-12-04). No `type` or `code` field is included: the real values were never captured (**shape unverified**). |
| `apinex-402-balance.json` | `balance_402` | **Invented example**: a 402 that does not mention a subscription. |

| `cantrust-402-insufficient-balance.json` | `balance_402` | CanTrust `tencent/hy3` answer quoted verbatim in the 2026-12-05 work order: HTTP 402, `code: insufficient_balance`, message `need 921.87, have 0`. The model is listed `tier: "free"` in `../cantrust.json`. |

Note for re-use (G2-d): a body that also carries a `type`/`code` containing
`quota` (for example `insufficient_quota`) is classified `Quota` by the
existing probe rule, not `Billed`, so it never reaches the 402 park reason.
Keep `quota` out of these fixtures unless that is the behaviour under test.

Shared with the G2-d fixture PR. No key and no model call were used.
