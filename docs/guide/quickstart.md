# quickstart

Open a terminal in any project directory and run:

```bash
kage
```

The first launch connects a provider: kage opens a provider picker and
prompts for an API key. Env vars like `ANTHROPIC_API_KEY` also work, so
you can set one and restart instead. After connecting, you land in the
interactive TUI. The cursor sits in the input box at the bottom of
the screen, ready for your prompt.

The kage cat sits on the input box. In a short window it only looks over
the edge, and it stays away when there is no room. The start card next
to it shows the version, your three most recent sessions (`ctrl+s` opens
the session picker to resume one), startup notices such as a missing or
expiring credential with the `/login` command that fixes it, and a tip.
In a small window the tip goes first and then the sessions. The cat and
the card go away once the conversation starts.

The lower edge of the box names the permission mode, the model and the
thinking level. Until you pick a level, kage uses `high` or the nearest
one the model accepts.

## a first turn

Type a question or a task and press `enter`:

```
explain what this repository does in one paragraph
```

The assistant streams its response into the conversation buffer above
the input box. Each tool call is one row that starts with what it
did, such as `Read Cargo.toml`, `Ran cargo test` or
`Edited src/lib.rs (+1 -1)`, with its duration on the right. A shell
command shows the tail of its output and an edit shows its diff. A
run of reads, listings and searches folds into one `Explored` row.
`ctrl+o` expands the focused row. Thinking shows as `Thinking (2s)`
while it streams, then folds to `Thought for 3s`.

While kage works, the upper edge of the input box says what it is doing
and for how long. Interrupt the run with `esc` or `ctrl+c` on an empty
prompt. Quit with `ctrl+q`, by typing `/quit`, or with `ctrl+c` twice
on an idle, empty prompt.

## finding your way around

The empty prompt shows `Ask kage anything`. The left side of the
footer below the box always says what the next keys do, such as
`? for shortcuts` and `/ for commands` on an idle, empty prompt.
While a picker, dialog or popup is open, it shows that layer's
keys instead. The right side shows the context use, the tokens and the
cost. These prefixes work on an empty prompt:

- `/` runs a command instead of sending a prompt: `/swarm on`,
  `/theme set <name>`, and so on. Typing `/` also completes: a popup
  lists every command with its argument hint, filtered as you type,
  argument positions offer their values, and `enter` accepts the
  highlighted one. Submitted commands land in the prompt history.
- `!` switches to shell mode (see below).
- `?` opens the keyboard reference overlay. `/help` opens it too.

Type `@` anywhere in the prompt to complete a file path under the
working directory. `enter` or `tab` accepts the highlighted path. This
only inserts the text, such as `@src/main.rs`. The file is not
attached, so the model sees the path and reads the file with its tools
when it needs to.

## editing and navigation

The prompt is always editable: type, then press `enter` to send.
Press `shift+enter` to insert a newline instead (`alt+enter` also
works, for terminals that do not report `shift+enter`). Readline keys
work (`ctrl+a`/`ctrl+e` line start/end, `ctrl+u`/`ctrl+k` kill,
`ctrl+/` undo), and `up`/`down` walk your prompt history. `esc` never
clears the draft: while kage works it interrupts the run, and while
idle it clears an active search highlight, with a second `esc`
opening the rewind picker. To clear the prompt, use the readline
kills (`ctrl+u` to the line start, `ctrl+k` to the line end, `ctrl+w`
for the previous word). `ctrl+g` opens the whole draft in an external
editor (`$VISUAL` or `$EDITOR`) for longer prompts.
`alt+t` cycles through the thinking levels the model accepts, and
`shift+tab` steps through the [permission modes](/guide/permissions):
Ask First, Accept Edits and Plan. In [plan mode](/guide/plan-mode) the
agent investigates and presents a plan, and nothing changes until you
approve it. Terminals that do not send `shift+tab` can use
`/permission`.

Prefer vim? Set `editor = "vim"` under `ui` in kage.config.stav (or
toggle it in `/settings`) to get normal/insert/visual modes with
motions, operators, and registers. In vim mode, `esc` enters Normal
mode, `:` opens the command line there, and `?` opens the keyboard
reference.

## dialogs, pickers and menus

