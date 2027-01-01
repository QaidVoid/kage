# kura

**kura** (蔵, storehouse) is kage's plugin registry. It holds reviewed
[packages](/plugins/#files), and `kage plugin`
installs them by name.
The packages live in
[QaidVoid/kage-kura](https://github.com/QaidVoid/kage-kura), which is
also where you add your own.

The commands on this page manage the plugins directory and your config.
An installed package runs in the next session you open, once you granted
the capabilities it asks for.

## finding a package

```sh
kage plugin search web          # name, description and tags
kage plugin info web            # releases, capabilities, links
```

Both read the registry's index, cached for an hour in
`~/.cache/kage/kura/`. `--refresh` fetches it again. When the registry
cannot be reached, a cached index stands in and kage says so.

Each registry URL has its own cache file. A refresh saves the index and
its validator together. If a previous version of kage cached them in
separate files, kage keeps the old index available offline and requests
a fresh copy on the next connection.

## installing

```sh
kage plugin install web         # the newest release this kage can load
kage plugin install web@0.2.0   # one release
```

An install:

1. picks the newest release that is not yanked and whose `api` this
   kage provides;
2. downloads every file the index lists for it, and checks each
   file's size and sha256 against the index;
3. checks that the package names itself and its version the way the
   index does;
4. writes it to a hidden staging directory and renames it into place,
   so the plugins directory never holds half a package;
5. records it in `kura.lock.stav` beside your plugins.

Anything that does not match the index stops the install before a file
is written.

An install never replaces what you own unless you pass `--force`: a
package you put there yourself, or an installed package you edited. A
package that is a symlink, such as a checkout you are developing, is
never replaced.

Installation requires filesystem support for moving a package without
overwriting a new occupant. If a move fails, check the reported backup
paths before retrying.

## capabilities

Packages declare the capabilities they ask for in `kage.plugin.stav`,
and an install lists the ones not granted yet:

```text
installed web 0.2.0
web asks for:
  session_write read the session's entries, fork, rewind and inject messages
Grant them? [y/N]
```

Yes writes them to `plugins.capabilities`. `--grant` grants without
asking, and without a terminal nothing is granted. A package can never
hold more than it declares, whatever the config grants.

```sh
kage plugin grant web                 # everything web declares
kage plugin grant web session_write   # just this one
kage plugin revoke web                # take everything back
```

## keeping packages current

```sh
kage plugin list                # what is installed, and what has an update
kage plugin update              # every package installed from kura
kage plugin update web          # just web
```

`list` shows each package's version and source, such as `kura` or
`local`, and flags one that is disabled, has an update, was yanked,
was edited since it was installed, or came from a different registry
than the one configured now. If your release is yanked, `update` says
why and how to move off it.

Close editors before updating. Unless you pass `--force` to discard
local edits, kage checks the package before and after download and
again after moving it aside. An incomplete scan or a detected edit
stops replacement. If the old package cannot be restored, the error
gives its recovery location.

After publication, a non-forced update checks the old files one last
time before deleting them. If it detects late edits, it keeps the new
installation and reports where to recover the edits. Writes after a
file's final check can still be lost.

Before installing an update, kage checks the package record it read
before fetching the index. If the record changed or disappeared, kage
skips that package and reports a conflict, even with `--force`. Check
`kage plugin list` before retrying. Changes to other packages do not
block the update.

## turning plugins off

```sh
kage plugin disable web         # keep it, but do not load it
kage plugin enable web
kage plugin remove web          # delete it with everything you granted it
```

`remove` asks before it deletes the folder, and `--yes` deletes it without
asking. A linked package loses only its link.

`disable` and `enable` edit `plugins.disabled` in your config. They
work for any package, installed from kura or not.

## kura.lock.stav

`kura.lock.stav` in the plugins directory records each package installed
from a registry: its version, the registry, the commit its files came
from, and the sha256 of every file. It is how kage tells kura's
packages from your own, and an untouched package from an edited one.
Keep it with your plugins if you sync them between machines. Edit it
with `kage plugin`, not by hand.

## checking your own package

```sh
kage plugin check my-package    # a directory, the current one unless given
```

`check` accepts what an install accepts, and lists the files a release
holds: every Stav and Markdown file, except hidden ones and those in
`tests/`. Nothing of the package runs. `--json` prints the version,
capabilities and file hashes the way a registry index does.

## another registry

`plugins.registry` in your user config points `kage plugin` at
another index, for a mirror or a private registry built with kura's
tooling:

```stav
plugins.registry = "https://plugins.example.org/"
```

A project's `.kage/kage.config.stav` cannot set it.
