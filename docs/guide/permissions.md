# permissions

A permission mode decides which tool calls run on their own and which
ask you first. Rules for single tools and MCP servers go on top of it.

| Mode | Name in settings | Reads, searches and web fetches | Edits in the project | Commands and MCP tools |
|---|---|---|---|---|
| Ask First | `ask` | run | ask | ask |
| Accept Edits (default) | `accept-edits` | run | run | ask |
| Plan | `plan` | run | refused | ask |
| Don't Ask | `dont-ask` | run | run | refused |
| Bypass Permissions | `bypass` | run | run | run |

- **Edits** are `write`, `edit` and the media tools. One outside the
  project asks in Accept Edits and is refused in Don't Ask (see
  [paths outside the working directory](#paths-outside-the-working-directory)).
- **Commands** are `shell` and every tool whose effect kage does not
  know, such as a tool of a plugin that does not say what it does.
- Starting an [agent](/guide/agents) or a swarm runs without asking,
  except in Plan. Each call the agent makes is judged like your own.
- A `deny` rule refuses in every mode, Bypass Permissions included.

## choosing a mode

In the TUI, `shift+tab` steps through Ask First, Accept Edits and Plan.
Bypass Permissions joins the cycle once you have used it in the running
kage, and Don't Ask never does. `/permission` opens a list of all five,
and `/permission <name>`, or `/perm` for short, sets one:

    /permission bypass

The lower edge of the input box always names the mode, with Bypass
Permissions in the color of errors. The desktop app has the same modes
in the pill under the prompt, and an editor over ACP has them in its
Mode selector (see [zed](/editors/zed#config-options)).

A new session starts in Accept Edits. Set another mode for all of them,
or for one start of kage:

```stav
permissions.mode = "ask"
```

```sh
kage --permission-mode plan
kage -p --permission-mode bypass "run the tests and fix what fails"
```

The desktop app sets the same under **Settings**, **Permissions**, **New
sessions**.

`--permission-mode` works with `kage`, `kage -p`, `kage resume` and
`kage rpc`, and wins over the setting. `--yolo` is short for
`--permission-mode bypass`. A mode you pick while kage runs lasts for
the session. `/new`, a session opened from the picker and a clone start
in the mode of the setting or the flag again.

A project's `.kage/kage.config.stav` can choose any mode except
`bypass`, which kage ignores there even when you trust the project.

Earlier versions had other modes. `allow` is now `bypass`, `default` is
now `accept-edits`, and the closest to `deny` is `plan`. kage names the
replacement when you use an old name.

## rules

The `permissions` table says what kage may do, whatever the mode would
say. Every rule is `"allow"`, `"ask"` or `"deny"`:

```stav
permissions = {
    # shell commands, by their first words.
    commands = {
        "cargo test" = "allow"
        "git push" = "ask"
    }
    # files kage changes, by file or folder.
    edit = {
        "docs" = "allow"
        "src/generated" = "deny"
    }
    # files kage reads and searches, by file or folder.
    read."secrets" = "deny"
    # pages kage fetches, by site.
    hosts."docs.rs" = "allow"
    # a whole tool.
    tools.web_fetch.default = "ask"
}

permissions.mcp = {
    # action for the tools of one MCP server: "allow", "ask", or "deny".
    # servers not listed here fall back to the "*" wildcard, then to the mode.
    github = "allow"
    # "*" = "allow"
}
```

When several rules cover the same thing, `deny` wins over `ask`, and `ask`
wins over `allow`.

A mode treats a rule's verdict like its own: Bypass Permissions runs a
call whose rule says `ask`, Don't Ask refuses it, and Plan asks before
a command that a rule allows.

A `permissions` table in a project's `.kage/kage.config.stav` applies only
once you trust the project (see
[project config and trust](/guide/config#project-config-and-trust)).
Its rules then add to yours. When both have a rule with the same name, the
project's counts, so a project can allow what you only ask about. What you
deny stays denied in every project.

This keeps your own config strict and lets one project loosen it. With
`permissions.commands."cargo publish" = "ask"` in your config, a trusted
project that sets it to `"allow"` runs it without asking.

## rules for commands

A rule in `permissions.commands` covers every `shell` command that starts
with its words. `"cargo test"` covers `cargo test` and
`cargo test -p app`, but not `cargo testing` or `cargo build`.

kage splits a command line into the commands it runs, at `&&`, `||`, `;`,
`|`, `&` and line breaks, and looks at each of them:

- One denied command refuses the whole line, and one command that asks
  makes the whole line ask.
- The line runs without asking only when a rule allows every command in
  it. With `"cargo test" = "allow"`, `cargo test && rm -rf dist` still
  asks.
- A line that does more than run its commands is never allowed by a rule.
  That is a line with a substitution such as `$(...)`, a redirection to a
  file, a variable set for one command, or anything else kage cannot read
  for certain.

kage reads a line the way your [`shell.program`](/guide/config) does. It knows
`bash`, `zsh`, `sh`, `dash` and `ksh`. In any other shell, such as `fish` or
`pwsh`, rules can deny a command or ask about it, but not allow it.

`allow` is refused for programs that run whatever they are given, such as
`sh`, `python`, `sudo`, `env`, `xargs` and `find`. kage does not start with
such a rule. `ask` and `deny` work for every program.

A `deny` rule guards against accidents. It is not a sandbox, since a script
can run anything without naming it on the command line.

## rules for files

`permissions.edit` is about `write` and `edit`. `permissions.read` is about
`read`, `grep`, `find` and `ls`. A rule names a file or a folder, and one
for a folder covers everything in it:

```stav
permissions.edit = {
    "docs" = "allow"          # a folder of the project
    "**/*.lock" = "ask"       # these files, however deep
    "~/notes" = "allow"       # outside the project, without asking
}
permissions.read = {
    "secrets" = "deny"
    "/srv/customers" = "deny"
}
```

- A path starts from the project's folder, unless it is absolute or starts
  with `~`. It cannot contain `..`. In your own config, `"docs"` means the
  `docs` folder of whichever project you are in.
- `*` stands for any part of a name, `**` for any number of folders, `?` for
  one character and `[ab]` for one of these.
- A file kage may not read cannot be changed either, and searches leave it
  out of their results. A search also leaves out files that would ask,
  unless you search that folder itself.
- Symlinks are followed. A link inside an allowed folder does not allow what
  it leads to, and a link to a denied file does not get around the rule.

These rules are for the file tools. A shell command such as `cat` can still
reach every file, so keep commands on `ask` when it matters.

## rules for websites

`permissions.hosts` is about `web_fetch`. A rule names a site, such as
`"docs.rs"`, or every site below one, such as `"*.example.com"`, which does
not cover `example.com` itself. To be asked about every other site, make
`web_fetch` ask:

```stav
permissions.hosts = {
    "docs.rs" = "allow"
    "*.example.com" = "deny"
}
permissions.tools.web_fetch.default = "ask"
```

When a page redirects to another site, `web_fetch` does not follow it. It
gives the model the new address, and fetching that is a call of its own, so
the rules see it.

## how rules evaluate

Tool names are literal: `shell`, `write`, `edit`, `web_fetch`,
`agent`, or any registered MCP tool name such as `github__create_issue`. The
mode decides about a tool with no `permissions.tools.<name>` entry.

When an entry exists, the `deny` patterns are checked first, then the
`allow` patterns, then `default`. First match wins. Within a list,
patterns are tried in written order. When nothing matches and the entry
has no `default`, the mode decides.

The rules for commands, files and websites are part of this order: `deny`
patterns, rules that deny, rules that ask, `allow` patterns, rules that
allow, then `default`.

Patterns match against the tool's command line: the `command` string
for `shell`, or the compact JSON encoding of the whole input, with
keys sorted, for every other tool. A `deny` pattern also matches the
`command` string of any other tool that takes one, such as an MCP
tool that runs commands. An `allow` pattern never does, so a
stray `command` field cannot hide what a tool really acts on. The
globs are the standard `globset` syntax (`*`, `?`, `[...]`).

An `allow` pattern matches text without understanding it: `cargo *` would
also let `cargo test; rm -rf dist` run. That is why `allow` is only for the
tools of MCP servers and plugins, `agent` and the like. kage refuses it for
the tools that have rules of their own:

| Tool | Use instead of `allow` |
|---|---|
| `shell` | `permissions.commands` |
| `write`, `edit` | `permissions.edit` |
| `read`, `grep`, `find`, `ls` | `permissions.read` |
| `web_fetch` | `permissions.hosts` |

An entry with only a `deny` list leaves every other call to the mode, so
you can block a few dangerous calls even in Bypass Permissions:

```stav
permissions.tools.shell.deny = ["curl *", "wget *"]
```

## mcp tools

An MCP tool is named `<server>__<tool>`. Its verdict is decided in
this order:

1. a `permissions.tools."<server>__<tool>"` entry, evaluated as above;
2. otherwise the server's action under `permissions.mcp`;
3. otherwise the `"*"` wildcard under `permissions.mcp`;
4. otherwise the mode, which asks except in Don't Ask and Bypass
   Permissions.

A per-tool entry can tighten or loosen one tool of an allowed or denied
server:

```stav
permissions.mcp.github = "allow"

permissions.tools.github__create_issue.default = "ask"
```

The wildcard covers every server at once; an explicit server entry
beats it, so `"*" = "allow"` with `shell = "deny"` allows everything
but the shell server:

```stav
permissions.mcp = {
    "*" = "allow"
    shell = "deny"
}
```

This matters most in print mode, which cannot ask: MCP tools there are
refused until you allow the server, the tool, or all of them through
the wildcard, or start kage in Bypass Permissions.

The mode covers every configured server, whenever its tools
appear: at startup, after `/mcp restart`, after an OAuth login, or
when a server that failed to start comes up later. Servers an editor
passes over ACP are covered the same way, and `permissions.mcp`
applies to them by name.

`mcp_resource`, the tool that lets the model list and read MCP
resources, is not named `<server>__<tool>`. The gate reads the
`server` argument of each call and combines that server's action with
any `permissions.tools.mcp_resource` entry: a deny from either
refuses, an allow from either runs the call, and otherwise it asks or
the mode decides. So `permissions.mcp.github = "deny"` blocks reads of
that server even when the tool has an entry, and an unlisted server is
left to the mode. A session or always-allow answer covers that server,
not the whole tool. A call that names no server only lists what every
server offers. It is judged by the `"*"` entry, and approving it
allows `mcp_resource` itself, never the tools of any server.

Resource mentions and MCP prompt commands you type never ask. They
are part of your prompt, not tool calls.

## who gets asked

| How kage runs | What happens to a call that asks |
|---|---|
| TUI | an approval panel replaces the input box. See [approving in the TUI](#approving-in-the-tui). |
| desktop app | an approval card shows over the prompt box, with numbered answers. When several calls wait, it counts them, and its arrows or the left and right keys move between them. |
| print (`kage -p`) | the call is refused, since there is no one to ask. The error names the rule and the `--permission-mode` that would allow it. |
| ACP (`kage rpc`) | the editor client is asked through `session/request_permission`, with the options allow, allow for this session, always allow when a rule can be saved, and reject. When the last client holding the session disconnects while a request is open, the request is denied, so the run goes on. |
| MCP server (`kage mcp serve`) | only rules apply here, not modes: a tool without a rule runs, and a call that would ask is refused. |

`ask_user_question` never asks for approval, since the
question itself goes to you (see [questions](/guide/questions)). Only a
config `deny` refuses it.

Over ACP, "Allow for this session" works like the TUI's session
scope below: the tool stops asking until the session closes, for the
session and its agents, and nothing is written to disk. "Always allow"
saves a rule as it does in the TUI. The editor's
Mode selector sets the session's permission mode (see
[zed](/editors/zed#config-options)).

## approving in the TUI

The panel's title names the action, such as `Run this command?`,
`Edit src/lib.rs?` or `Allow github.create_issue?`. Below it, a shell
call shows its command, an edit shows its diff, a write shows the new
file, and any other tool shows its arguments as `key value` rows. A
write over an existing file asks `Replace src/lib.rs?` and shows only
the lines it changes. The options follow, with `Yes` selected:

| Option | Keys | Effect |
|---|---|---|
| Yes | `y`, `1` | Run this call. The next call of the tool asks again. |
| Yes, and allow `<tool>` for the rest of this session | `s`, `2` | Run this call and stop asking for this tool for the rest of the session. Nothing is written to disk. |
| Yes, and always allow `<tool>` | `a`, `3` | Run this call, stop asking for this tool for the rest of the session, and save the rule described below. For commands, files and pages, see [allowing something for good](#allowing-something-for-good). |
| No | `n`, `4`, `esc` | Refuse the call. The model sees `denied by user`. |
| No, and tell kage what to do instead | `t`, `5` | Open a field. `enter` refuses the call, and the model reads your text as the reason. `esc` goes back to the options. |
| Edit the command first | `e`, `6` | Only for `shell`. Open the command in a field. `enter` runs it as you changed it, and `esc` goes back to the options. |

Each option shows its letter, the numbers count the options shown, and
`up`, `down` and `enter` pick an option too. Keys pressed in the first 400 ms
after the panel opens are dropped, so typing meant for the prompt
cannot answer it. When several calls wait, the panel shows `1 of 3`,
and the panels come one after another. `ctrl+c` interrupts the run,
which refuses the call, and `ctrl+t` opens the agents list so you
can look before you answer. The tool's row in the conversation reads
`waiting` until you answer, then runs or reads `denied`.

In the fields, `alt+enter` or `shift+enter` starts a new line.

### editing a command

A command you edit runs once, exactly as you wrote it, and no further
question follows. Only a rule that denies the new command still refuses
it. The model reads both what it asked for and what ran, and the
conversation shows the command that ran with the original below it.

### allowing something for good

For a command, a file or a page, the third option names what it would
allow, not the whole tool:

| The call | What it offers to allow |
|---|---|
| `cargo test -p app` | commands that start with `cargo test` |
| a change to `~/notes/todo.md` | changes to everything in `~/notes` |
| a page of `docs.rs` | pages from `docs.rs` |

Picking it opens these rules in a field, where you can make them narrower or
wider, with a semicolon between two rules. `enter` saves them in
`permissions.commands`, `permissions.edit`, `permissions.read` or
`permissions.hosts` and runs the call. Everything else keeps asking.

The option is missing when no rule can allow the call, for example when a
command writes to a file with `>` or runs `python`, or when one of your own
rules asks about it.

### what the other answers cover

For an MCP tool the panel says so. When the server rule is what
asked, the grants widen to the whole server: `s` allows every
tool of `github` until the session ends, and `a` saves
`permissions.mcp.github = "allow"` instead of a per-tool rule. When
a `permissions.tools."<server>__<tool>"` entry governs the call, the
grant follows that entry, since it is the rule that would ask again.
Widening to the server is the point: per-tool prompts are exactly the
noise an approval is meant to end. A resource call that names no
server is not tied to a single server: its approval covers every MCP
server, and option 3 saves `permissions.mcp."*" = "allow"`.

Apart from these rules, both allow scopes cover the tool (or server) by
name, every call, for the rest of the session. `/new`, a session opened from the picker and a
clone start without them. They are checked before the mode, so an
approved tool stops asking in Ask First too, and switching modes keeps
them. They never lift a refusal: Plan mode and the tool's `deny`
patterns and rules that deny in `permissions` still apply.

For any other tool, "Always allow" saves `permissions.tools.<name>.default = "allow"`
in `~/.config/kage/kage.managed.stav`, the file kage keeps beside your
own. After a restart the saved rule applies like any other, so the
tool's `deny` patterns count again.

## agents

[Agents](/guide/agents) use their parent's permission gate, so an
agent never has more permission than the session that started it:

- The same `permissions` rules apply to an agent's tool calls.
- The permission mode is shared, so a switch covers every agent of the
  session.
- Approvals are shared. "Yes, and allow the tool for the rest of this
  session" covers the main session and every agent under it, and an
  approval given in one agent applies to the others.
- An agent asks you when its parent can ask. Its request joins the one
  approval queue, and the panel's title starts with the agent's name.
  Print mode refuses an agent's ask, as it refuses the main session's.

Starting an agent asks only in Plan mode, unless you add a rule. Its rule matches the compact JSON of the call's input,
which holds `agent`, `description` and `prompt`:

```stav
permissions.tools.agent = {
    default = "ask"
    allow = ["*\"agent\":\"explore\"*"]
}
```

With this rule `explore` starts without asking, and every other agent
asks first with `Start agent <name>?`. A call without an `agent` field
starts `general`.

Project agents can set their own tools and model, so they only load
once you trust the project. See
[project config and trust](/guide/config#project-config-and-trust).

## paths outside the working directory

The built-in file tools (`read`, `write`, `edit`, `grep`, `find`,
`ls`) work on the working directory, and reach outside it only through
an absolute or `~` path:

- A relative path that climbs out of the working directory, such as
  `../notes.txt`, is refused with a hint to name the absolute path. A
  relative path through a symlink inside the working directory is
  fine, wherever the link leads.
- `~` is your home directory, and on Linux and macOS `~name` is the
  home of the user `name`, as in a shell.
- Reading and searching outside follows your rules like any other call.
- A `write` or `edit` outside asks first in Accept Edits, where one
  inside runs. Bypass Permissions, an approval, a rule in
  `permissions.edit` that allows the folder, or a
  `permissions.tools.write` or `permissions.tools.edit` entry with
  `default = "allow"` written out lets it through. An entry that leaves
  the default unset does not, and neither do `allow` patterns. Don't
  Ask, print mode and `kage mcp serve` refuse it.

Files that hold secrets are refused wherever they are: `.env` and
`.env.*` (but not `.env.example`, `.env.sample` or `.env.template`),
SSH private keys such as `id_ed25519` and their copies (but not the
`.pub` keys), and `credentials` files such as `~/.aws/credentials`.
`read`, `write` and `edit` refuse them, a symlink by that name too,
and `grep` leaves them out of its results.

None of this is a sandbox: `shell`, MCP servers and external ACP
agents reach the whole filesystem. Guard `shell` with
[rules for commands](#rules-for-commands).
A [worktree agent](/guide/agents#worktree-agents) is the exception:
its file tools stay inside its own checkout. Outside it, `read` and
`grep` only reach the [saved outputs](/guide/config#how-much-of-a-result-the-model-reads)
of its own session.

The `confine_paths` setting of earlier versions is gone, and kage
ignores it in an existing config.

## plan mode

[Plan mode](/guide/plan-mode) is stricter than the other modes about
commands: `shell`, agents and MCP tools ask even when a rule allows them
or you approved them for the session. When you leave it, the session
goes back to the mode it was in before.

## validation

Broken configuration refuses to start: empty tool or server names,
empty patterns, patterns that do not compile, a command rule that is not
plain words or allows a program such as `sh`, a path with `..`, a site
written as an address, `allow` patterns for a tool with rules of its own,
or an unknown
`permissions.mode` print an error and exit 1.
