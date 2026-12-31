# themes

kage ships five palettes, kage shadow, kage dawn, kimi dark, kimi
light and terminal, and loads any additional ones you drop into
`~/.config/kage/themes/`.

| Name | Palette |
|---|---|
| `default` | follows the terminal: `theme_dark` on a dark background, `theme_light` on a light one |
| `kage-shadow` | dark: ink surfaces with a violet undertone and one warm orange accent |
| `kage-dawn` | light: the same roles on a violet-tinted paper |
| `kimi-dark` | dark: Kimi Code's palette on neutral grey surfaces with a blue accent |
| `kimi-light` | light: Kimi Code's palette on white |
| `terminal` | the colors your terminal is set to: its text and background, and its 16 ANSI colors |

`default` asks the terminal for its background color once at startup
(the OSC 11 query). When the terminal does not answer, kage reads
`COLORFGBG`, and failing that assumes a dark background. Set any other
name to pin a palette.

The kage palettes match the [kage-theme](https://github.com/QaidVoid/kage-theme)
Neovim colorscheme and its terminal configs. The kimi palettes take
their text and accent colors from Kimi Code's terminal UI and their
surfaces from its desktop app.

`terminal` is for the terminal UI only. A desktop or web client that
finds it in the default pair shows the kage palette instead.

## the default pair

`theme_dark` and `theme_light` choose what `default` shows. They take
any bundled or user theme name and fall back to `kage-shadow` and
`kage-dawn` when unset. The desktop and web client use the same pair
for their System choice.

```stav
ui = {
    theme = "default"
    theme_dark = "kimi-dark"
    theme_light = "kimi-light"
}
```

The `/settings` dialog cycles through both. A change applies at once
while `default` is the active theme. When the named theme is unknown or
fails to load at startup, kage reports the error inline and `default`
shows the kage palette instead. `/settings` rejects such a name.

## choosing a theme

`/theme` lists the bundled and user themes. The theme you move to is
shown at once on the whole screen. `enter` keeps it and saves it as
your default, and `esc` brings the old one back.

```text
/theme                  open the list
/theme set kage-dawn    switch for this session only
/theme current          show the active theme
```

You can also set the default in `kage.config.stav`

```stav
ui.theme = "my-theme"
```

The list and the `/settings` dialog save theirs beside it, in
`kage.managed.stav`, which wins over `kage.config.stav`.
The configured theme is resolved at startup. An unknown name leaves
the default palette in place and reports the error inline rather than
failing silently.

## writing a custom theme

A user theme is a checked document at
`~/.config/kage/themes/<name>.theme.stav` (honoring
`XDG_CONFIG_HOME`). The file name without the `.theme.stav` suffix is
the theme name, and the name can contain dots. The document is a set
of `key = value` fields checked against the theme schema. Five fields
are accepted, and an unknown field is an error:

```stav
base = "kage-dawn"
transparent = false

colors = { bg = "#11131a", assistant_fg = "#e5e5e5", focus_color = "#f4a72b", match_color = "#fbbf24" }

groups = {
  KageToolError = { fg = "#ff6b6b", bg = "#2a1618" }
  KageMarkdownLink = { link = "KageWarning" }
  MyAccent = { fg = "#f4a72b", bold = true }
}

gui = {}
```

`base` names the bundled palette to start from and defaults to
`default` (kage-shadow or kage-dawn, following the terminal), so you
only list what you want to change. `transparent` defaults to false
(fully opaque). See "transparency" below.

Every key of `colors` is a role name (full list below). A typo in a
role name or an unparseable color aborts the load with a message
naming the offender. The theme is not partially applied: a document
that fails its check keeps the palette that was running, and the
terminal reports the reason.

### checking a theme

```sh
kage theme check my-theme
```

This checks that a theme loads and names the text that is hard to read
on its background. It takes a theme name or the path of a
`.theme.stav` file, and exits 1 when there is something to fix:

```text
hard to read:
  muted_fg on bg: contrast 1.9, needs 4.5
```

Text needs a contrast ratio of 4.5, the level AA of the
[WCAG](https://www.w3.org/TR/WCAG22/#contrast-minimum). Thinking, the
placeholder, the search match and the marks and borders that carry a
meaning need 3. Quiet lines are not checked. Neither are the 16 ANSI
colors and `reset`, since only your terminal knows how those look. A
theme on the `default` base is checked on a dark and on a light
background.

### color syntax

`colors` values use ratatui's grammar:

- 24-bit hex: `#rrggbb` (e.g. `#1f2430`)
- a named color: `black`, `red`, `green`, `yellow`, `blue`,
  `magenta`, `cyan`, `gray`, `darkgray`, `lightred`, `lightgreen`,
  `lightyellow`, `lightblue`, `lightmagenta`, `lightcyan`, `white`
- a 256-color index as a string: `"244"`
- `reset`, the terminal's default color

`groups` colors take the same forms except `reset`. Leave the field
out to get the terminal default.

kage reads `COLORTERM` and `TERM` once at startup. When the terminal
does not advertise truecolor (`COLORTERM=truecolor` or `24bit`, or a
`TERM` ending in `-direct`), every color is mapped to the nearest
entry of the 256-color palette when `TERM` names `256color`, else to
the nearest of the 16 ANSI colors.

### color roles

`colors` accepts these keys. Anything you omit keeps the value from
`base`. Each role is one color of a highlight group, shown in the
second column.

| Role | Group | Colors |
| --- | --- | --- |
| `bg` | `KageNormal` bg | the whole-frame canvas behind every block |
| `assistant_fg` | `KageNormal` fg | assistant text |
| `user_bg` | `KageUserBubble` bg | fill of a prompt in the conversation |
| `user_rule` | `KageUserRule` fg | left rule of a prompt, and the light on the line beside a running turn |
| `assistant_rule` | `KageAssistantRule` fg | the line beside a running turn |
| `thinking_fg` | `KageThinking` fg | thinking text |
| `custom_fg` | `KageCustom` fg | custom block text |
| `tool_bg` | `KageTool` bg | fill of the input box |
| `tool_result_fg` | `KageTool` fg | tool result text |
| `tool_error_bg` | `KageToolError` bg | not painted by the built-in screens |
| `tool_error_fg` | `KageToolError` fg | failed tool result text |
| `tool_pending_bg` | `KageToolPending` bg | not painted by the built-in screens |
| `tool_rule` | `KageToolRule` fg | commands in tool output |
| `tool_error_rule` | `KageToolErrorRule` fg | mark of a failed tool call, and removed lines |
| `tool_pending_rule` | `KageToolPendingRule` fg | mark of a queued or running tool call |
| `muted_fg` | `KageMuted` fg | secondary hints and metadata |
| `match_color` | `KageMatch` bg | search match |
| `selection_color` | `KageSelection` bg | visual selection |
| `selection_fg` | `KageSelection` fg | selected text |
| `focus_color` | `KageFocus` bg | focused block accent |
| `status_bg` | `KageStatus` bg | header row fill |
| `status_dim_fg` | `KageStatus` fg | header row text |
| `modeline_bg` | `KageModeline` bg | command line error fill |
| `modeline_fg` | `KageModeline` fg | not painted by the built-in chrome |
| `input_border_normal` | `KageInputBorderNormal` fg | input rules, normal mode |
| `input_border_insert` | `KageInputBorderInsert` fg | input rules and the emphasized text on them, insert mode and modeless |
| `input_border_visual` | `KageInputBorderVisual` fg | input rules and the emphasized text on them, visual mode |
| `input_pill_normal_bg`, `input_pill_normal_fg` | `KageInputPillNormal` | emphasized text on the input rule, normal mode (fg only) |
| `input_pill_insert_bg`, `input_pill_insert_fg` | `KageInputPillInsert` | the mark for new output below |
| `input_pill_visual_bg`, `input_pill_visual_fg` | `KageInputPillVisual` | not painted by the built-in screens |
| `input_glyph_fg` | `KageInputGlyph` fg | prompt glyph |
| `input_placeholder_fg` | `KageInputPlaceholder` fg | placeholder text |
| `input_hint_fg` | `KageInputHint` fg | footer hint and start card change hints |
| `overlay_fg` | `KageOverlay` fg | picker and dialog text |
| `overlay_border` | `KageOverlayBorder` fg | borders in rich output, and a dialog or menu that is not joined to the input box, which otherwise takes the color of the box |
| `overlay_selected_bg`, `overlay_selected_fg` | `KageOverlaySelected` | selected picker row |
| `warning_fg` | `KageWarning` fg | warnings |
| `success_fg` | `KageSuccess` fg | success marks |
| `md_h1_fg` | `KageMarkdownH1` fg | markdown level 1 headings |
| `md_h2_fg` | `KageMarkdownH2` fg | markdown level 2 headings |
| `md_link_fg` | `KageMarkdownLink` fg | markdown links |
| `md_code_fg` | `KageMarkdownCode` fg | markdown inline code |

### groups

`groups` sets whole highlight groups. It is applied after `colors`,
and each entry replaces its group, so list both colors of a group that
has two. An entry takes `fg`, `bg`, `bold`, `italic`, `underline`,
`dim`, `reverse` and `link`. A `link` follows another group and wins
over the other fields. A `link` to a group that does not exist is an
error, and a link cycle gives an empty style.

Fifteen groups are not theme roles. Every theme links them to
another group, and `groups` can replace them like any other:

| Group | Default link | Colors |
| --- | --- | --- |
| `KageWorking` | `KageMuted` | what the run is doing, on the input box |
| `KagePlan` | `KageInputBorderInsert` | the word `Plan` on the input box while [plan mode](/guide/plan-mode) is on |
| `KageInputCommand` | `KageInputGlyph` | a command that opens the draft, such as `/model` |
| `KageApproval` | `KageWarning` | approval panel frame, title and option keys, and the mark of a tool call waiting for approval |
| `KageDiffAdd` | `KageSuccess` | `+` lines of a diff |
| `KageDiffDelete` | `KageToolErrorRule` | `-` lines of a diff |
| `KageDiffAddWord` | `KageDiffAdd` | the changed words of a `+` line |
| `KageDiffDeleteWord` | `KageDiffDelete` | the changed words of a `-` line |
| `KageCodeComment` | `KageThinking` | comments in code |
| `KageCodeString` | `KageSuccess` | strings in code |
| `KageCodeNumber` | `KageMarkdownH2` | numbers in code |
| `KageCodeKeyword` | `KageToolErrorRule` | keywords in code |
| `KageCodeFunction` | `KageMarkdownLink` | function names in code |
| `KageCodeType` | `KageMarkdownH2` | type names in code |
| `KageCodeParameter` | `KageWarning` | parameters in code |

```stav
groups = {
  KageApproval = { fg = "#e0af68", bold = true }
  KageDiffAdd = { fg = "#9ece6a" }
}
```

A changed line gets a background mixed from its `fg` and the theme's
`bg`, and its changed words a stronger one. Set `bg` on a group to pick
the background yourself. When either color is not a `#rrggbb` color,
the whole line takes the group's `fg` instead, and changed words are
bold and underlined.

A `Kage*` name must be one of the groups in the two tables above, and
a typo is an error. Any other name defines a group of your own, which
other groups can follow with `link`. The built-in renderer reads the
colors of a theme role's group and ignores its attributes. Attributes
such as `bold` show only where kage uses a group by name, such as
`KagePlan` for the `plan` chip.

## the gui section

`gui` holds palette tokens for the desktop and web client, which
draws its own palette. The terminal ignores the field, so one file
themes both.

```stav
base = "kimi-dark"

colors = { focus_color = "#fe8019" }

gui = { accent = "#fe8019", accent_soft = "#fe80191f", bg = "#1d2021", surface = "#282828" }
```

The client asks the engine for the themes, so it lists the ones on
the machine kage runs on, a remote engine's included. A theme shows
in Settings as a card beside the bundled ones. Settings rereads the
folder each time it opens, so a new or edited file needs no restart.

The client draws a user theme as its `base` with the `gui` tokens
over it, and takes light or dark from the base. A theme without a
`base`, or with `default`, starts from `kage-shadow` on a dark
desktop and `kage-dawn` on a light one. A color is `#rrggbb`, or
`#rrggbbaa` for one with alpha. An unknown token or an unparseable
color is skipped, and the base's value stays.

The System choice draws `theme_dark` on a dark desktop and
`theme_light` on a light one (see [the default pair](#the-default-pair)).
Settings sets both from its Appearance page.

| Token | Role |
|---|---|
| `bg` | App background |
| `sidebar` | Sidebar and workbench background |
| `surface` | Cards, panels and inputs |
| `raised` | Raised elements above `surface` |
| `sunken` | Pressed-in areas |
| `deep` | The deepest level, used behind on-color glyphs |
| `well` | Wells that read as inset surfaces |
| `fill` | Barely-there fill for chips and pills |
| `fill_hover` | `fill` one step up, for hover |
| `ink` | Primary text |
| `ink_strong` | Emphasized text |
| `muted` | Secondary text |
| `faint` | Tertiary text |
| `ghost` | Quaternary text and the faintest marks |
| `line` | Hairline borders |
| `subtle` | The faintest fills, below `line` |
| `line_strong` | Stronger borders, hovered states |
| `hover` | Row and control hover fill |
| `selected` | Selected row fill |
| `selected_hover` | Selected row fill on hover |
| `accent` | The warm lantern accent |
| `accent_hover` | Accent hover step |
| `accent_soft` | Accent tint background |
| `accent_bd` | Accent border |
| `ok` | Success green |
| `ok_soft` | Success tint background |
| `ok_bd` | Success border |
| `ok_ink` | Text on a solid success fill |
| `warn` | Warning yellow |
| `warn_soft` | Warning tint background |
| `warn_bd` | Warning border |
| `danger` | Danger red |
| `danger_soft` | Danger tint background |
| `danger_bd` | Danger border |
| `done` | Swarm violet |
| `done_soft` | Violet tint background |
| `done_bd` | Violet border |
| `info` | Informational blue |
| `composer_bg` | The composer's background |
| `composer_line` | The composer's idle border |
| `composer_focus_line` | The composer's focused border |
| `send_bg` | The send button background |
| `send_bg_hover` | The send button hover background |
| `send_icon` | The glyph on the send button |
| `send_bg_off` | The send button when disabled |
| `send_icon_off` | The glyph on the disabled send button |
| `stop_glyph` | The stop glyph, a softened danger red |
| `diff_add` | Diff added lines |
| `diff_add_bg` | Diff added line background |
| `diff_del` | Diff deleted lines |
| `diff_del_bg` | Diff deleted line background |
| `bubble` | The user bubble fill |
| `selection` | Text selection fill |
| `menu` | Menus and popovers, slightly translucent |
| `code_inline` | Inline code fill |

## transparency

A terminal grid has no per-cell alpha, so kage cannot dim individual
regions. The only meaningful knob is whole-UI:

- `transparent = false` (default): kage paints an opaque base canvas
  over the entire frame, so nothing of the terminal shows through and
  there is no patchwork between blocks.
- `transparent = true`: kage skips that base, so a blurred or
  transparent terminal (or your wallpaper) shows through the whole
  UI. Modal overlays and popups still get an opaque backing so they
  stay legible over arbitrary terminal content.

There is no per-region opacity. "Make just the conversation
see-through" is not expressible in a terminal.
