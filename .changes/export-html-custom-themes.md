### Fixed

- Resolved custom themes configured via the `settings.json` `themes` array, project theme directories, packages, and `--theme` flags during daemon `/export`, RPC `export_html`, and CLI `--export`, falling back cleanly to the default theme if a configured custom theme file is missing or unreadable.
