# component catalog

This page describes an internal inventory for people who work on kage
itself. The catalog lives in `kage-cli`, in
`crates/kage-cli/src/engine/component_catalog.rs`. Ordinary sessions,
clients and documented commands do not read it, and it changes nothing
about how kage runs. It is not a public API, and nothing can be
configured through it.

Two generators in this repository read the catalog through an internal
command of the `kage` binary. `cargo xtask gen-component-docs` writes the
page of [built-in components](./components.md), which lists every entry
with the type and the default of its settings.
`cargo xtask gen-component-prelude` writes the same types and defaults as
Stav declarations for development. No session loads either file.

An entry describes one item compiled into the host. It holds the item's
identity, the components it cannot work without, the host services it
alone owns, whether it is protected, and a one-line note. It also leads
to the settings the item takes, if it takes any. A slot leads to its
built-in layout. The `default` theme leads to the themes configured for
dark and light terminals, and it falls back to `kage-shadow` and
`kage-dawn` where none is configured.

Building the catalog loads no plugin, reads no credential, opens no
connection and starts no process.

## categories

An identity is written `<category>:<name>`, so items of two categories
can share a name. `slot:activity` and `segment:activity` are different
components.

| category     | what it covers                      | native source                                           |
| ------------ | ----------------------------------- | ------------------------------------------------------- |
| `tool`       | Built-in tools                      | The constructors that register them                      |
| `command`    | Built-in slash commands             | `BUILTIN_COMMANDS` in `kage-tui`                        |
| `action`     | Actions a key mapping can name      | `keymap::ACTIONS` in `kage-core`                        |
| `slot`       | Regions of the terminal UI          | `SlotName::ALL` in `kage-plugin`                        |
| `segment`    | Built-in components a slot can show | `slots::BUILTIN_COMPONENTS` in `kage-plugin`            |
| `theme`      | Bundled themes, `default` included  | `Theme::bundled_names` in `kage-tui`                    |
| `provider`   | Providers registered by id          | `known_providers` in `kage-cli`                         |
| `agent`      | Embedded agent definitions          | `AgentDefs::builtin` in `kage-core`                     |
| `mode`       | Session modes                       | The mode options clients are offered, in `kage-cli`     |
| `compaction` | Stages of a compaction pass         | `CompactionStage` in `kage-loop`                        |
| `hook`       | Events plugins can hook             | `KNOWN_EVENTS` in `kage-plugin`                         |

Approval, persistence, the credential store and the recovery shell are
host services with entries under `host`. They are the only protected
entries.

Some categories have a neighbor that is easy to confuse with them.

- **Modes.** The permission modes, plan mode and swarm mode are session
  modes. Plan mode rides above the permission mode, and swarm mode is
  switched separately from both. Plan mode refuses write tools and asks
  before each command, even in the `allow` permission mode. An approved
  command can still change things while plan mode is on. Swarm mode only
  adds a prompt for the model, so it does not require the `swarm` tool.
  `--yolo` opens a session in the `allow` permission mode, so it has no
  entry of its own. The normal, buffer, insert, visual and global modes
  of the keymap select key mappings and are not session modes.
- **Compaction stages.** A pass splits history, serializes the older
  turns, prepares the request, summarizes, validates the summary, frames
  it and splices it in. The automatic check, a forced compaction and
  recovery from an overflow are triggers. They start a pass and are not
  stages.
- **Providers.** The entries are the compiled ones. Whether a provider
  has a key does not matter to the catalog.

## completeness

The check in the catalog module compares the entries with the native
sources in both directions. A native item without an entry fails it, and
so does an entry without a native item. It also rejects duplicate
identities, wrong protection flags, requirements that name no entry and
services with two owners. The check runs in the tests of `kage-cli`.

A new action, slot, command, session permission mode, compaction stage
or event takes its note from its own table or from a match the compiler
checks. A new segment, theme, agent or provider protocol needs a note in
the catalog module, and the check reports the item as missing until it
has one.

## what has no entry

Everything else a user can see or change stays outside the catalog.

| surface                                                         | disposition                                                              |
| --------------------------------------------------------------- | ------------------------------------------------------------------------ |
| Scalar settings, the compaction settings included               | Belong to the settings schema. An entry only refers to the type it takes |
| Permission rules                                                | Belong to the settings schema. The approval service applies them         |
| Session grouping and recording                                  | Belong to the settings schema and flags. Persistence owns the files      |
| Shell program and environment scrubbing                         | Belong to the settings schema. There is no built-in sandbox to list      |
| ACP server flags and configured ACP agents                      | Belong to the settings schema and flags                                  |
| Desktop and web client preferences                              | Kept by the client, outside the host                                     |
| Saved logins and keys                                           | Held by the protected credential store                                   |
| Order of the terminal UI regions                                | Fixed, with no native registry                                           |
| Overlays                                                        | Fixed, with no native registry                                           |
| Toasts and the notification history                             | Fixed, with no native registry. The toast position is a setting          |
| Diff view                                                       | Fixed, with no native registry. Its colors come from the theme           |
| Editor grammar, quit and cancel keys, approval and overlay keys | Fixed, with no native registry                                           |
| Desktop and web shortcuts and layout                            | Fixed, with no native registry                                           |
| System role                                                     | The default is a built-in text, with no native registry                  |
| Compaction, plan, goal and title prompts                        | Built-in texts, with no native registry                                  |
| Order in which context is assembled                             | Fixed, with no native registry                                           |
| Session export format and title rules                           | Fixed, with no native registry                                           |
| Widgets, status texts and block renderers of plugins            | Dynamic. Plugins register them at run time                               |
| Plugin UI in the desktop and web clients                        | These clients do not render plugin UI, so there is nothing to list       |
| Plugin commands, MCP prompts and skills                         | Dynamic. They exist only once loaded                                     |
| Plugin tools and MCP tools                                      | Dynamic. They exist only once loaded                                     |
| Prompt templates                                                | Dynamic, with no built-in item                                           |
| User themes, highlight overrides and key mappings               | Dynamic. They refer to built-in themes and actions                       |
| User and project agents                                         | Dynamic. One can replace a built-in agent in a session                   |
| Custom and plugin providers                                     | Dynamic. They exist only once configured or loaded                       |
| Plugin packages and the plugin registry                         | Dynamic, with no built-in item                                           |
| Memory                                                          | kage has no built-in memory, so there is nothing to list                 |

The built-in system role applies only when the user supplies none.
`--system` gives the role as text. `kage rpc` also accepts
`--system-file`, which reads the role from a file and appends it to the
`--system` text when both are given.
