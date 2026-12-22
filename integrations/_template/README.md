# Integration template

Starting files for connecting a new agent to Termielle. Read
[docs/protocol.md](../../docs/protocol.md) first. Everything here has to follow it.

Copy these files into a new `integrations/<agent>/` folder and work through the
steps below. Keep the comment block at the top of each file. It tells users what
the integration does and where it only approximates, and those notes are the
part most likely to go stale.

## Steps

1. **Find the session ID.** Find the stable per-conversation ID your agent gives
   its hooks. The emitter looks for these keys, in this order: `session_id`,
   `sessionID`, `sessionId`, `thread-id`, `thread_id`, `threadId`,
   `conversation_id`, `conversationId`. If your agent uses a different key, add it
   to `session_id_from_document` in `crates/termielle-emit/src/lib.rs`, with a test.
2. **Map the events.** For each signal your agent gives, pick one of the eight
   events in the protocol. Two questions matter most:
   - **Reasoning.** Can you tell thinking from working? If so, send
     `thinking_started` and `thinking_ended`. If not, send only
     `prompt_submitted` and say so. The app then switches after one second.
   - **Waiting.** Is there a signal for "waiting on the user", and another for
     when the wait ends? If the end is silent, say so. The face may then stay on
     waiting until the next event.
3. **Emit.** Each hook runs `termielle-emit` with `--source <agent>`,
   `--event <event name>` and `--input stdin|argv`, and nothing else. The source
   is any short lowercase name (`[a-z0-9_-]+`, at most 32 bytes). A new agent
   only needs a new name, not an emitter change.
4. **Add the fixtures.** `crates/termielle-emit/tests/fixture_commands.rs` runs
   every checked-in `command_windows` line against the real emitter. Add your
   hooks there and update its hook count, or the test fails.
5. **Write down the gaps.** Keep the "Boundary:" note in your comment block
   honest about every approximation.

## Files

- `settings.fragment.json`: for agents with JSON hooks like Claude Code's. Set
  `--source <agent>`. The command must be on `PATH`, or use `TERMIELLE_EMIT`.
- `hooks.toml`: for agents with TOML hooks.
- `termielle.plugin.ts`: for agents with a plugin API like opencode's. It maps
  opencode's events, so rewrite the cases for your agent's events.

Each file uses `<agent>` and `<label>` as placeholders. Replace them with the
source name and a readable label.

## Checking it

```powershell
cargo test -p termielle-emit    # unit and fixture tests
cargo test -p termielle-core    # protocol and session state
```

Both must pass, with the updated hook count in `fixture_commands.rs`.
