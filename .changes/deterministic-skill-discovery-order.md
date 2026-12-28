### Fixed

- Sorted `read_dir` entries deterministically during skill discovery so `<available_skills>` ordering no longer depends on filesystem enumeration order and stays stable for prompt caching.
