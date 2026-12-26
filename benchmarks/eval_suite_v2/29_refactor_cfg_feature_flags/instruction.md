Upgrade `flags/flags.json`, `flags/evaluator.py`, and `flags/router.py` so flags support:
- Legacy plain booleans (`true` / `false`).
- Rollout objects (`{"enabled": true, "rollout_pct": 50}`).
- Environment variable overrides (`FLAG_<UPPER_NAME>=1|0|true|false`).
