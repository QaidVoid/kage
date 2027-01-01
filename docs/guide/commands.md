# commands

Commands are typed into the prompt with a leading `/` and run when
you press `enter`, in place of sending a prompt. `/swarm review the
crates` runs the `swarm` command; text with no leading `/` goes to
the model as usual.

## command completion

While you type a command, a popup above the input lists the matching
names with their argument hints and descriptions. `up` / `down` move
the selection, `tab` or `enter` accepts the highlighted one, and with
the popup closed `enter` runs the line. A submitted command is kept
in the prompt history, so `up` recalls it like any other draft.

Invalid input on submit restores the draft and shows the reason above
the prompt. For example, `/quut` shows `Unknown command: quut. Did
you mean /quit?`.

Commands that answer with text, such as `/theme current`,
`/keybindings list` and `/events`, write it into the conversation as a
block. Short answers, such as a confirmed
change, show above the prompt for a moment. See
[notifications](#notifications).

::: tip vim mode
With `editor = "vim"`, the same commands are also available from the
ex line: press `:` in Normal mode to open it on the bottom row. The
`:` line and the `/` prompt share one parser, one autocomplete and
one set of handlers, so `:model <id>` and `/model <id>` do the same
thing.
:::

## built-in commands

The table lists every built-in command.

| Command                   | What it does                                    |
| ------------------------- | ----------------------------------------------- |
| `/model [id]`             | Switch the active model (`provider/model`). Without an id, open the model picker. |
| `/ivy`                    | Open the file picker: type to filter, `enter` inserts the selected path into the prompt |
| `/usage` | Open a panel above the input with what the session and its agents spent and did: the context window, the cost, the time on models and in tools, tool calls, the lines edits changed, and tokens and cost per model. Each row's details show beside it on a wide terminal. `j`/`k` move, `/` filters and `esc` closes. |
| `/sessions` / `/session` / `/resume` | Open the session picker (`ctrl+s`) to resume an earlier session |
| `/new`                    | Start a fresh empty session, keeping the current model |
| `/compact`                | Run a compaction pass right now                 |
| `/agents`                 | Open the agents list: every agent of the session, live or finished (see [agents](/guide/agents#the-agents-list)) |
| `/plan [on\|off\|<task>]` | Turn plan mode on or off (a bare `/plan` toggles it), or plan one task now (see [plan mode](/guide/plan-mode)) |
| `/todo_list` / `/todos` | Open every task of the session's todo list in a scroll-only modal |
| `/goal <goal>\|clear` | Set what done looks like. Setting one sends it to the agent as its own turn, right away when idle or after the one running. After each completed turn the model judges the goal against the work since the goal was set: the replies, the tool calls and what they returned. While it is not met, kage says what is missing and keeps working toward it on its own, up to 8 turns in a row, and says so when it is met; later turns are checked too, and a goal that slips is picked back up. A check that fails or gives no clear answer stops the loop and says so. Your own prompts reset the count. `/goal clear` drops it |
| `/swarm [on\|off\|<task>]` | Turn swarm mode on or off, or hand one task to a swarm now (see [swarms](/guide/agents#the-swarm-command)) |
| `/permission [mode]` / `/perm` | Pick the session's permission mode from a list, or set it by name: `ask`, `accept-edits`, `plan`, `dont-ask` or `bypass` (see [permissions](/guide/permissions)) |
| `/login [provider]`       | Add or update a provider credential: suspends the TUI, runs the interactive login, then refreshes the model list in place |
| `/mcp`                    | Open the MCP servers picker: status per server, `enter` restarts a server or logs in to one that needs it (see [mcp](/guide/mcp#the-mcp-picker)) |
| `/mcp restart <server>`   | Restart an MCP server: now when idle, else when the next run starts |
| `/mcp login <server>`     | Log in to a remote MCP server with OAuth: suspends the TUI, runs the browser login, then reconnects the server |
| `/settings`               | Open the settings dialog, which lists every option (see [settings](#settings)) |
| `/help`                   | Open the keyboard reference overlay             |
| `/notifications`          | Review retained notifications, full diagnostic text, and repeat counts |
| `/theme`                  | Open the theme list, which shows each theme as you move through it (see [themes](/guide/themes#choosing-a-theme)) |
| `/theme set <name>`       | Switch to a bundled or user theme for this session |
| `/theme current`          | Show the active theme name                      |
| `/export [file]`          | Write the session transcript to a Markdown file (defaults to `<session-id-prefix>.md` in the working directory) |
| `/image [open]`           | Show the newest image the model or a tool produced in the system image viewer |
| `/image save [file]`      | Write the newest image the model or a tool produced into the working directory (defaults to `generated/<date>-<time>.<ext>`). An existing file is never replaced: the name gets `-2`, `-3`, and so on |
| `/media [open]`           | Show or play the newest image or audio clip the model or a tool produced, with the system viewer or player |
| `/media save [file]`      | Write the newest image or audio clip the model or a tool produced into the working directory (defaults to `generated/<date>-<time>.<ext>`). An existing file is never replaced: the name gets `-2`, `-3`, and so on |
| `/tree`                   | Browse the session fork forest (resume, fork, delete). Agent sessions sit under their parent with an `agent: ` label. |
| `/clone`                  | Duplicate the session to a new id and continue in the clone |
| `/undo` | Drop the last exchange: the conversation continues from just before its last prompt, and the removed prompt goes back into the editor to edit and resend. Refused while a run is in flight |
| `/rewind` | Go back to before an earlier prompt: the conversation, the files, or both. See [rewinding](#rewinding) |
| `/restore [keep\|overwrite]` | Put back the files the last turn changed. See [restoring files](#restoring-files) |
| `/redo [keep\|overwrite]` | Take back the last `/restore` |
| `/keybindings` / `/keys`  | Show every key and change it by pressing the new one (see [changing keys](/guide/keybindings#changing-keys)) |
| `/keybindings list`       | List active key mappings per mode with their owners |
| `/attach [path]` / `/img` | Attach a png, jpeg, gif or webp image to the next prompt: a file `path`, or the OS clipboard image when no path is given. The images and pastes of one message can have 4.5 MB together. A notification warns when the model does not accept images. To include a text file, mention it as `@path` in the prompt instead |
| `/mouse [on\|off\|toggle]` | Control terminal mouse capture                |
| `/fold all`               | Fold every block                                |
| `/unfold all`             | Unfold every block                              |
| `/clear`                  | Clear the conversation buffer                   |
| `/noh`                    | Clear search highlighting                       |
| `/events`                 | List the events plugins can hook                |
| `/cancel`                 | Cancel the current turn                         |
| `/reload`                 | Read plugins, providers and themes again now. The upper edge of the input box reports the result, and problems become lines in the conversation. |
| `/quit` / `/q`            | Exit the TUI                                    |

## notifications

kage answers what you just did, such as a copy or a theme change, for
five seconds in the upper edge of the input box. Nothing moves and nothing is
covered. A message that does not fit there in full goes into the
conversation instead.

What you may want to find later is a line in the conversation: a request
that failed, a warning, and what plugins and background work report.
Warnings start with `!` and errors with `✗`. These lines wait until a
streaming reply is complete, and they are not part of what the model
sees or of the saved session. Trace, debug and routine logs only enter
the history.

Warnings and errors from plugins and background work, and requests that
failed, also leave a compact footer badge, such as
`2 alerts`, until you mark them reviewed.

`/notifications` opens the full wrapped messages, newest first, including
source, severity, repeat count, and review status. Use `up` / `down` or
`j` / `k` to scroll, `page up` / `page down` to page, and `home` / `end`
to jump. Press `r` to mark all retained messages reviewed. `esc` or `q`
closes the reader without changing your draft. Opening the reader alone
does not mark messages reviewed or fix the underlying issue.

History keeps the latest 100 message groups in memory for this TUI run,
across conversation switches and reloads. It is not saved with the
conversation. Identical messages from the same source and severity merge
within five seconds. Unreviewed warnings and errors continue merging
until reviewed, and a repeat from the background adds no line to the
conversation. One that occurs again after review adds a line again.

## native and external sessions

Native Kage sessions support shell escapes (`!command`), `/undo`,
`/rewind`, `/clone`, fork and delete from `/tree`, `/reload`,
`/mcp restart`, provider reload after `/login`, and `/image` and `/media`
(open and save) over ACP, with both shared and standalone hosts.
Media lookup reads the full recording, not just the visible transcript.
The viewer or player opens on the TUI's machine; saves use the session's
working directory on the host.

Persistent external ACP sessions are supported on Linux. The external
agent owns its history, files, models and modes. Kage's shell escapes,
`/undo`, `/rewind`, `/clone`, history forks, `/compact`, `/export`,
`/image`, `/media`, `/mcp restart`, `/swarm` and `/goal` are not available
for these sessions. Thinking and permission choices follow the options
the agent advertises; `/plan` requires its own plan mode. Deleting a Kage
recording does not delete the external agent's upstream history.
See [external sessions](/editors/acp-client#external-sessions).

## settings

`/settings` opens one list with a row per option: its name and its
value. The selected option's description shows below the list, and
[options](/guide/config#options) lists them all.

- `up` / `down` move the selection.
- `left` / `right` or `space` cycle a choice, a boolean or the theme,
  and step a number. Typing digits edits a number. On the `leader`
  row, press the key you want.
- Every edit applies live as you make it.
- `enter` or `ctrl+s` saves the edits to your user `kage.config.stav`,
  changing only those keys. Comments and every other line stay as
  written.
- `esc` or `ctrl+c` restores the values the dialog opened with.

The dialog does not pick models or edit key bindings. Use `ctrl+p` or
`/model` for the model and `?` or `/keybindings` for bindings. It
does not write `default_model` either. Set that under `provider` in
`kage.config.stav`.

## rewinding

`/rewind`, or `esc` `esc` on an empty prompt, lists the prompts of the
conversation, oldest first, with the files each one changed. The newest
is selected. Pick the prompt to go back to before, then what goes back:

- **Conversation and Files** does both of the below.
- **Conversation Only** drops the prompt and everything after it, and puts
  the prompt back into the editor. A dropped turn is gone from the
  conversation, its cost and later rewinds.
- **Files Only** puts back the files that were changed from that prompt
  on, and keeps the conversation.

Without files to put back, only the conversation is offered. When some of
the files changed again since, kage names them and asks whether to keep
or overwrite these changes before it does anything. `/redo` takes back
what a rewind did to the files. It does not bring the conversation back.
Nothing is rewound while a run is in flight.

Which files can be put back is described below.

## restoring files

`/undo` changes the conversation and leaves your files alone. `/restore` puts back the files the last turn of the session
changed, whether a file tool or a shell command changed them. Each
further `/restore` goes back one more turn, and `/redo` takes the last
restore back, also after later turns.

When a file changed again since that turn, or another session ran in the
project at the same time, kage names the file and writes nothing.
`/restore keep` then leaves those files as they are and restores the
others, and `/restore overwrite` restores all of them. A file kage has no
copy of, such as one git ignores now, is never replaced. `/redo` takes the
same two words. Nothing is restored while a turn runs in the project.

This works for recorded sessions inside a git or jj repository. The
copies are in a repository of kage's own under
`~/.local/state/kage/checkpoints/`, and yours is only read. A turn stays
restorable for 14 days. Left out are:

- files that git ignores
- files that may hold secrets, such as `.env`
- files a git filter rewrites, as with Git LFS or git-crypt
- new files over 2 MiB that git does not track yet
- files outside the repository

Set `sessions.checkpoints = false` to keep no copies.

## mcp prompt commands

Each prompt of a connected MCP server is a command named
`/<server>:<prompt>`, such as `/everything:complex_prompt`. Completion
tags it `mcp` and shows its arguments as the hint, `<name>` for a
required one and `[name]` for an optional one. Arguments are
whitespace separated in declared order, and the last one takes the
rest of the line. The prompt's messages become your prompt. A prompt
whose name a built-in command takes is not listed. See
[mcp](/guide/mcp#prompts-as-commands).
