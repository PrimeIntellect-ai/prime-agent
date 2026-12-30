---
type: performance
---

Speed up CLI `--print`/`--continue`/`--resume` session open via windowed tail loading (`SessionManager::open_fast`, with automatic full-load fallback for non-windowable files and `export_html` unchanged) and fold `/context` tree usage totals through a typed `UsageTotals` accumulator instead of per-entry `serde_json::Value` maps.
