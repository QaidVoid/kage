<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/public/kage-mark-shadow.svg">
    <img src="docs/public/kage-mark-dawn.svg" alt="" width="120">
  </picture>
</p>

# kage

A coding agent for your terminal, your editor and your browser.
Written in Rust, configured in one typed [Stav](https://github.com/QaidVoid/stav) file, and small enough to
read.

## What it does

- **A terminal UI built for long sessions.** Verb-first tool rows,
  grouped reads, live output from running commands, collapsible
  thinking, inline approvals, search, mouse selection, and a transcript
  printed when you quit. Modeless by default, with a vim mode if you
  want one. Compact outlined notifications appear one at a time, with
  configurable placement, a compact unread-alert badge in the footer, and
  full details in `/notifications`.
- **Agents.** The model can hand work to child agents that run in
  parallel, or many at once with one `swarm` call. Each one shows up
  as a live card, a pinned row above the prompt, and a full view you
  can open, steer or stop.
- **Configured in one file.** `~/.config/kage/kage.config.stav` sets the
  theme, key bindings, models, tools, agent limits and permissions, and
  `/settings` changes the common options without editing your file.
- **Extended in a typed language.** [Plugins](docs/plugins/index.md) are
  checked [Stav](https://github.com/QaidVoid/stav) packages that add
  commands, keys and hooks. They return effects, and kage performs only
  what you granted.
- **Many providers, one model picker.** Anthropic, OpenAI, Gemini,
  DeepSeek, Z.ai, OpenRouter and other OpenAI-compatible APIs, plus
  your own endpoints in `kage.config.stav`. A bundled model catalog knows
  each model's context window, inputs and thinking levels, and kage
  keeps it current on its own (`models.auto_refresh`).
- **MCP.** Tools, resources (`@server:uri` mentions), prompts as
  `/server:prompt` commands, and OAuth login for remote servers.
- **Editors over ACP.** `kage rpc` speaks the Agent Client Protocol,
  so Zed, Neovim and other ACP clients can drive it, with sessions,
  approvals and agents intact.
- **Desktop and browser.** `kage serve` hosts sessions for the desktop
  app and its browser build.
- **Web search.** A `web_search` tool on DuckDuckGo with no key, or on
  your SearXNG instance or the Brave Search API.
- **Sessions you can come back to.** Every conversation is saved.
  Resume, clone or fork it, and compact it when it grows.
- **Permissions when you want them.** Tools run freely by default.
  Add rules, switch to ask mode, or approve per call, per session or
  for good.
- **Scriptable.** `kage -p` runs one prompt and prints the answer, or
  a JSON event stream with `--json`.

## Install

Download `kage` for Linux, macOS or Windows from the
[releases](https://github.com/QaidVoid/kage/releases); every release
also carries the desktop app, with `kage` inside, and the browser
client `kage serve --fetch-web` installs. Or install from crates.io,
with Rust 1.89 or newer and a C compiler:

```sh
cargo install kage-cli --locked
```

Or build from source:

```sh
git clone https://github.com/QaidVoid/kage
cd kage
cargo build --release
ln -s "$PWD/target/release/kage" ~/.local/bin/kage
```

The releases also carry `kage-desktop`, a desktop client for Linux,
macOS and Windows. See the [install guide](docs/guide/install.md).

## Quick start

```sh
kage init                        # starter config, optional API key
kage                             # interactive TUI
kage -p "summarize this repo"    # one prompt, printed answer
kage resume --last               # pick up where you left off
kage doctor                      # check the setup
```

Keys come from environment variables such as `ANTHROPIC_API_KEY`, or
from `kage auth login`. Inside the TUI, `/` opens the command palette,
`ctrl+p` switches models and `?` lists every key.

A taste of `kage.config.stav`:

```stav
ui.theme = "kage-dawn"

keybindings.bindings = { "<F2>" = "action:OpenModelPicker" }

permissions.tools.shell.deny = ["rm -rf *"]
```

## Docs

The guide lives in `docs/`: install, keybindings, commands, providers,
configuration, agents, MCP, permissions, themes, plugins and editor setup.
Preview it with `cd docs && bun run dev`.

## Build and test

```sh
cargo build
cargo test --workspace
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo xtask check-ascii
```

## Credit

kage learned from [pi](https://github.com/earendil-works/pi) and
[Kimi Code](https://github.com/MoonshotAI/kimi-code).

## License

MIT. See `LICENSE`.
