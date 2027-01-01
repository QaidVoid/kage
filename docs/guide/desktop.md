# desktop and web client

`kage-desktop` and the browser client are one program. The desktop
app starts `kage rpc` and shows its sessions; the browser client
attaches to the `kage serve` it was loaded from. Both read and write
the same engine state, so a session started in one shows in the other
and in the TUI.

On Linux and macOS, the `kage rpc` the desktop app starts connects to
the [shared host](/guide/shared-host), the engine your editors use
too, so a session open in the app and in an editor is one live
session.

- To install the desktop app, see [desktop client](/guide/install#desktop-client).
- To serve the browser client, see [web client](/editors/remote#web-client).

## long sessions

Opening a session shows its latest 256 transcript items, so a long
session opens at once. Scrolling up to the top brings the next older
256 above what is on screen without moving it, until the start of the
session. The transcript draws only the rows near the view, so memory
stays with what is on screen rather than the session's length.

Every session keeps the place you scrolled to, and follows its end while
you have not scrolled up. Sending a prompt goes back to the end.

Find (Ctrl+F) searches what is loaded. When older messages are not, the
find bar says so and **Search Them Too** loads the rest of the session.

## links and copying

A link in an answer opens in your browser, and a link to a file of the
project opens it in the Files tab. Each code block has a **Copy** button.
Point at an answer or at one of your messages for a button that copies all
of it. An answer is copied as Markdown, tables included.

A session you switch away from lets go of its transcript once nothing
in it is under way. It stays open and its sidebar row keeps up with
it, and coming back to it loads its latest 256 items again, with
anything that happened in it meanwhile. When a run is going on in it
then, it shows that run as it streams and loads the rest once it ends.
A session with an external agent keeps its transcript, since kage has
no record to load it from.

## diffs

An `edit` or `write` row opens to its change: numbered lines with three
unchanged ones around each change, syntax colors, and stronger marks on
the words that differ. An approval of an edit shows the same before you
answer it. When kage no longer has the result of an edit, as in a
session loaded again, the diff shows the replaced text without line
numbers.

A diff at least 900 pixels wide shows the old and the new text next to
each other. The conversation is narrower than that, so press Review on
an open change and widen the pane beside it.

A diff above 2,000 lines opens by pages of 500, with Previous and Next
under it. Tab reaches the row, the diff and the buttons. Enter opens a
row, and the arrow keys, Page Up, Page Down, Home and End scroll the
focused diff.

Two or more reads and searches in a row fold into one row, such as
"Explored 3 files, 1 search". Press it to see the calls. A call that fails
stays on its own.

A reply that arrives in bursts is shown at an even pace, and its end is
never held back. A table shows once it is complete. Until then one line
counts its rows. When your system asks for less motion, text shows the
moment it arrives.

## drafts and pastes

A prompt you send while a run is on waits in a list over the prompt box
and goes out when the run ends. Each waiting prompt has three buttons:
**Send now** hands it to the run at its next step, **Edit** takes it back
into the prompt box and **Remove** drops it. A prompt you hand to the run
stays in the list until the run has read it. When you stop the run before
that, or the connection to kage is lost on the way, the prompt goes back
into the prompt box.

A new session starts with the model and thinking level of the last one,
or the ones you pick on the new session screen, and with the permission
mode from your settings.

**Export markdown** in the menu of a session saves the conversation as a
Markdown file. The desktop app asks where to put it, and the browser
downloads it.

Every session keeps its own unsent prompt, and so does the new session
screen. Text you type while a new session opens stays in the prompt, and
nothing sends it but you. Ctrl+Z brings back text you cleared, or that a
suggestion took the place of, until you switch to another session.

The up arrow on the first line of the prompt shows the earlier prompts of
the session, the latest first, and the down arrow goes back to what you
had typed. That also comes back once you send one of them.

**Edit and resend** under one of your messages puts it into the prompt box
again. Sending it replaces the earlier message and what came after it, and
leaves files as they are. **Cancel** over the prompt box leaves the
conversation alone. Either way, what you had typed before comes back.

A paste above 64 KiB goes as a file. kage saves it with your sessions and
gives the model its path, so the agent reads it in parts. The prompt shows
`[paste #1: 2.0 MB file]` in its place, and a line over the composer
offers to put the text into the prompt instead or to remove it.

Paste an image into the prompt box, or drop image files on the window, to
send them with your next message. kage takes PNG, JPEG, GIF and WebP. The
images and pastes of one message can have 4.5 MB together, and a message
above that stays in the prompt box. A line over the prompt box lists each
image and removes it again, and **Image** in the plus menu takes the one
you copied. In a browser only dropping works, because pasting there gives
text alone.

## slash commands

Typing `/` in the composer lists the commands, and `@` the files of the
session. The up and down arrows move through the list, Tab and Enter pick,
and Escape closes it. The client has these commands of its own:

| Command | What it does |
| --- | --- |
| `/swarm on`, `/swarm off`, `/swarm <task>` | Turns swarm mode on or off, or runs one task as a swarm |
| `/plan on`, `/plan off` | Turns plan mode on or off |
| `/goal <text>`, `/goal clear` | Sets or clears the session's goal. While one is set, it shows over the composer, and a press on it opens it to change or clear |
| `/new` | Opens the new session screen |
| `/restore`, `/redo` | [Restores files](/guide/commands#restoring-files) and takes the last restore back. Both take `keep` or `overwrite` for files that changed since. |

The commands of your [packages](/plugins/) follow, marked `Package`, and
then the agent's. The command palette (Ctrl+K) lists both too. A package
command that shares a name with one of the client's is offered under its
other names, unless the package replaces that command.

Short answers to what you just did show under the prompt for a moment.
Errors and longer messages join the conversation and stay there. While
the settings are open they pop up over the window instead, and so does
the message that offers to undo an archive.

What a package command shows and the notifications of packages join the
conversation, and what it inserts goes to the end of your draft. Its dialogs
open one at a time over the window. Enter accepts a list or a one-line
input, Ctrl+Enter saves an editor, and Esc dismisses any of them.
Switching to another session or project, or losing the connection,
dismisses them as well.

While you type, the list over the composer shows what packages offer to
[complete](/plugins/#completing-input). Click a row to take it.

The slots and highlight styles of packages apply to the terminal UI
only.

## keyboard shortcuts

The Keyboard page of the settings lists every command with its key. Select
one and press the new key. The page says what the key does now, and Enter
or **Save** replaces it. Esc changes nothing. **Reset** brings back the key
the command had.

| Key | Command |
| --- | --- |
| Ctrl+N | New session |
| Ctrl+K | Commands and sessions |
| Ctrl+F | Find in chat |
| Ctrl+\\ | Toggle sidebar |
| Ctrl+B | Toggle workbench |
| Ctrl+Shift+Tab | Next permission mode |
| Ctrl+, | Settings |
| Ctrl+Q | Quit |

Page Up and Page Down scroll the conversation, also while you type. After
a click into it, Home, End and the up and down arrows do too.

Plan mode, swarm mode, the goal, the agents, the changes, the theme and
the commands of your packages can have a key too. A shortcut is one key
press with Ctrl or Alt, or a function key. On a Mac, Command works like
Ctrl. A browser keeps some keys, such as Ctrl+N, for itself, so give those
commands another key there.

Your shortcuts are saved with your other
[key bindings](/guide/keybindings#changing-keys), so the terminal uses
them for the commands it has as well. In `kage.config.stav` the app also
knows `action:ToggleSidebar`, `action:ToggleWorkbench` and
`action:ReviewChanges`. It ignores key sequences and `<Nop>`.

## settings

Settings opens from the gear at the bottom of the sidebar. Its pages:

| Page | What it holds |
| --- | --- |
| General | Theme, input, chat and session preferences, below |
| Agent & Sessions | Thinking default, compaction, the model of subagents and the subagent and swarm limits |
| Model Providers | The providers that are set up and the ACP agents, and adding one: a known provider given its key, an import from models.dev or an `api.json` directory, a local server, a custom endpoint or an ACP agent |
| MCP Servers | The configured MCP servers with their live status, and editing them |
| Permissions | The permission mode, the mode new sessions start in, and the allow, ask and deny rules |
| Plugins | The installed plugins, and installing one |
| Connection | How the client reaches the engine, and the `kage` binary the desktop app runs |
| Keyboard | Every [shortcut](#keyboard-shortcuts), to change by pressing the new key, and the vim keys |
| Archived Sessions | Sessions archived from their menu, to restore or to delete for good |
| About | The client and engine versions, the protocol, and the release check |

The About page compares the engine and this client against the public
releases at most once a day; **Check now** re-runs it, and **Releases**
opens the releases page in your browser. The app does not install
updates itself. Download the new build from the releases page. On
Windows, run the new installer to upgrade an installer-managed copy in
the same folder. For a previous ZIP download, follow the
[Windows migration steps](/guide/install#desktop-client). On other
systems, replace the folder you extracted. The engine ships beside the
app, so one download updates both.

The app saves what you change in `kage.managed.stav`, next to your own
`kage.config.stav`, as [configuration](/guide/config) describes. A project
config that sets the same key still wins, and changes of the engine's
options apply to sessions started afterwards. An open page shows an edit of
either file as soon as the host has read it.

The form of an MCP server shows and saves your own settings. When the
project of the session adds the server or changes it, the form says so.

On **Agent & Sessions**, an option you set is marked. The arrow next to the
mark takes it back to its default.

## general

The General page holds the preferences of the desktop and browser
clients, which [all windows share](#where-preferences-live).

### appearance

The theme cards pick a bundled or user theme, or System, which
follows the desktop's light or dark mode. **System on a dark desktop**
and **System on a light desktop** pick the pair System draws; they set
`ui.theme_dark` and `theme_light`, which the TUI reads too. See
[themes](/guide/themes) for writing a theme the client draws.

### input

| Setting | Default | What it does |
| --- | --- | --- |
| Vim mode | off | Normal-mode motions over the transcript (`j` `k` `gg` `G` `za` `/` `n`), a `:` command line and a modeline. Esc leaves the composer. |
| Enter sends | on | Off, Enter adds a newline and Ctrl+Enter sends. |

With the composer focused, Shift+Tab steps through the
[permission modes](/guide/permissions) as it does in the terminal.
In the mode and model pickers, Up and Down move the highlight, Enter selects
it, and Esc closes the picker.

### chat

| Setting | Default | What it does |
| --- | --- | --- |
| Smooth streaming | on | Shows a reply that arrives in bursts at a steady pace. |
| Turn timeline rail | on | A minimap of the transcript beside its scrollbar, with ticks for turns, edits, approvals, failures and swarms. A press or a drag scrolls there. It shows while the transcript overflows and the window leaves room beside the conversation. |
| Context gauge | on | The context ring in the composer opens a gauge with a Compact now action. |
| Swarm constellation | on | Swarm cards draw one star per worker, lit by its state. A single agent is one line of the conversation, and pressing it opens the agent. |

Some providers send a reply in bursts: nothing for a few seconds, then
hundreds of characters at once. Smooth streaming spreads each burst
over the time the bursts have been arriving apart, so the text keeps
moving between them. A provider that already streams smoothly shows
at most a quarter of a second behind. Turn it off to show every
character the moment it arrives.

### sessions

| Setting | Default | What it does |
| --- | --- | --- |
| Group sessions by project | on | Lists sessions under their project folder in the sidebar. |
| Ask before enabling swarm | on | Confirms before swarm mode turns on. |

## external agent sessions

When the host supports external sessions (Linux), the new session
screen's model picker lists each configured external agent under
External ACP agents. Picking one opens a session on that agent
instead of the kage engine, and the session keeps its conversation
between turns. See
[external sessions](/editors/acp-client#external-sessions). The toolbar
shows the agent's name, and the model, thinking level and mode menus list
what the agent itself offers. Goals, plan mode and swarm mode, with their
slash commands, are there only for an agent that has them. Prompts, cancelling and permission answers
work as usual. The agent keeps its own history and files, so its sessions
cannot be forked, renamed, compacted, exported or rewound here, and the
Files tab is not available. Pressing Ctrl+Enter sends a plain
prompt, as external agents cannot be steered.

## where preferences live

The host keeps your preferences, so every desktop and browser window of
it shows the same. A setting changed in one window shows in the others
within a few seconds, a pin, an archived session or a starred model the next
time they connect.

- The General page's preferences and the update channel are settings.
  Changing one saves it in `kage.managed.stav`, and you can also write
  them in `kage.config.stav`:

  ```stav
  desktop = {
      theme = "system"          # or a theme name
      enter_sends = true
      group_by_project = true
      confirm_swarm = true
      constellation = true
      context_gauge = true
      timeline = true
      smooth_stream = true
      vim = false
      channel = "latest"        # or "nightly"
  }
  ```

  A project's config cannot set them.
- Pinned and archived sessions and starred models are in
  `kage.state.stav` in the state directory.
- The two system theme picks are `ui.theme_dark` and `ui.theme_light`,
  which the TUI shares.

A window that had preferences of its own before the host kept them asks
once what to do with them. Share adds them for all windows, except for
those the host already has. Discard removes them from that window.

What belongs to one device stays there: the engine path from the setup
screen, the last release check and the last session's model choices. The
desktop app keeps these in `desktop.json` in the kage config directory
(`$XDG_CONFIG_HOME/kage`, else `~/.config/kage`), and the browser client
in its `localStorage`, under `kage.desktop`. Both also hold a copy of the
shared preferences, to show until the host answers, and the changes made
while there was no connection, which the host gets on the next one. With
a host too old to keep preferences, that copy is all there is.
