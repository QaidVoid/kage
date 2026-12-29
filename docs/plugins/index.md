# plugins

kage's plugins are moving to packages written in Stav, a typed
language that kage checks before it runs. Lua plugins no longer load.
That includes scripts in the plugins directory, packages with an
`init.lua` entry, and your own `~/.config/kage/init.lua` and
`~/.config/kage/lua/` modules.

kage does not load Stav packages into a session yet, so installing one
does not change how kage behaves. `config.toml` covers your own setup:
options, [key bindings](/guide/keybindings#remapping-keys),
[tools](/guide/config#built-in-tools), [MCP servers](/guide/mcp) and
[ACP agents](/editors/acp-client). [Themes](/guide/themes),
[agents](/guide/agents), and [skills and
templates](/guide/config#skills-and-templates) are files of their own.

## what a package contains

A package is a directory in the plugins directory, which is
`~/.config/kage/plugins/` unless `[plugins] dir` names another. The
directory has the same name as the package and holds three files:

| File | Contents |
| --- | --- |
| `stav.pkg.stav` | the package's `name` and `version` |
| `kage.plugin.stav` | `descriptor_version`, `api`, the `capabilities` the package asks for, and what it declares, such as commands and hooks |
| `init.stav` | the handlers behind those declarations |

[kura](/plugins/kura) is the registry `kage plugin` installs packages
from.
