# Dormant Stav v1 compiler references

These three files are development references for the pinned Stav compiler.
They are not an installable extension and are not read by Kage startup,
the registry, or a session. Neither loading nor dispatch is enabled.

- `descriptor-v1.stav` describes the static `kage.plugin.stav` metadata
  shape. A capability in that shape is a request, not permission. The
  package name and version are not part of it. They come from
  `stav.pkg.stav`, whose shape the Stav library defines.
- `extension-v1.stav` describes the static signature types for the fixed
  entry. It does not check package identity, import boundaries, direct
  handler addresses, full input domains, grants, or any runtime outcome.
- `components.stav` is a prelude, not a compiler profile. It gives the
  settings of every component built into kage a type and a default, under
  the component's id. It selects, replaces and configures nothing.

Run `cargo xtask gen-stav-reference` to regenerate `descriptor-v1.stav`
and `extension-v1.stav` from their host profiles. Check the committed
bytes without writing with `cargo xtask gen-stav-reference --check`.

Run `cargo xtask gen-component-prelude` to regenerate `components.stav`
from the component catalog in `kage-cli`. Check it with
`cargo xtask gen-component-prelude --check`. The tests of the catalog
compile the same text and compare every default with the host's own.

Do not edit the generated files. They are not a second schema source.

The existing `typed_input::api::tests` cover the compiler's good and bad
synthetic fixtures in memory. Those checks do not execute their functions
or prove that an actual host would register or dispatch them.
