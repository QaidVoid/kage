# providers

kage talks to LLM providers through ids addressed as
`provider-id/model-id`, e.g. `kage -m anthropic/claude-sonnet-4-6` or
`kage -m deepseek/deepseek-v4-pro`. The older `provider-id:model-id`
form still works anywhere a model is named. Every provider kage knows is either
built in, part of the OpenAI-compatible catalog, or declared by you
under `providers.custom.*`.

## built-in providers

| id          | provider            | credential env      |
| ----------- | ------------------- | ------------------- |
| `anthropic` | Anthropic           | `ANTHROPIC_API_KEY` |
| `openai`    | OpenAI              | `OPENAI_API_KEY`    |
| `google`    | Google Gemini       | `GEMINI_API_KEY`    |
| `acp`       | external ACP agents | -                   |

`openai` speaks OpenAI's Responses API. `kage auth login openai` offers
two ways in: an API key, or a ChatGPT sign-in that serves the same
models from your ChatGPT plan instead of API billing. An exported
`OPENAI_API_KEY` wins over a saved sign-in.

With the ChatGPT sign-in, `openai` offers the models your plan may use,
as ChatGPT's own model list reports them, with the largest context
window it accepts and no per-token cost. kage saves that list in
`~/.cache/kage/chatgpt-models.json` when you sign in and keeps it
current like the catalog (see [model catalog](#model-catalog)).
Without it, the catalog's OpenAI
models are offered instead.

A model draws by calling OpenAI's hosted image tool, which runs at
OpenAI and is billed on its own. kage offers it only when asked:

```stav
providers.overrides.openai.image_generation = true
```
`acp` is not an HTTP provider and cannot be overridden here. Its agents
are configured under `acp.*`.

The Gemini provider's id is `google`; `gemini` names only the wire
protocol a custom provider selects with `kind = "gemini"` below.

## openai-compatible providers

Each of these is an OpenAI-compatible endpoint, except
`commandcode-claude` and `kenari-claude`, which speak the Anthropic
Messages format. kage
registers one when a credential is available, and its models become
addressable as `<id>:<model>`:

| id                      | provider                      | credential env       | default base URL                              |
| ----------------------- | ----------------------------- | -------------------- | --------------------------------------------- |
| `zai`                   | Z.AI                          | `ZAI_API_KEY`        | `https://api.z.ai/api/paas/v4`                |
| `zai-coding-plan`       | Z.AI Coding Plan              | `ZAI_CODING_API_KEY` | `https://api.z.ai/api/coding/paas/v4`         |
| `zhipuai-coding-plan`   | Zhipu AI Coding Plan          | `ZAI_CODING_API_KEY` | `https://open.bigmodel.cn/api/coding/paas/v4` |
| `deepseek`              | DeepSeek                      | `DEEPSEEK_API_KEY`   | `https://api.deepseek.com/v1`                 |
| `groq`                  | Groq                          | `GROQ_API_KEY`       | `https://api.groq.com/openai/v1`              |
| `mistral`               | Mistral                       | `MISTRAL_API_KEY`    | `https://api.mistral.ai/v1`                   |
| `cerebras`              | Cerebras                      | `CEREBRAS_API_KEY`   | `https://api.cerebras.ai/v1`                  |
| `xai`                   | xAI                           | `XAI_API_KEY`        | `https://api.x.ai/v1`                         |
| `openrouter`            | OpenRouter                    | `OPENROUTER_API_KEY` | `https://openrouter.ai/api/v1`                |
| `fireworks-ai`          | Fireworks AI                  | `FIREWORKS_API_KEY`  | `https://api.fireworks.ai/inference/v1`       |
| `moonshotai`            | Moonshot AI                   | `MOONSHOT_API_KEY`   | `https://api.moonshot.ai/v1`                  |
| `kimi-for-coding`       | Kimi for Coding               | `KIMI_API_KEY`       | `https://api.kimi.com/coding/v1`              |
| `xiaomi`                | Xiaomi                        | `XIAOMI_API_KEY`     | `https://api.xiaomimimo.com/v1`               |
| `xiaomi-token-plan-ams` | Xiaomi Token Plan (Europe)    | `XIAOMI_API_KEY`     | `https://token-plan-ams.xiaomimimo.com/v1`    |
| `xiaomi-token-plan-cn`  | Xiaomi Token Plan (China)     | `XIAOMI_API_KEY`     | `https://token-plan-cn.xiaomimimo.com/v1`     |
| `xiaomi-token-plan-sgp` | Xiaomi Token Plan (Singapore) | `XIAOMI_API_KEY`     | `https://token-plan-sgp.xiaomimimo.com/v1`    |
| `commandcode`           | Command Code                  | `CMD_API_KEY`        | `https://api.commandcode.ai/provider/v1`      |
| `commandcode-claude`    | Command Code (Claude)         | `CMD_API_KEY`        | `https://api.commandcode.ai/provider`         |
| `kenari`                | Kenari                        | `KENARI_API_KEY`     | `https://kenari.id/v1`                        |
| `kenari-claude`         | Kenari (Claude)               | `KENARI_API_KEY`     | `https://kenari.id`                           |
| `opencode-go`           | OpenCode Go                   | `OPENCODE_API_KEY`   | `https://opencode.ai/zen/go/v1`               |

The four `xiaomi*` ids share one key, and so do the two coding plans,
the two `commandcode` ids and the two `kenari`
ids. `zai` is billed apart from the coding
plans and needs its own key.

The model picker lists the models the [catalog](#model-catalog) knows
for each provider. Every provider in the table has catalog entries, so
pick a model from the picker or name one yourself, as in
`kage -m kimi-for-coding:k3`.

### Z.AI and Zhipu AI

Z.AI sells a GLM coding plan in two regions, and kage has a provider
for each:

| id                    | plan                         | endpoint                                      |
| --------------------- | ---------------------------- | --------------------------------------------- |
| `zai-coding-plan`     | Z.AI coding plan (global)    | `https://api.z.ai/api/coding/paas/v4`         |
| `zhipuai-coding-plan` | Zhipu AI coding plan (China) | `https://open.bigmodel.cn/api/coding/paas/v4` |

Both read the same key: `ZAI_CODING_API_KEY`, or the key saved with
`kage auth login zai-coding-plan`. A key saved with
`kage auth login zhipuai-coding-plan` is used for the China plan
instead, when there is one. Each plan lists the models the
[curated catalog](#model-catalog) publishes for it. `zai` is the
pay-as-you-go API with its own key.

If only one endpoint is reachable from your network, point the other
plan at it with a `base_url` override (see below), for example:

```stav
providers.overrides."zhipuai-coding-plan".base_url = "https://api.z.ai/api/coding/paas/v4"
```

kage shapes requests to `zai`, both coding plans and any custom
provider whose `base_url` is on `api.z.ai` or `open.bigmodel.cn` the
way Z.AI expects: `max_tokens` for the output limit, the system prompt as a
`system` message, `thinking` with `type` `enabled` or `disabled` (and
`clear_thinking: false` when enabled), `reasoning_effort` only for
models that list effort values, and `tool_stream: true` when tools
are sent (except to `glm-4.5` models). kage sends its own
`User-Agent`.

### Command Code

Command Code (commandcode.ai) fronts many model vendors behind one
key and two wire formats. kage registers a provider for each:

| id                   | format                  | endpoint                                 |
| -------------------- | ----------------------- | ---------------------------------------- |
| `commandcode`        | OpenAI Chat Completions | `https://api.commandcode.ai/provider/v1` |
| `commandcode-claude` | Anthropic Messages      | `https://api.commandcode.ai/provider`    |

Both read the same key: `CMD_API_KEY`, or the key saved with
`kage auth login commandcode`. The Claude models are served on the
Messages endpoint only and list under `commandcode-claude`, with
prompt caching and thinking following the Anthropic rules. Everything
else lists under `commandcode`. Models are addressed as
`commandcode/gpt-6-astra` or `commandcode-claude/claude-sonnet-5-5`.

Command Code is subscription-based, so its models carry no per-token
pricing: the footer and the agents list show no dollar amount for
them. The model list is rebuilt on a schedule from Command Code's
published model list (which models exist, their names, context
windows and wire placement) and the official `command-code` CLI
catalog (thinking levels), so new and retired models reach a catalog
refresh without anything being changed by hand.

Command Code retains request data by default, though most models
already route through zero-retention upstreams without asking. To
guarantee it, opt into their zero data retention flag on both
flavors:

```stav
providers.overrides.commandcode.headers."x-cmd-zdr" = "1"

providers.overrides."commandcode-claude".headers."x-cmd-zdr" = "1"
```

ZDR requests route only to ZDR-capable upstreams, fail with a 422
when none have capacity, and can cost more. See [Command Code's ZDR
docs](https://commandcode.ai/docs/resources/zdr).

### Kenari

Kenari (kenari.id) serves every model on both wire formats behind one
key. kage registers a provider for each:

| id              | format                  | endpoint               |
| --------------- | ----------------------- | ---------------------- |
| `kenari`        | OpenAI Chat Completions | `https://kenari.id/v1` |
| `kenari-claude` | Anthropic Messages      | `https://kenari.id`    |

Both read the same key: `KENARI_API_KEY`, or the key saved with
`kage auth login kenari`. The Claude models list under
`kenari-claude`, so prompt caching and thinking follow the Anthropic
rules. Everything else lists under `kenari`. Models are addressed as
`kenari/gpt-6-luna` or `kenari-claude/claude-sonnet-5-5`.

The bundled list carries only the models Kenari's
[subscription plans](https://kenari.id/en/docs/subscriptions) cover,
with no per-token pricing. Which of them your plan includes depends on
the tier. Other Kenari models still work when named directly, and are
billed to your balance. The list is rebuilt on a schedule from
Kenari's plans and published model list, taking names and release
dates from models.dev where it lists the model.

### OpenCode Go

[OpenCode](https://opencode.ai/docs/go) fronts a pooled model catalog
through its Go gateway, a cheaper relay with a smaller list:

| id            | endpoint                        |
| ------------- | ------------------------------- |
| `opencode-go` | `https://opencode.ai/zen/go/v1` |

It reads `OPENCODE_API_KEY`, or the key saved with
`kage auth login opencode-go`. Models are addressed as
`opencode-go/grok-4.7`.

Every request to an `opencode.ai` endpoint, including a custom provider
pointed there, carries the `x-opencode-session` and `x-opencode-client`
headers OpenCode routes by. The session header holds the kage session
id. A header of the same name under the provider's `headers` replaces
it.

## credentials

A provider registers when a key is reachable from either source, first
match wins:

1. the credential environment variable from the tables above;
2. the key saved by `kage auth login <provider-id>`
   (`~/.local/share/kage/kage.auth.stav`, mode `0600`).

`kage auth login` with no argument opens a picker that also lists your
custom providers and the media tools. Rows marked `*` already have a
stored credential. `kage auth list` shows where each provider's key
would come from, custom providers included, and each media tool that
calls a `base_url` of its own. Inside the TUI, `/login [provider]` runs
the same flow: the UI suspends, the credential prompt takes over the
terminal, and the model list refreshes in place when a key is saved.

A key that kage holds stays out of the conversation. When a tool or a `!`
command prints one, the model, the screen and the session file get
`[redacted: a key kage holds]` instead. This covers provider keys, logins,
MCP tokens and the token of `kage serve`. It guards against accidents: a
command that encodes or splits a key still gets it out, and keys kage does
not know, such as those of your own project, are not touched.

## overriding a provider

`providers.overrides.<provider-id>` replaces the base URL or the key variable
of a built-in or catalog provider, or adds headers to every request.
`acp` cannot be overridden:

```stav
providers.overrides.deepseek = {
    base_url = "https://relay.internal/v1"
    api_key_env = "DEEPSEEK_RELAY_KEY"
}

providers.overrides.deepseek.headers."X-Team" = "infra"
```

Fields left out keep the provider's default.

### model metadata overrides

Add `providers.overrides.<provider-id>.models` entries to override model metadata
from a built-in provider, the catalog, or the ChatGPT plan's model list:

```stav
providers.overrides.deepseek.models = [
    {
        id = "deepseek-v4-pro"
        context = 262144
        max_output = 32768
        interleaved = "reasoning_content"
    }
]
```

Each entry matches a model by `id` and patches only the fields it sets.
Unmentioned fields and all other models stay unchanged. An id not in the
provider's model list adds a model. Entries accept the same fields as
[custom provider models](#custom-providers): `name`, `context`, `max_output`,
`reasoning`, `efforts`, `input`, `produces`, `interleaved`, and `cost`.
Empty strings and lists inherit the existing value. A supplied `cost`
replaces the whole cost object rather than merging individual prices.
There is no syntax to clear an inherited `interleaved` value. Setting
`context` also replaces any separate prompt input limit from the catalog,
so the configured window is the one used for context tracking.

These overrides change metadata, not the provider's wire protocol, and do
not make unsupported features work. Like other provider configuration,
they belong only in the user config, not project config.

## request headers

`headers` adds HTTP headers to every request a provider sends. It
works on built-in and catalog providers under `providers.overrides.<id>` and
on custom providers under `providers.custom.<id>`, and the headers
go out after kage's own. A header of the same name replaces kage's own.
The exception is `anthropic-beta`, where kage joins the beta it needs
with yours, so both are sent:

```stav
providers.overrides."zhipuai-coding-plan".headers."X-Team" = "infra"

providers.custom.relay.headers.Authorization = "Basic c2VydmljZTpwdW5jdWF0aW9u"
```

The inline form works too:
`headers = { "X-Team" = "infra" }` inside the provider's table.

## custom providers

`providers.custom.<id>` registers a provider kage does not know. The
id must be lowercase letters, digits, and dashes. It becomes the
`<provider-id>` half of `provider-id/model-id`:

```stav
providers.custom."llama-local" = {
    kind = "openai"                      # openai (default), anthropic, or gemini
    base_url = "http://localhost:8080/v1"
    display_name = "Llama (local)"       # shown in the picker, defaults to the id
    api_key_env = ""                     # no key needed. Omit to use LLAMA_LOCAL_API_KEY
}

# one entry per model
providers.custom."llama-local".models = [
    {
        id = "llama-3-70b"
        name = "Llama 3 70B"
        context = 131072                     # optional, in tokens
        max_output = 8192                    # optional, in tokens
        efforts = ["low", "medium", "high"]  # optional, see the model keys below
        input = ["text", "image"]            # optional: text, image, pdf, audio, video
        produces = ["text"]                  # optional: what it outputs, text when unset
        # optional, USD per million tokens. cache_read and cache_write are optional
        cost = { input = 0.27, output = 1.10, cache_read = 0.07, cache_write = 0.0 }
    }
]

providers.custom.relay = {
    kind = "anthropic"
    base_url = "https://relay.internal"
    api_key_env = "RELAY_API_KEY"
}

providers.custom.relay.headers.Authorization = "Basic c2VydmljZTpwdW5jdWF0aW9u"

providers.custom.relay.models = [
    { id = "sonnet-relay", name = "Sonnet via relay" }
]
```

Models are addressed as `llama-local/llama-3-70b` and
`relay:sonnet-relay`, and appear in the model picker once their key is
available. A provider whose `api_key_env` is set to a non-empty
variable that is unset (and has no saved key) is skipped. With
`api_key_env = ""` it registers unconditionally, which is what
keyless local endpoints want.

A model whose `produces` (or catalog entry) includes `image` is asked
for images and can answer with them: Gemini models through
`responseModalities`, and `openai`-kind models through the
`modalities` field OpenRouter and compatible gateways read. The images
land in the reply and in the session like attached ones, without
bloating the session file. On later turns a Gemini model that draws
gets its own images back, so "make it blue" edits the last one; other
models read a short note where each image was. `/image save` writes
the newest one into the project.

A custom id that matches a catalog provider, such as `deepseek`,
replaces that provider. kage prints a warning at startup naming the
id, and the picker offers only the models the custom provider declares.
Cost tracking follows the same rule: prices come from the custom
models' `cost` keys, never from the catalog, even for a model id the
catalog prices.
Built-in ids are refused; override those with `providers.overrides.<id>`.

The provider keys `tool_use`, `thinking` and `caching` are accepted
but change nothing: kage always sends tool definitions, and thinking
goes back to the model as described under [thinking](#thinking).

Some `anthropic` gateways count cached tokens inside `input_tokens`
instead of beside it, which makes the context gauge and the cost read
about double. kage notices this by itself: Anthropic reports less input
than cached tokens on a cache hit, so a response whose `input_tokens`
covers its cached tokens has them taken back out. Set
`input_includes_cache = true` to do that for every response of a
provider. `openai` endpoints always count this way, so kage corrects
them without the key.

Five optional model keys describe what a model accepts and costs,
since kage has no catalog entry for it:

- `reasoning`: `false` for a model that does not think, which sends no
  thinking setting. `true` offers every level.
- `efforts`: the effort values the model takes (`none`, `minimal`,
  `low`, `medium`, `high`, `xhigh`, `max`, `ultra`). Implies `reasoning = true`
  and limits the levels to these.
- `input`: the kinds of input the model takes. Attaching an image to a
  model whose `input` leaves out `image` warns, and the image is not
  sent. An audio clip you attach is sent only to a model whose `input`
  lists `audio` (as MP3 or WAV for `kind = "openai"`); any other model
  reads a line saying a clip was there.
- `interleaved`: for `kind = "openai"`, the assistant message field
  the model reads its own reasoning back from during a tool loop,
  `reasoning_content` or `reasoning_details` (the models.dev
  `interleaved.field`). Left out, reasoning goes back in the field it
  streamed in (`reasoning_content` or `reasoning`).
- `cost`: prices in USD per million tokens, with the same fields as
  the catalog: `input` and `output`, plus the optional `cache_read`
  and `cache_write`. Cache reads without a price are billed at the
  input rate and cache writes at the output rate. Every price must be
  a finite number and not negative, or kage refuses to start. A model
  without `cost` has no known price. Its cost counts as zero, so the
  footer and the agents list show no dollar amount for it.

A model with neither `reasoning` nor `efforts` sends a level you pick
unchanged, and no level while thinking is automatic.

`kage models fetch <id>` lists what an endpoint serves, and
`kage models fetch <id> --save` adds the models the config does not
list yet as `[[...models]]` tables.

### model lists from a URL

An endpoint that publishes its models with their limits, inputs and
thinking levels, such as a models.dev-style directory document, does
not need them copied into the config. Name it with `models_url`:

```stav
providers.custom.lab = {
    base_url = "https://lab.example/v1"
    models_url = "https://lab.example/models.json"
}

# optional: fix what the list gets wrong, field by field
providers.custom.lab.models = [
    { id = "lab-large", context = 200000 }
]
```

kage keeps that list in `~/.cache/kage/providers/<id>.json` and
refreshes it with the [model catalog](#model-catalog). It is fetched
when the provider is saved from the settings, and
`kage models refresh` or `kage models fetch <id> --save` fetch it at
once. A `[[...models]]` table for a listed id changes only the fields
it sets, and keeps the rest of the listed model. One for an id the
list lacks adds that model. The key and headers are sent to the
`models_url` only when it shares the base URL's host and port.

## model catalog

kage ships a snapshot of a curated catalog for its providers: model
names, context and output limits, pricing, accepted inputs and thinking
options. The model picker shows each model's inputs on the right.
Attaching an image while the model's inputs leave out `image` warns,
and the image is not sent.

That catalog is built by [kage-models](https://github.com/QaidVoid/kage-models),
which merges [models.dev](https://models.dev) with the model lists and
subscription plans the other providers publish. models.dev alone
cannot describe Command Code, and its Kenari entry lists the wider
pay-as-you-go catalog rather than what the plans cover. kage reads the
merged document and never contacts those upstreams itself.

kage keeps a copy of the current catalog in
`~/.cache/kage/models.json` (`$XDG_CACHE_HOME/kage`) and lays it over
the snapshot: it adds models to the providers kage knows and updates
their metadata. It never adds a provider or changes a provider's
endpoint or credentials. A missing cache falls back to the snapshot.

While kage runs (the TUI, `kage serve`, `kage rpc` or the shared
host), it checks for a newer catalog once a day. It refreshes the
ChatGPT plan's model list with a sign-in, and the lists of
[custom providers with a `models_url`](#model-lists-from-a-url), the
same way. The first check waits
half a minute after start. A catalog that has not changed costs one
small request. A new one reaches every running kage within a quarter
of an hour, with no restart: the TUI's model picker, and the model
choices a desktop or editor session is sent next. `kage models refresh` fetches them all at once whenever you
ask.

```stav
models = {
    auto_refresh = true          # false: no automatic network refresh
    refresh_interval_hours = 24  # how often to check, at least 1
}
```

`models.instructions` tells a model something the others need not hear.
Each key is a glob pattern of `provider/model` names, and its text goes to
the end of the system prompt:

```stav
models.instructions = {
    "*"          = "Keep replies short."
    "openai/*"   = "Read a file before you edit it."
}
```

A model gets the text of the longest pattern that matches it, so `*` is
for models no other pattern names. The text follows a model switch within
a session. Agents that a session starts get it too. Edits apply to
sessions opened later.

Only the user config sets `models`. With `auto_refresh = false`,
automatic filesystem, credential and cache reloads still apply locally
cached state, but do not fetch model lists. Explicit authentication and
provider settings actions can fetch a missing list; `kage models refresh`
is a separate deliberate network refresh. To go back to the snapshot,
set `auto_refresh = false`, delete the cache and restart kage.

The host owns provider registration.
The TUI model picker uses the host's list rather than an independent local
registry. A reload updates the current default model while preserving a
startup `-m` choice. An explicitly requested model that is unavailable
fails rather than silently selecting a different model.

Because the catalog is curated upstream, a refresh can bring Command
Code and Kenari model changes too, not only the models.dev ones. Pass
`--source` to read a catalog from somewhere else, such as a local file
for an offline run, or set `KAGE_CATALOG_URL` to change it for every
run.

## usage and costs

Native sessions save each accepted or rejected attempt's calculated USD
estimate with its reported token usage and the model that ran it. Reopening
uses those saved amounts, so later price changes, provider overrides, or
switches between API credentials and a subscription do not reprice past
attempts. Known free usage is recorded as zero; missing pricing is recorded
as unknown. These are kage's estimates, not provider invoices.

Older recordings without saved amounts are estimated using each recorded
model's currently available prices. kage does not substitute the current
execution model's price when an old model or its price is unavailable.
The footer, `/usage`, and desktop cost labels distinguish:

- `$1.20`: saved amounts with known pricing.
- `~$1.20`: some amounts were estimated from older token records.
- `$1.20 (partial)`: a subtotal with some usage unpriced.
- `cost unknown`: usage exists but no dollar subtotal is known.

The terminal UI's footer and agents list leave the cost out when nothing
was spent or no dollar subtotal is known, as for a model without prices,
and `/usage` says `nothing spent`. They show tokens the same way, as
`in 12.3k out 4.5k`, where `in` counts the input the cache did not serve.

Cost follows the selected branch through resume, clone, fork, and rewind.
Compaction does not erase earlier charges. An agent's inherited conversation
is context, not new spending by that agent, so its own billable totals begin
when it starts. Parent displays can still include its children's own costs.

## thinking

A session's thinking level is one of `off`, `minimal`, `low`,
`medium`, `high`, `xhigh`, `max` and `ultra`, or automatic. Automatic is the default:
it sends `high`, or the nearest level the model accepts when it has no
`high` (the higher one on a tie). A level you choose with
`alt+t`, the settings dialog or `ui.thinking_level` is fitted the
same way, and only an explicit `off` turns thinking off. On a model
that cannot switch thinking off, `off` becomes its lowest level.
`alt+t` only visits levels the model accepts. The start card shows an
automatic level as `high (auto)`, and the settings dialog and editors
name it `auto`.

The catalog lists how each model takes thinking, and kage maps the
level onto it:

| model takes        | kage sends |
| ------------------ | ---------- |
| effort values      | the effort named like the level. `none` is `off`. |
| a token budget     | the level's budget (`minimal` 1024 to `max` 65536 tokens), kept within the model's bounds |
| an on/off switch   | on for any level other than `off`, shown as `high` |
| nothing to set     | no thinking setting |

On the wire, Anthropic effort models get adaptive thinking with
`output_config.effort`, and budget models get `budget_tokens`. OpenAI
models get `reasoning_effort` (`reasoning.effort` on the Responses
API). Gemini models get `thinkingLevel` or `thinkingBudget`.
OpenAI-compatible models with an on/off switch get `thinking.type`
`enabled` or `disabled`. Z.AI endpoints get the shape described under
[Z.AI and Zhipu AI](#z-ai-and-zhipu-ai).

Reasoning goes back to the model that produced it, so thinking carries
across tool calls:

- Anthropic gets its signed thinking and redacted thinking blocks back
  unchanged, first in their assistant message. Budget thinking also
  sends the `interleaved-thinking-2025-05-14` beta header. A request
  that continues a tool loop whose assistant turn has no thinking
  signed by this model leaves budget thinking out, since the API
  would refuse it.
- Gemini gets each thought signature back on its function call.
- The Responses API returns encrypted reasoning, which goes back as the
  `encrypted_content` of its `reasoning` item.
- OpenAI-compatible models get the current turn's reasoning in their
  catalog or config `interleaved` field, else in the field it streamed
  in. Earlier turns leave it out.

Anthropic-compatible gateways serving non-Claude models get thinking
another model produced back as an unsigned native block, which those
backends need on a tool-call turn. Claude models reject unsigned
blocks, so their unsigned thinking is dropped. Gemini cannot verify
thinking another model produced, so it is left out.

Thinking never goes back as text in the message content: a model
shown its own reasoning that way starts writing it into its replies.
Custom providers of `kind = "anthropic"` or `"gemini"` follow the
same rules.

## incomplete responses

In native sessions, a provider turn must contain non-whitespace text,
an image or audio clip, or a completed structured tool call. A response
containing only thinking, whitespace, or no content is not treated as a
completed run. kage never
reconstructs executable tool calls from text in the thinking channel.

If such a response reports a normal end or tool use, kage retries through
`loop.max_provider_retries`, which defaults to four retries. Rejected
attempts do not enter conversation history. If retries are disabled or
exhausted, the run fails visibly. An unusable response stopped by an output
limit, a stop sequence, or an unknown reason fails without an identical
request retry. Visible refusal text and media-only responses remain valid.

Reported usage from rejected attempts still counts toward token totals,
known model costs, and agent limits. Reopening the session retains those
token totals without treating discarded output as active context.

Some providers legitimately return an empty final response after tool
results. The same strict completion policy applies, so those responses
can exhaust retries even when an earlier turn already contained an answer.

## base urls

`base_url` replaces the default endpoint root, and kage appends the
protocol-specific path. What "root" means depends on `kind`:

| kind       | request path                                          | base_url must include |
| ---------- | ----------------------------------------------------- | --------------------- |
| `openai`   | `<base>/chat/completions`                             | the `/v1` segment, e.g. `http://localhost:8080/v1` |
| `anthropic`| `<base>/v1/messages`                                  | the host root, e.g. `https://relay.internal` |
| `gemini`   | `<base>/v1beta/models/<model>:streamGenerateContent`  | the host root, e.g. `https://generativelanguage.googleapis.com` |

The built-in `openai` provider follows the `openai` rule with
`<base>/responses`. API keys travel in request headers (`x-api-key`,
`Authorization`, `x-goog-api-key`), never in the URL.

## dumping requests

To see exactly what kage sends a provider, point `KAGE_HTTP_DUMP` at a
directory:

```sh
KAGE_HTTP_DUMP=~/kage-dump kage
```

Every connection a provider request opens writes one `.log` file
there. Each file starts with the TLS handshake decoded: the cipher
suites, extensions, groups, key shares, signature algorithms and ALPN
kage offered, its JA3 string, and the version and cipher suite the
server chose, each with its raw hex. The rest of the file is every byte
of the HTTP exchange as it travels inside TLS, request and response,
in chunks marked `>>` for sent and `<<` for received with their size
and the time since the connection opened. Bodies are written as sent,
so a body kage compresses with zstd stays compressed.

The dump holds your API keys and tokens in plain text, and through a
proxy also the proxy's user name and password, so share it with care. On Unix the files are readable by you alone. A client that sets
`KAGE_HTTP_DUMP` runs a private engine instead of the shared host,
because the host could not see the variable.

## listing providers

`kage providers` lists every provider id this kage knows, built-in or
from the catalog, with the wire protocol it speaks and the tables that
may name it. The builtins come first, then the catalog, shortened
here:

```
PROVIDER               API               OVERRIDE  CUSTOM
acp                    acp               no        no
anthropic              anthropic         yes       no
google                 gemini            yes       no
openai                 openai-responses  yes       no
zai                    openai            yes       yes
zai-coding-plan        openai            yes       yes
...
```

`OVERRIDE` says whether `providers.overrides.<id>` may target the id, and
`CUSTOM` whether `providers.custom.<id>` may take it. An id that is
not listed takes only a custom table. Custom providers from your config
are not listed, since the command reports what this kage ships.

`kage providers --json` prints the same list as one object for
scripts, such as a tool that writes kage's config for it. Here it is
cut to its first entry:

```json
{"providers":[{"id":"acp","api":"acp","override":false,"custom":false}]}
```

Each entry carries `id`, `api`, `override` and `custom`. `api` is
`openai`, `anthropic` or `gemini` as a custom provider's `kind` names
them, `openai-responses` for the Responses API, or `acp`.

## validation

A `providers` section that kage would silently ignore is refused at
startup with exit status 1:

- A custom id must be non-empty lowercase letters, digits, or dashes.
- A custom id must not be a built-in id (`acp`, `anthropic`,
  `google`, `openai`). Override those providers
  with `providers.overrides.<id>` instead, and do the same for a catalog
  provider rather than reusing its id.
- A custom provider must declare at least one model.
- A `providers.overrides.<id>` override must name a provider that can be
  overridden (any built-in HTTP provider or catalog entry, not `acp`).

As with all config, environment variables override file values with
`KAGE_` plus `__` for nesting:
`KAGE_PROVIDERS__CUSTOM__MYLAMA__BASE_URL=http://10.0.0.2:8080/v1`
retargets `providers.custom.mylama`. Env var names cannot contain
dashes, so this form only reaches ids without one (`MYLAMA` maps to
`mylama`, never to `llama-local`). An env var whose nested name does
not match a declared id fails the whole config load, and kage stops
with the error.