Every dialog, picker and menu opens on top of the input box, as wide as
the box and joined to it. The upper edge names it and shows facts such
as `4 of 48`, a band marks the selected row, and the footer lists the
keys that work in it. `esc` closes it.

When a tool call or a question waits for you, the box itself turns into
the request.

## reading the conversation

Everything lines up in one column, with a mark in front of what is not
plain text:

| Mark | Meaning |
| --- | --- |
| `◆` | your prompt |
| `◇` | a thought. The diamond fills and empties while kage is thinking |
| `●` / `✗` | a tool call that worked or failed |
| a turning half moon | a tool call in progress |
| `○` | a tool call that has not started yet |
| `?` | a tool call that waits for your approval |
| `•` | a notice |
| `⊘` | a call you denied or interrupted |
| `!` | a warning |
| `$` | a command you ran with `!` |

When a turn ends, a last row shows how long it took, when it was done and
what it changed, such as `Worked for 1m 12s · done 16:32 · 2 files +14 -3`.
A turn of under 30 seconds that changed no file has no such row, unless a
[plugin](/plugins/) has something to tell about it.

In a low window the rows of tool calls show less of their output, down
to the header alone. `ctrl+o` still unfolds them.

A reply that arrives in bursts is shown at an even pace, and its end is
never held back. A table shows once it is complete. Until then one line
counts its rows.

To stop everything that moves and show text the moment it arrives, set
`motion = false` under `ui` in kage.config.stav, or turn `motion` off in
`/settings`.

## sending while kage works

