---
type: performance
---

Speed up continual harness loading, digest ranking, fingerprinting, and Agents view factory spec counting by sharing one stat-keyed `FileReadCache` across auth, settings, and harness state, streaming SHA-256 fingerprints directly without intermediate JSON allocation, and precomputing lowercased ranking fields once per entry.
