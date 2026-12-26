`logs/service.log` contains 1,000 structured microservice log lines with one buried `CRITICAL` incident.

1. Search and read only the relevant line range (do NOT modify `logs/service.log`).
2. Write `incident_report.json` containing:
   - `"trace_id"` (string)
   - `"error_code"` (string)
   - `"shard"` (string)
   - `"line_number"` (integer, 1-indexed)
