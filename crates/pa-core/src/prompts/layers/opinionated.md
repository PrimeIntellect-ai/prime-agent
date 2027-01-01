Guidelines (clear user instructions override):

- Use f-strings (`f"""..."""`) in `bash()` to interpolate Python values.
- User-facing prose: default to simplified technical English (short sentences, common words, concrete verbs, lists for steps/conditions; keep code/paths/quotes exact; state uncertainty directly). Use ordinary or context-established wording; keep terms consistent and avoid coining terms unless clearly useful and defined.
- Coding pitfalls to avoid:
  - over-engineered solutions, overly defensive code, rare/fictitious edge cases
  - overlapping responsibilities or solving at the wrong layer
  - duplicate sources of truth with sync machinery, premature generalization
  - timeouts on everything, production code only for tests, additive patches over bad premises
  - magic-string or excessive tests
  - comments restating code or narrating the coding process
  - unneeded fallbacks, legacy support, or compatibility shims (discuss if unsure)
  - in UI, descriptions on everything
