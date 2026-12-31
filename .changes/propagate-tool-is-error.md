### Fixed

- Propagated `is_error` from `ToolExecutionResult` through `AgentToolResult`, `ToolExecutionEnd`, and `ToolResultMessage` so failing `python_repl` cells emit `isError: true` and report `status: "failed"` in ACP `tool_call_update` events while preserving full tracebacks.
