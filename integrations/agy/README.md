# Antigravity CLI (agy)

`agy` is Google's terminal coding agent. It reads its hooks from a JSON file,
either `.agents/hooks.json` in the workspace or `~/.gemini/config/hooks.json` for
all workspaces. Merge the object from `hooks.fragment.json` into one of them, and
every agy conversation shows up in Termielle.

The installer does this for you when it finds a `.gemini` folder or `agy` on
`PATH`.

## Use an absolute path

agy only runs hook commands given as absolute paths. A relative path resolves
against wherever the session started, and fails with exit code 127.

So the fragment contains the placeholder `{{TERMIELLE_EMIT}}` instead of
`termielle-emit.exe`. When merging by hand, replace it with the emitter's full
path. For a normal install, that's
`%LOCALAPPDATA%\Termielle\bin\termielle-emit.exe`. The installer fills it in.

## Events

| agy hook | Event | Face |
| --- | --- | --- |
| `PreInvocation` | `thinking_started` | thinking |
| `PostInvocation` | `thinking_ended` | working |
| `Stop` | `turn_completed` | ready, then idle |

Each model call shows as thinking, and the tool work between calls as working.
`Stop` fires when the agent's loop ends, which completes the turn.

## Limits

- **Thinking means "a model call is running".** agy reports model calls, not
  reasoning steps, so this is coarser than opencode's.
- **No failures.** agy has no failure event, so `turn_failed` is never sent.
- **No permission prompts.** agy's only way to see one is a `PreToolUse` hook
  that answers it, and the emitter never answers. A prompt shows as working until
  the next model call or the end of the turn.
- **Session IDs** come from `session_id`, or from `conversationId` on `Stop`.
