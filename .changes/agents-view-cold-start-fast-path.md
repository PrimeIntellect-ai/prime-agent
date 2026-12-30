---
type: performance
---

Speed up cold-start Agents view loading by caching compact root metadata in `<sessions_dir>/catalog-index.json`, folding uncached roots in parallel, moving `reconcile_family` off the critical listing path, and loading passive RLM descendants lazily on expand or search (`includePassiveChildren: false` / `rootSessionFile`).