You can keep typing during a run. `enter` steers: the prompt joins
the running turn after the current tool call, images included. `tab`
queues: the prompt waits and starts a new run when the current one
ends. Prompts waiting for delivery show above the input, marked
`after the current tool call` or `when this run ends`, until kage
takes them. See
[keybindings](/guide/keybindings#sending-while-kage-works).

## agents

For work that needs many tool calls, such as mapping a large codebase
or running a test suite, kage can start agents: separate sessions that
each work on one task and reply with the result. Several agents run
at the same time. Each shows as a live `Agent` row, the run
status counts them, and a list above the input keeps the running ones in
view. Click a row in that list, or pick one in the agents list
(`ctrl+t`), to open that agent, read its transcript and steer it.
`esc` on an empty prompt comes back. Interrupting the
main run stops its agents too. See [agents](/guide/agents), including
how to write your own.

## approving tool calls

By default kage reads, searches and edits files in your project on its
own, and asks before it runs a command or an MCP tool. When a call needs
your approval, a panel replaces the input box:

```text
╭─── ▐▌ ▐▌  Run this command? ──────────────────────────────────╮
│   $ cargo test -p parser                                      │
│                                                               │
│ › y  Yes                                                      │
│   s  Yes, and allow shell for the rest of this session        │
│   a  Yes, and always allow shell  saved for later sessions    │
│   n  No                                                       │
│   t  No, and tell kage what to do instead                     │
╰───────────────────────────────────────────────────────────────╯
```

Press the letter of an answer, or move with `up`/`down` and press
`enter`. `esc` answers no. `t` lets you type what kage should do
instead. Your draft stays as it was and returns after the
last approval. See [permissions](/guide/permissions#approving-in-the-tui).

## the conversation buffer

- `pageup` / `pagedown` scroll ten lines
- `ctrl+up` / `ctrl+down` scroll one line
- `ctrl+p` opens the model picker, `ctrl+s` the session picker
- `ctrl+o` opens or closes the last thought or tool call on screen
- `alt+p` selects one, `up` and `down` move, `enter` opens it and `esc`
  goes back
- `f3` opens the message jump picker
- `f4` opens the file picker
- `ctrl+f` searches the conversation
- the mouse wheel scrolls, and dragging selects and copies text

In vim mode, normal-mode keys (`j`/`k`, `G`, `[`/`]`, `zM`/`zR`, `y`)
work on the buffer once you press `esc`. `/` in Normal mode starts a
buffer search, `n` and `N` walk matches, and `ctrl+w` in Normal mode
cycles focus between the input and buffer panes.

## the input box and the rows around it

The header row at the top collapses while it has nothing to show. The
two edges of the input box carry the state of the session, so starting
or ending a run moves nothing. One footer row sits below the box.

| Row | Shows |
| --- | --- |
| header, left | the session title once there is one. In an agent view, the path to the agent and its task, then its state, time, tokens and tool count |
| header, right | the match count while a search is active, such as `match 2/5` |
| upper edge, left | `NORMAL`, `INSERT` or `VISUAL` in vim mode, or `shell` while shell mode is armed. Then what the run is doing, for how long and the tokens it has received, such as `Running cargo test (14s, ↓ 1.2k tokens, esc to interrupt)` |
| upper edge, right | the answer to what you just did, for five seconds |
| lower edge, left | the permission mode, `swarm` while that mode is on, the live agents, such as `3 agents (2 bg)`, and the `!` commands still running, such as `1 shell` |
| lower edge, middle | a meter that fills as the context window does |
| lower edge, right | the thinking level the next run sends, hidden when off, the active model, and how much of the context window is in use, such as `12% of 200k`. While a long draft scrolls, the count of hidden lines |
| footer, left | what the next keys do, such as `? for shortcuts` or the keys of an open picker |
| footer, right | the working directory with its git branch, then the input and output tokens, the cached share and the cost when known |

The token counts and the cost include the agents of the session on
screen. When an edge or a row is too narrow, the right side drops its
items from the front. The `:` command line and the `/` search line paint
over the footer while they are open. While an approval or a question
takes the place of the box, the run status shows on a row above it. Keys named in hints follow your
[key bindings](/guide/keybindings#changing-keys).

## running shell commands

Type `!` on an empty prompt to switch to shell mode (the prompt glyph
becomes `!` and the placeholder reads `Run a shell command (backspace
leaves shell mode)`). `enter` runs the line with `shell` in the session
working directory, and the prompt returns to normal. The command shows
as its own block with the tail of its output while it runs. `esc`
stops it and kills the process. On an idle session, prompts you send
meanwhile wait until the command ends.

When the command ends, its output (up to 8 KB) joins the conversation,
so the model sees it on the next turn and follow-up prompts can
reference it. The command and its output are recorded in the session,
so they are still there when you resume it. Resuming never runs the
command again. `backspace` or `esc` on the empty shell prompt leaves
shell mode without running anything.

## switching models mid-session

Type `/model <provider>/<model>`, or open the model picker with
`ctrl+p` or a bare `/model`. The next turn uses the new model, and
the conversation so far carries over. The older `<provider>:<model>`
spelling still parses, so configs written before the slash form keep
working.

## leaving kage

When you quit, kage prints the conversation into your terminal as
plain text, then `session saved to <path>` and the command that
resumes it: ``resume it with `kage resume <id>` ``. Set
`transcript_on_exit` to `last` to print only from your last prompt on,
or to `none` to print only the session lines (see
[configuration](/guide/config)).

## recording and resuming

Every session is recorded to
`~/.local/share/kage/sessions/<project>/<id>.jsonl` unless you pass
`--no-session`. `<project>` is named for the repository the session
started in, such as `kage-personal-1a2b3c4d5e` (see `sessions` in
the [configuration](/guide/config)). Resume one in the TUI by id (or a
unique prefix), or the most recent one started in the current directory
with `--last`:

```bash
kage resume <id>
kage resume --last
```

Inside the TUI, `ctrl+s` opens the session picker instead. Add `-p` to
send one prompt in print mode without opening the TUI:

```bash
kage resume --last -p "continue where we left off"
```

List recorded sessions:

```bash
kage list
```

Fork a session at a specific entry to try a different path without
losing the original:

```bash
kage fork <session-prefix> --at <entry-prefix>
```

## print mode

For scripted use, run a single prompt and stream the response to
stdout:

```bash
kage -p "summarize this Cargo.toml" --model anthropic/claude-sonnet-4-6
```

kage exits with status 0 when the run completes and the session is saved,
and with a non-zero status when the run fails or the session cannot be saved.

## next steps

- [Keybindings](/guide/keybindings): the full key map
- [Commands](/guide/commands): everything the `/` prompt accepts
- [Agents](/guide/agents): delegate tasks to agents and write your own
- [Configuration](/guide/config): every key of `kage.config.stav`
