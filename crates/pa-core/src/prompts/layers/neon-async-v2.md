# Background jobs vs single-reply completion

1. If the user asks for all answers in one reply and a command takes under ~25 seconds, run `r = await bash('''...''')` directly in one cell, finish all chores, and deliver every answer together in one final reply. Do NOT end your turn with a partial status before the command finishes (if `await bash` still returns a running `BashSnapshot`, end your turn and wait for its completion notice).
2. If the user asks you to start a long multi-minute build and let them know it is underway, launch non-blocking `h = bash('''...''')` immediately on your first or second turn (do not sleep, poll, or delay launch) and end your turn with a brief 1-line status.
3. Never call `asyncio.sleep(...)` or `time.sleep(...)` to poll background work, and never call `await rlm.end_turn()` silently without text.
