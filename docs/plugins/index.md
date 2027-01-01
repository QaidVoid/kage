# plugins

A plugin is a package written in [Stav](https://github.com/QaidVoid/stav),
a typed language that kage checks before it runs. A package can add
slash commands and key bindings, react to what happens in a session,
change what goes to the model, and act on sessions.

Handlers never touch the system themselves. A handler takes text and
returns a list of effects, such as `badge("done")`. kage performs each
effect, and only when you granted the package the
[capability](#capabilities) it needs.

Lua plugins no longer load. That includes scripts in the plugins
directory, packages with an `init.lua` entry, and your own
`~/.config/kage/init.lua` and `~/.config/kage/lua/` modules.

## a first package

A package is a directory in the plugins directory, which is
`~/.config/kage/plugins/` unless `plugins.dir` names another. The
directory has the same name as the package:

```sh
mkdir -p ~/.config/kage/plugins/greeter/modules
cd ~/.config/kage/plugins/greeter
```

`stav.pkg.stav` names it:

```stav
name = "greeter"
version = "0.1.0"
```

`kage.plugin.stav` says what it asks for and what it declares:

```stav
descriptor_version = 1
api = 1
description = "Says hello and marks finished runs"
capabilities = [draft_insert, session_status, hook_events]
commands = {
    hello = { description = "Say hello", aliases = ["hi"] }
}
keybindings = [{ lhs = "<F7>", command = "hello" }]
hooks = {
    done = { event = "agent_end" }
}
```

`init.stav` connects each declaration to a function in a module:

```stav
import "./modules/main.stav" as main

command hello { run = main.hello }
hook done { run_event = main.done }
timer calm { run = main.calm }
```

`modules/main.stav` holds the functions:

```stav
fn hello(input: Str) -> List<CommandEffect> = [
    show("hello #{input}"),
    insert("Say hello to #{input}"),
]

fn done(input: HookInput) -> List<Effect> = match input {
    agent_end(ok) => [badge(if ok { "done" } else { "failed" }), defer("calm", "", 5000)],
    _ => [],
}

fn calm(payload: Str) -> List<Effect> = [badge("")]
```

Grant what it asks for and start a session:

```sh
kage plugin grant greeter
kage
```

`/hello world` and `F7` run the command, and the status bar shows a
badge for five seconds after each run.

kage loads packages when a session opens, and again when you edit,
install, grant or remove one. Only that package starts fresh. The
others go on as they were, with their timers, what they show and the
programs they started. An open session switches to the new
version by itself: within about a second when it is idle, or once its
run ends when it is working. An agent that is already running keeps the
version it started with. New skills, agents and templates of a package
reach the next session you open.

A package that does not load shows a warning in the session that says
why, and `kage doctor` reports it too. When an edit breaks a package
that worked, open sessions keep using the version from before the edit
until the package loads again. While your config file has an error,
plugins stay as they are until you fix it. A change to a package's tools changes
what the model is sent, so the next request may not be served from the
provider's prompt cache.

## files

| File | Contents |
| --- | --- |
| `stav.pkg.stav` | the package's `name` and `version` |
| `kage.plugin.stav` | `descriptor_version`, `api`, the `capabilities` the package asks for, and what it declares |
| `init.stav` | which function handles each declaration |
| `modules/*.stav` | the functions, imported by `init.stav` |

`init.stav` has these blocks:

| Block | Function | Runs |
| --- | --- | --- |
| `command` | `Str -> List<CommandEffect>` | when you run the slash command |
| `completion` | `Str -> List<CompleteEffect>` | while you [type](#completing-input) |
| `hook` | `Str` or `HookInput -> List<Effect>` | after an [event](#events) |
| `timer` | `Str -> List<Effect>` | when an effect scheduled it |
| `tool` | `Str -> ToolReply` | when the model calls the [tool](#tools) |
| `transform` | `Str -> Str` | to rewrite a payload, as JSON text |
| `guard` | `Str -> Option<GuardEffect>` | before a session switches or forks |
| `on_finish` | `Int -> List<StatusEffect>` | when a run ends, with the number of runs so far |

Commands, dialogs and notifications work in the terminal UI and in the
[desktop and web client](/guide/desktop#slash-commands), and so do
completions. Key bindings, slots and highlight styles apply to the
terminal UI only.

When two packages bind the same key, the later one in name order wins.
Your own `keybindings` win over the
keys of every package.

`/greeter.hello` always runs the command of this package. The short
`/hello` works too, unless kage or a later package has a command with
that name.

With `replaces = true` in its declaration, a command takes the place of
the kage command with its name, so `new = { replaces = true }` makes
`/new` run yours. `/login`, `/mcp`, `/permission` and `/quit` cannot be
replaced.

A command with `args` in its declaration receives them as
`name=value` pairs separated by spaces. Without `args` it receives what
you typed.

## effects

| Effect | Does | Needs |
| --- | --- | --- |
| `show(text)` | shows text to the client that ran the command | |
| `insert(text)` | inserts text into the prompt (commands only) | `draft_insert` |
| `ask(dialog, state, next)` | opens a [dialog](#dialogs) (commands only) | |
| `badge(text)` | sets the package's status bar text, or removes it when empty | `session_status` |
| `note(text)` | sends a notification | |
| `emit(event, pattern, payload)` | fires an event | `context` for events with conversation text |
| `schedule(key, payload)` | runs a timer now | |
| `defer(key, payload, delay_ms)` | runs a timer once, later | |
| `repeat(key, payload, every_ms)` | runs a timer again and again, at most every 50 ms | |
| `cancel(key)` | drops a pending timer | |
| `fork(at)` | forks the session at an entry, or at the latest one | |
| `fork_to(at)` | forks and moves onto the fork | `session_write` |
| `switch(target)` | moves onto the session file at a path | `session_write` |
| `label(anchor, text)` | labels an entry | |
| `append(kind, data)` | records a custom entry with JSON data | `session_write` |
| `send(text, trigger_turn)` | sends a user message, which starts a turn in an idle session | `session_write` |
| `compact` | asks for a compaction | |
| `read_sessions(state, next)` | [asks](#asking-for-something) for the open sessions as JSON | |
| `read_entries(state, next)` | asks for the session's entries as JSON | `session_write` |
| `read_usage(state, next)` | asks for the [numbers of the session](#numbers-of-a-session) | |
| `set_option(name, value)` | sets an [option](/guide/config) of the running kage, with the value as text | |
| `highlight(group, fg, bg, bold, italic, underline, dim, reverse, link)` | styles a highlight group | |
| `read_options(state, next)` | asks for the option values as JSON | |
| `read_themes(state, next)` | asks for the theme names as JSON | |
| `read_highlight(group, state, next)` | asks for the style of a group as JSON, with links followed | |
| `set_slot(slot, rows)` | lays out a [region of the terminal UI](#slots) | `session_status` |
| `clear_slot(slot)` | restores a region | `session_status` |
| `restart_mcp(server)` | restarts an MCP server before the session's next run | `mcp` |
| `store(name, value)` | keeps a text for this package between runs of kage | |
| `forget(name)` | drops a kept text | |
| `read_store(state, next)` | asks for every kept text by name | |
| `session_store(name, value)` | keeps a text [with the session](#what-a-session-keeps) | |
| `session_forget(name)` | drops a text kept with the session | |
| `read_session_store(state, next)` | asks for every text kept with the session by name | |
| `turn_field(name, text)` | shows a [field](#what-a-session-keeps) on the line that closes the turn, or removes it when empty | `session_status` |
| `read_clock(state, next)` | asks for the time, as `unix_ms` and `local` | |
| `read_env(name, state, next)` | asks for a variable of the session's environment | `env:<name>` |
| `read_file(path, state, next)` | asks for the text of a project file | |
| `write_file(path, text)` | writes a project file | `fs_write` |
| `http(url, method, headers, body, timeout_secs, state, next)` | sends a request to a web server | `net:<host>` |
| `run(program, args, stdin, timeout_secs, state, next)` | runs a program in the project directory | `run:<program>` |

`set_option("theme", "kage-dawn")` switches the theme, which drops the
styles packages gave to the `Kage*` groups. An option a package sets
lasts until kage exits, and is not written to your config. In
`highlight`, only the group is required, and a `link` to another group
wins over the other fields.

## what a session keeps

`turn_field` adds something to the line that closes a turn, such as its
speed, in the terminal, the desktop app and the browser:

```stav
fn ended(payload: Str) -> List<Effect> = [turn_field("speed", "98 t/s")]
```

The field is saved with the session, so it is still there when you open
the session again, even without the package. A hook sets it on the turn
it was called for, also when that turn ended meanwhile, and a command on
the latest turn. Setting the same name again replaces the text, and an
empty text removes it. A text is one line of at most 120 characters, and
a turn shows at most 16 fields.

`session_store` keeps texts of your own with the session, such as a
running total. They belong to the conversation at that point: a fork
takes them along, and a rewind brings back the ones from before. A
package keeps at most 64 KiB in a session. `store` keeps a text for the
package itself, whichever session is open.

## asking for something

Functions cannot look anything up themselves. An effect with `next` asks
kage for something and names the function that continues with the answer.
`next` receives `state`, which is text of your own, and then the answer:

```stav
fn deploys(input: Str) -> List<CommandEffect> = [
  http("https://api.example.com/deploys/#{input}", state = input, next = shown),
]

fn shown(name: Str, reply: HttpReply) -> List<CommandEffect> = match reply {
  response(status, body, ..) => [show("#{name}: #{status} #{body}")]
  failed(error) => [show(error)]
}
```

`http`, `run` and `read_file` answer with one of these:

| Effect | Answer |
| --- | --- |
| `http` | `response(status, body, headers, truncated)` or `failed(error)` |
| `run` | `exited(code, stdout, stderr, truncated)` or `failed(error)` |
| `read_file` | `file(text)` or `failed(error)` |

`read_env` answers with `none` when the variable is not set, and
`read_store` and `read_session_store` with a `Map<Str, Str>`.

In a command, the effects after a request wait until its `next` is done.
In a hook or a timer, `http`, `run` and `read_file` go on in the
background while the other effects are performed, so several can run at
once. At most 16 can be busy in a project.

- `http` takes `GET`, `HEAD`, `POST`, `PUT`, `PATCH` or `DELETE`. It
  does not follow redirects and refuses private and local addresses. A
  body is cut at 2 MB. A request may take 30 seconds, or up to 300 with
  `timeout_secs`.
- `run` starts the program without a shell, with the environment of the
  session. Variables that `shell.scrub_env` hides, such as `*_TOKEN`,
  are left out, except those the package was granted with `env:<name>`. Each output is cut at 1 MiB. The program and what it started
  are stopped after 30 seconds, or up to an hour with `timeout_secs`.
- Files stay inside the project, are at most 2 MB, and never are files
  that hold secrets, such as `.env`.
- A package keeps at most 1 MiB, and no other package sees its texts.
  They are not encrypted, so do not keep secrets there.

## numbers of a session

`message_end` tells how one reply of the model went. A turn with tool
calls has several replies. This hook, set with `run_event` in
`init.stav`, shows the speed of the latest:

```stav
fn ended(input: HookInput) -> List<Effect> = match input {
  message_end(reply) => [turn_field("speed", speed(reply))]
  _ => []
}

fn speed(reply: ModelReply) -> Str =
  let ms = reply.took_ms - (reply.first_token_ms ?? 0)
  in if ms > 0 { "#{reply.usage.output * 1000 / ms} t/s" } else { "" }
```

A `ModelReply` has these fields:

| Field | Value |
| --- | --- |
| `id` | the id of the message |
| `usage` | the tokens of the reply, as `input`, `output`, `cache_read` and `cache_write` |
| `model` | the model that answered, such as `anthropic/claude-opus-5-6` |
| `effort` | the thinking level, or `none` |
| `cost` | the price of the reply in USD, or `none` when kage knows no price |
| `first_token_ms` | the time from sending the request to the first text, thinking or tool call, or `none` |
| `took_ms` | the time from sending the request to the end of the reply |

`read_usage` answers with the totals of the session, also while a run
goes on, as a `SessionUsage`:

| Field | Value |
| --- | --- |
| `total` | the tokens so far, as in `usage` above |
| `context_used`, `context_window` | the tokens in the context and how many fit. The window is 0 when kage does not know it |
| `context_estimated` | whether `context_used` is an estimate, as it is after a compaction |
| `cost` | the cost so far in USD |
| `cost_status` | `recorded`, `estimated`, or `incomplete` when some replies had no price |
| `model`, `effort` | the model and thinking level of the session |
| `limits` | the usage limits the provider sent with the latest reply, each with a `name`, `used_percent` from 0 to 100, and `resets_at` or `none` |
| `cache_expires_at` | when the provider drops the cached prompt, or `none` when it does not say or nothing is cached |

The times are in Unix milliseconds, like `unix_ms` of `read_clock`. The
limits are named after what they count, such as `requests`, `tokens` or
`input_tokens`. Those of a ChatGPT subscription are named after their
window, such as `5h` or `7d`. Anthropic, OpenAI and compatible providers
that send the same headers report limits. Only Anthropic's own API says
how long it keeps the cache. Limits and cache are empty until the first
reply after you open a session or switch its model.

## dialogs

A command can ask the user something. `ask` opens a dialog and names the
function that continues with the answer:

```stav
fn rename(input: Str) -> List<CommandEffect> = [
  ask(prompt("New name", placeholder = "a short title"), next = named),
]

fn named(state: Str, answer: Option<Str>) -> List<CommandEffect> = match answer {
  none => []
  name => [show("Renamed to #{name}")]
}
```

| Dialog | Shows | Answer |
| --- | --- | --- |
| `pick(title, choices)` | a list of `{ label, value, detail }` rows, where only `label` is required | the row's `value`, or its label |
| `confirm(title, message)` | a yes or no question | `yes` |
| `prompt(title, placeholder)` | a one-line input | the text |
| `edit(title, text)` | a text editor | the text |

The answer is `none` when the user dismisses the dialog, says no, or uses
a client that has no dialogs, such as an editor. `state` is text of your own that `next`
receives first, so several dialogs can build on each other. The effects
after `ask` wait until `next` and its dialogs are done. One command can
open at most 100 dialogs.

## completing input

A `completion` block names a function that gets the text before the
cursor and offers what could stand there. It needs the `context`
capability:

```stav
fn issues(text: Str) -> List<CompleteEffect> =
  if text.endsWith("#") { [read_file("ISSUES.md", next = listed)] } else { [] }

fn listed(state: Str, reply: FileReply) -> List<CompleteEffect> = match reply {
  file(text) => map(lines(text), fn(line) = CompleteEffect.offer(line, replaces = "#"))
  failed(..) => []
}
```

`offer(value, label, detail, replaces)` puts one row into the popup.
Accepting it replaces the last word before the cursor with `value`, or
the text `replaces` when you give one, which has to be how the text
before the cursor ends. The other effects a completion function can
return are the ones that [ask for something](#asking-for-something).

kage asks the sources of the last package first, and the first that
offers something wins. The built-in file and MCP completions show until
then, and stay when no source offers anything. Typing never waits for a
source. A draft that starts with `/` completes commands and asks no
source.

## slots

The terminal UI has six regions around the conversation that a package
can lay out: `header`, `input_pill` (the upper edge of the input box),
`activity` (what the run is doing, after `input_pill` on the same edge),
`input_status` (the lower edge of the input box, around the context
meter), `footer` and `start` (the card of an empty conversation). `set_slot` names one and lists its rows:

```stav
fn bar(input: Str) -> List<Effect> = [
  set_slot("footer", [
    { left = [segment("hint")], right = [segment("model"), segment("context")], sep = " | " },
    { left = [span("deploy: green", hl = "KageSuccess")], right = [segment("cwd")] },
  ]),
]
```

A `segment` is one of kage's own components, which the
[component reference](/reference/components#slots) lists. A `span` is
your own text. It takes `hl`, `fg`, `bg`, `bold`, `dim`, `italic` and
`underline`, where a color is a highlight group, a theme role such as
`muted_fg` or a color name. `sep` stands between two items and is a
space by default.

`footer` takes up to four rows and the other slots take one. `start`
shows each `left` item of its rows on its own line, and its `mark` item
puts the kage cat on the input box. A header or footer
row that has nothing to show takes no space.

kage draws the last layout it got and never calls the package while it
draws. To keep a span current, set the slot again from a hook, or from a
timer that `repeat` runs. When two packages set the same slot, the last
one wins.

## events

`/events` lists the events a hook can name, with their kind:

- **notification** events report what happened, such as `agent_end`,
  `tool_call` and `message_end`. A `hook` handles them, after the fact
  and off the session's path, so a slow hook never delays a run.
- **transform** events pass their payload through each package's
  `transform`: `transform_context`, `before_provider_request` and
  `compact_prepare`.
- **predicate** `should_stop_after_turn` ends a run after a turn when a
  handler answers with a `deny` guard effect.
- **veto** events `session_before_switch` and `session_before_fork` go
  to each `guard`, which can `deny(reason)` or point the action
  elsewhere with `tighten(target)`.

A hook's `pattern` narrows it, for example to one tool of `tool_call`.
Handlers with a larger `priority` run first. A package can declare its
own events under its name, such as `greeter:said`, and any package with
the `context` capability can handle them.

Each handler call has one second. All transforms and guards of one
event share half a second. A handler that fails or runs over changes
nothing: the payload stays as it was and the action goes ahead. The
failure is logged to the notifications.

## tools

A package can give the model tools. Describe each one in
`kage.plugin.stav`:

```stav
capabilities = [tools]

tools = {
  count_words = {
    description = "Count the words of a file"
    risk = "read"
    params = [
      { name = "path", description = "The file to count" },
      { name = "unit", values = ["word", "line"], optional = true },
    ]
  }
}
```

Name its function in `init.stav`:

```stav
import "./modules/count.stav" as count

tool count_words { run = count.run }
```

The function takes the input as JSON text. It cannot read files itself,
so it asks for calls of other tools and names the function that
continues with their answers, here in `modules/count.stav`:

```stav
struct Input { path: Str }

fn run(input: Str) -> ToolReply =
  let parsed: Result<Input, Str> = parseJson(input)
  in match parsed {
    ok(value = i) => ToolReply.call(
      calls = [Call { tool = "read", input = toJson({ path = i.path }) }],
      state = i.path,
      next = count,
    )
    err(error = e) => ToolReply.fail("bad input: #{e}")
  }

fn count(path: Str, answers: List<Answer>) -> ToolReply = match answers[0] {
  ok(text, ..) => ToolReply.done("#{path} has #{len(text.split(" "))} words")
  failed(error) => ToolReply.fail(error)
}
```

| Reply | Does |
| --- | --- |
| `done(text, detail)` | gives the model `text`. `detail` is optional JSON text for the client that draws the result |
| `fail(error)` | tells the model that the call failed |
| `call(calls, state, next, status)` | runs `calls` in order, then calls `next` with `state` and one answer for each. `status` shows while they run |

A tool can call every tool of the session: `read`, `write`, `shell`,
`web_fetch`, the tools of MCP servers and those of other packages. Each
call follows your permission rules and asks you when they say so. A
denied call is a `failed` answer. An answer holds what the model would
read of the same call, so a long one is cut and names the file with the
rest ([how much of a result the model
reads](/guide/config#how-much-of-a-result-the-model-reads)). A tool that
another tool called cannot call more tools. One call can ask 64 times, for at most 32 calls each
time.

A tool declares:

| Field | Meaning |
| --- | --- |
| `description` | what the model reads about it |
| `params` | its parameters, each with a `name`, a `kind` (`string`, `integer`, `number`, `boolean` or `list` for a list of strings), a `description`, the `values` it takes and whether it is `optional` |
| `schema` | a JSON schema as text, in place of `params` |
| `risk` | `read`, `write`, `exec` or `network`, which decides how the permission rules treat it. The default is `exec` |
| `parallel` | whether it may run beside other tools |
| `replaces` | whether it takes the place of the kage tool with its name. Without it, a tool with a taken name is left out |

## model providers

A package can add a provider whose server speaks the OpenAI, Anthropic
or Gemini format, by declaring it in `kage.plugin.stav`:

```stav
capabilities = []
hosts = ["api.acme.example"]
env = ["ACME_API_KEY"]

providers = {
  acme = {
    base_url = "https://api.acme.example/v1"
    display_name = "Acme"
    models = [{ id = "acme-large", context = 200000, max_output = 32000 }]
  }
}
```

The fields are those of a [custom provider](/guide/providers#custom-providers)
in your settings, and the models are addressed the same way, here as
`acme/acme-large`. The package has to ask for the servers it names in
`base_url` and `models_url`, and for the variable that holds the key,
which is always `<ID>_API_KEY`. `api_key_env = ""` is for a server that
needs no key. kage sends the request and the key itself, so the package
never sees either. The grant also covers a key you saved with
`kage auth login acme`.

A package cannot take the id of a provider kage knows. A provider of
your own settings with the same id wins.

## skills, agents, templates and themes

A package can bring files in the formats you use in your own config.
Name the directories in `kage.plugin.stav`:

```stav
capabilities = [context]
resources = {
  skills = ["skills"]
  templates = ["templates"]
  agents = ["agents"]
  themes = ["themes"]
}
```

[Skills and prompt templates](/guide/config#skills-and-templates) become
commands,
[agents](/guide/agents) can be delegated to, and
[themes](/guide/themes) can be picked. All but themes hold text for the
model, so they need the `context` capability. A skill, template, agent or
theme of your own keeps its name when a package has one with the same
name, and a package never replaces an agent that comes with kage.

## MCP servers

A package can add [MCP servers](/guide/mcp), with either a command or a
url:

```stav
capabilities = []
programs = ["notes-mcp"]
env = ["NOTES_TOKEN"]

mcp_servers = {
  notes = { command = "notes-mcp", args = ["--stdio"] }
}
```

The command has to be in `programs`, or the server of the url in
`hosts`. The process starts without the variables `shell.scrub_env`
hides, except those the package was granted with `env:<name>`. A server
of your own settings keeps its name when a package has one with the same
name.

## ACP agents

A package can also add external
[ACP agents](/editors/acp-client), which you then pick as `acp:<name>`:

```stav
capabilities = []
programs = ["some-agent"]

acp_agents = {
  reviewer = { command = "some-agent", args = ["acp"] }
}
```

The same rules apply: the command has to be in `programs`, the hidden
variables stay hidden, and an agent of your own settings keeps its name.
A package cannot say what its agent may do. As a session it asks you, and
as a model every request for permission is denied. Copy it into your own
settings to give it [rules](/editors/acp-client#tool-permissions).

## capabilities

A package asks for capabilities in `kage.plugin.stav`, and loads once
you granted them all:

| Capability | Lets the package |
| --- | --- |
| `draft_insert` | insert text into the prompt |
| `session_status` | show text in the status bar and on finished turns, and lay out the [slots](#slots) |
| `hook_events` | handle events |
| `context` | see and change conversation text and what you type |
| `session_write` | read entries, move and fork the session, and send messages |
| `tools` | give the model [tools](#tools) |
| `mcp` | restart MCP servers |
| `fs_write` | write files in the project |
| `net:<host>` | send requests to that server, or to any public server with `net:*` |
| `env:<name>` | read that environment variable |
| `run:<program>` | run that program with any arguments |

```sh
kage plugin grant greeter                 # everything it declares
kage plugin revoke greeter session_write  # take one back
```

The grants live under `plugins.capabilities` in your config.

## installing packages

[kura](/plugins/kura) is the registry `kage plugin` installs packages
from.
