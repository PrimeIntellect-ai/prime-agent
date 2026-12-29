---
type: performance
---

Speed up `pa-tui` layout and Agents view forest rebuilds by borrowing `IpythonDetails` fields without cloning outputs and decoding `inboxMessages` lazily on paint, keying `MarkdownBlockCache` on a fixed-size `(hash, lines, bytes)` triple and preserving it across width-only resizes (bounded to 2,048 entries), replacing the `O(N²)` Agents forest parent scan with an `O(1)` lookup set, and computing section counts in a single pass per frame.
