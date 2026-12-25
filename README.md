# oms-tool-interact

Opt-in interactive `ask` structured forms, per-session `todo` task checklists, and compaction-surviving `notes` tools for [OMS](https://github.com/Oh-My-Soup/oms-next).

## Tools

### `ask` (`AskTool`)
- **Structured Interactive Questions**: Supports `text`, `select`, `multi_select`, `confirm`, and multi-field `form` inputs with strict JSON schema validation (`deny_unknown_fields`), unique typed field identifiers (`AskFieldId`), and explicit bounds (`CS-37`) on fields, choices, prompt lengths, answer sizes, retry loops, and timeouts.
- **Trusted UI Isolation (`RFC-0001 R16`)**: Dispatches strictly through the non-security `oms_contracts::HostUiRequest` / `HostUiResponse` boundary (`HostUiChannel`). Never touches `TrustedApprovalChannel` or capability approval tokens; ordinary frontends cannot self-approve privileged operations through `ask`.
- **Fail-Closed Headless Execution (`CS-34`)**: Non-interactive and headless sessions (`HeadlessHostUiChannel` or channels reporting `is_interactive() == false`) deny `ask` immediately with `SdkError::CapabilityDenied` instead of silently substituting defaults.
- **Response Verification & Terminal Sanitization**: Enforces exact `request_id` correlation, validates option indices and multi-select replies fail-closed, and strips ANSI/OSC/APC/bidi control sequences (`oms_sdk::sanitize_terminal_text`) before displaying prompts or labels.

### `todo` (`TodoTool`)
- **Per-Session Structured Checklist**: Supports `add`, `update`, `complete`, `remove`, `list`, and `clear` operations scoped by `oms_contracts::SessionId`.
- **Parent/Child Hierarchy & Status Transitions**: Enforces acyclic parent/child relationships with bounded nesting depth, optional group/phase labels, and strict status transition rules across `Pending`, `InProgress`, `Completed`, and `Blocked` (for example, `Blocked` tasks must be unblocked before completion, parents with open children require explicit `cascade` or child completion first, and open/blocked children cannot be attached or reopened under a `Completed` parent).
- **Atomic Persistence & `TodoHud` Snapshot**: Ships pure-Rust `InMemoryTodoStore` and `ConfinedFileTodoStore` (backed by `oms-platform-fs-safe::ConfinedRoot::write_file_atomic` with symlink-free confinement and bounded reads) plus deterministic `TodoHudSnapshot` projection (`project_todo_hud`) for TUI `TodoHud` rendering.

### `notes` (`NotesTool`)
- **Compaction-Surviving Session Notes**: Supports `add`, `list`, `pin`, `remove`, and `clear` bridging directly to `oms_contracts::SessionNote` and `oms_contracts::SessionNoteId`.
- **Contract Bounds & Pinned-First Ordering**: Enforces `oms_contracts::MAX_SESSION_NOTES` (`64`) and `oms_contracts::MAX_SESSION_NOTE_BODY_BYTES` (`16 KiB`), deterministic `pinned DESC, created_at_ms ASC, id ASC` ordering, optional `preserve_pinned` clear mode, and secret scrubbing (`CS-55`) on write and read.
- **Pluggable Backend**: Defines `SessionNotesBackend` for wiring directly into `oms-engine` (`SessionNotesStore` / `SqliteSessionStore`), alongside built-in pure-Rust `InMemoryNotesBackend` and `ConfinedFileNotesBackend`.

## Security Model (RFC-0001 / RFC-0002)

- `#![forbid(unsafe_code)]` across the crate (`CS-15`, `CS-64`).
- Pure-Rust minimal dependency tree (`oms-contracts`, `oms-sdk`, `oms-wire`, `oms-platform-fs-safe`).
- Strict `R16` separation between `HostUiRequest` user forms and `TrustedApprovalChannel` security approvals.
- Fail-closed schema, protocol, transition, and headless checks (`CS-34`), checked arithmetic (`CS-36`), bounded structures (`CS-37`), and secret redaction in persistence, outputs, and `Debug` representations (`CS-54`, `CS-55`, `R19`).

## Development

Requires Rust 1.100.1 with `oms-contracts` and `oms-platform` checked out alongside this repository.

```bash
cargo test --all-features
```

## License

[MIT](LICENSE)
