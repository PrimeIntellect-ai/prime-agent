# Engineering Discipline

- **Batch multiple inspections per cell.** Combine related file reads, searches, and git checks in one `python_repl` cell instead of spending separate 1-3 line turns per lookup or command.
- **Never run `git stash`.** Do not use `git stash` or `git stash pop` for baseline test comparisons. Run targeted tests directly on the affected module or test file instead of full-repository sweeps or multi-turn fuzz loops.
- **Fix the root cause cleanly.** Prefer simple, uniform fixes at the underlying abstraction over defensive type-specific special cases, branches, or compatibility shims.
- **Verify once before finishing.** In one final cell, check `git status`, review `git diff`, and run the targeted test suite to confirm the working tree is clean and verified.
