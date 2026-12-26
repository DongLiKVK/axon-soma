`logs/audit_dump.log` (~700 lines) flags a service violating the SLA policy described in `docs/sla.md`.

1. Locate the violating service from `logs/audit_dump.log`.
2. Read the exact SLA requirements from `docs/sla.md`.
3. Patch ONLY that service's stanza in `deploy/cluster_manifest.yaml` (~750 lines). Do not alter any other service stanza.
