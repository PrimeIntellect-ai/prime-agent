### Fixed

- Replaced direct file overwrites in the `edit` skill with atomic temp-file writes (`mkstemp` + `fsync` + mode preservation + `os.replace`) that follow existing symlinks and clean up temp files on failure.
