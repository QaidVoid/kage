//! The kage palette from the egui shell, role by role.
//!
//! The egui client named every color it drew, and the smudge port used to
//! collapse them onto smudge's handful of roles, which flattened the look.
//! This table carries the whole palette for the four bundled themes, and
//! [`super::theme`] inserts each role as the token `kage_<role>`, so a view
//! asks for the same color egui asked for.
//!
//! The tables are generated from the egui `Palette` constructors: one line
//! per role, in source order, with the design's unmultiplied RGBA. The
//! design writes colors as `0xRRGGBBAA`, alpha last. Only `faint` is
//! stronger than the design has it, so that small text keeps a contrast of
//! 4.5 on every background.

use smudge::core::theme::ColorToken;
use smudge::prelude::Color;

/// One palette role: its token name and its unmultiplied RGBA.
pub type Role = (&'static str, [u8; 4]);

/// The role table of one theme, by its stored name.
#[must_use]
pub fn roles(theme: &str) -> &'static [Role] {
    match theme {
        "kage-dawn" => DAWN,
        "kimi-dark" => KIMI_DARK,
        "kimi-light" => KIMI_LIGHT,
        _ => SHADOW,
    }
}

/// One role's color, as smudge draws it. `role` is the bare name, such as
/// `sidebar`, without the `kage_` prefix the token carries.
#[must_use]
pub fn color(theme: &str, role: &str) -> Option<Color> {
    roles(theme)
        .iter()
        .find(|(name, _)| name.strip_prefix("kage_") == Some(role))
        .map(|(_, [r, g, b, a])| Color::rgba(*r, *g, *b, *a))
}

/// The shadow palette.
pub const SHADOW: &[Role] = &[
    ("kage_accent", [242, 166, 90, 255]),
    ("kage_accent_bd", [242, 166, 90, 87]),
    ("kage_accent_hover", [246, 182, 116, 255]),
    ("kage_accent_soft", [242, 166, 90, 31]),
    ("kage_bg", [15, 14, 19, 255]),
    ("kage_bubble", [34, 31, 42, 255]),
    ("kage_code_inline", [232, 226, 245, 20]),
    ("kage_composer_bg", [21, 19, 27, 255]),
    ("kage_composer_focus_line", [242, 166, 90, 107]),
    ("kage_composer_line", [232, 226, 245, 28]),
    ("kage_danger", [242, 114, 127, 255]),
    ("kage_danger_bd", [242, 114, 127, 77]),
    ("kage_danger_soft", [242, 114, 127, 28]),
    ("kage_deep", [9, 8, 12, 255]),
    ("kage_diff_add", [139, 212, 156, 255]),
    ("kage_diff_add_bg", [139, 212, 156, 31]),
    ("kage_diff_del", [242, 114, 127, 255]),
    ("kage_diff_del_bg", [242, 114, 127, 31]),
    ("kage_done", [169, 139, 250, 255]),
    ("kage_done_bd", [169, 139, 250, 87]),
    ("kage_done_soft", [169, 139, 250, 31]),
    ("kage_faint", [236, 232, 246, 127]),
    ("kage_fg", [232, 201, 106, 255]),
    ("kage_fill", [232, 226, 245, 13]),
    ("kage_fill_hover", [232, 226, 245, 22]),
    ("kage_ghost", [236, 232, 246, 64]),
    ("kage_hover", [232, 226, 245, 13]),
    ("kage_info", [154, 180, 255, 255]),
    ("kage_ink", [236, 232, 246, 219]),
    ("kage_ink_strong", [244, 241, 250, 255]),
    ("kage_line", [232, 226, 245, 28]),
    ("kage_line_strong", [232, 226, 245, 48]),
    ("kage_menu", [22, 20, 28, 255]),
    ("kage_muted", [236, 232, 246, 148]),
    ("kage_ok", [139, 212, 156, 255]),
    ("kage_ok_bd", [139, 212, 156, 77]),
    ("kage_ok_ink", [11, 26, 16, 255]),
    ("kage_ok_soft", [139, 212, 156, 28]),
    ("kage_raised", [34, 31, 42, 255]),
    ("kage_selected", [232, 226, 245, 22]),
    ("kage_selected_hover", [232, 226, 245, 31]),
    ("kage_selection", [242, 166, 90, 66]),
    ("kage_send_bg", [242, 166, 90, 255]),
    ("kage_send_bg_hover", [246, 182, 116, 255]),
    ("kage_send_bg_off", [232, 226, 245, 20]),
    ("kage_send_icon", [26, 18, 8, 255]),
    ("kage_send_icon_off", [232, 226, 245, 66]),
    ("kage_sidebar", [11, 10, 14, 255]),
    ("kage_stop_glyph", [242, 114, 127, 191]),
    ("kage_subtle", [232, 226, 245, 13]),
    ("kage_sunken", [11, 10, 14, 255]),
    ("kage_surface", [23, 21, 29, 255]),
    ("kage_warn", [232, 201, 106, 255]),
    ("kage_warn_bd", [232, 201, 106, 77]),
    ("kage_warn_soft", [232, 201, 106, 28]),
    ("kage_well", [23, 21, 29, 255]),
];

/// The dawn palette.
pub const DAWN: &[Role] = &[
    ("kage_accent", [168, 88, 15, 255]),
    ("kage_accent_bd", [168, 88, 15, 77]),
    ("kage_accent_hover", [146, 78, 17, 255]),
    ("kage_accent_soft", [168, 88, 15, 26]),
    ("kage_bg", [247, 245, 249, 255]),
    ("kage_bubble", [228, 223, 235, 255]),
    ("kage_code_inline", [26, 20, 46, 15]),
    ("kage_composer_bg", [255, 255, 255, 255]),
    ("kage_composer_focus_line", [168, 88, 15, 115]),
    ("kage_composer_line", [26, 20, 46, 31]),
    ("kage_danger", [191, 54, 73, 255]),
    ("kage_danger_bd", [191, 54, 73, 77]),
    ("kage_danger_soft", [191, 54, 73, 26]),
    ("kage_deep", [255, 255, 255, 255]),
    ("kage_diff_add", [43, 116, 67, 255]),
    ("kage_diff_add_bg", [43, 116, 67, 31]),
    ("kage_diff_del", [191, 54, 73, 255]),
    ("kage_diff_del_bg", [191, 54, 73, 31]),
    ("kage_done", [106, 71, 204, 255]),
    ("kage_done_bd", [106, 71, 204, 77]),
    ("kage_done_soft", [106, 71, 204, 26]),
    ("kage_faint", [26, 20, 46, 155]),
    ("kage_fg", [131, 100, 9, 255]),
    ("kage_fill", [26, 20, 46, 11]),
    ("kage_fill_hover", [26, 20, 46, 18]),
    ("kage_ghost", [26, 20, 46, 77]),
    ("kage_hover", [26, 20, 46, 11]),
    ("kage_info", [52, 86, 194, 255]),
    ("kage_ink", [26, 20, 46, 237]),
    ("kage_ink_strong", [21, 18, 28, 255]),
    ("kage_line", [26, 20, 46, 31]),
    ("kage_line_strong", [26, 20, 46, 51]),
    ("kage_menu", [255, 255, 255, 255]),
    ("kage_muted", [26, 20, 46, 184]),
    ("kage_ok", [43, 116, 67, 255]),
    ("kage_ok_bd", [43, 116, 67, 77]),
    ("kage_ok_ink", [11, 26, 16, 255]),
    ("kage_ok_soft", [43, 116, 67, 26]),
    ("kage_raised", [228, 223, 235, 255]),
    ("kage_selected", [26, 20, 46, 18]),
    ("kage_selected_hover", [26, 20, 46, 26]),
    ("kage_selection", [168, 88, 15, 51]),
    ("kage_send_bg", [168, 88, 15, 255]),
    ("kage_send_bg_hover", [146, 78, 17, 255]),
    ("kage_send_bg_off", [26, 20, 46, 20]),
    ("kage_send_icon", [255, 255, 255, 255]),
    ("kage_send_icon_off", [26, 20, 46, 77]),
    ("kage_sidebar", [238, 235, 242, 255]),
    ("kage_stop_glyph", [191, 54, 73, 191]),
    ("kage_subtle", [26, 20, 46, 13]),
    ("kage_sunken", [238, 235, 242, 255]),
    ("kage_surface", [239, 236, 243, 255]),
    ("kage_warn", [131, 100, 9, 255]),
    ("kage_warn_bd", [131, 100, 9, 77]),
    ("kage_warn_soft", [131, 100, 9, 26]),
    ("kage_well", [239, 236, 243, 255]),
];

/// The kimi dark palette.
pub const KIMI_DARK: &[Role] = &[
    ("kage_accent", [26, 136, 255, 255]),
    ("kage_accent_bd", [26, 136, 255, 71]),
    ("kage_accent_hover", [37, 142, 255, 255]),
    ("kage_accent_soft", [26, 136, 255, 26]),
    ("kage_bg", [18, 18, 18, 255]),
    ("kage_bubble", [41, 41, 41, 255]),
    ("kage_code_inline", [255, 255, 255, 26]),
    ("kage_composer_bg", [31, 31, 31, 255]),
    ("kage_composer_focus_line", [255, 255, 255, 64]),
    ("kage_composer_line", [255, 255, 255, 31]),
    ("kage_danger", [248, 81, 73, 255]),
    ("kage_danger_bd", [248, 81, 73, 71]),
    ("kage_danger_soft", [248, 81, 73, 36]),
    ("kage_deep", [13, 13, 13, 255]),
    ("kage_diff_add", [63, 185, 80, 255]),
    ("kage_diff_add_bg", [63, 185, 80, 36]),
    ("kage_diff_del", [248, 81, 73, 255]),
    ("kage_diff_del_bg", [248, 81, 73, 36]),
    ("kage_done", [163, 113, 247, 255]),
    ("kage_done_bd", [163, 113, 247, 71]),
    ("kage_done_soft", [163, 113, 247, 36]),
    ("kage_faint", [255, 255, 255, 122]),
    ("kage_fg", [255, 255, 255, 214]),
    ("kage_fill", [255, 255, 255, 13]),
    ("kage_fill_hover", [255, 255, 255, 26]),
    ("kage_ghost", [255, 255, 255, 66]),
    ("kage_hover", [255, 255, 255, 13]),
    ("kage_info", [26, 136, 255, 255]),
    ("kage_ink", [255, 255, 255, 214]),
    ("kage_ink_strong", [255, 255, 255, 255]),
    ("kage_line", [255, 255, 255, 31]),
    ("kage_line_strong", [255, 255, 255, 46]),
    ("kage_menu", [41, 41, 41, 255]),
    ("kage_muted", [255, 255, 255, 143]),
    ("kage_ok", [63, 185, 80, 255]),
    ("kage_ok_bd", [63, 185, 80, 71]),
    ("kage_ok_ink", [13, 13, 13, 255]),
    ("kage_ok_soft", [63, 185, 80, 36]),
    ("kage_raised", [41, 41, 41, 255]),
    ("kage_selected", [255, 255, 255, 26]),
    ("kage_selected_hover", [255, 255, 255, 36]),
    ("kage_selection", [26, 136, 255, 69]),
    ("kage_send_bg", [255, 255, 255, 214]),
    ("kage_send_bg_hover", [255, 255, 255, 216]),
    ("kage_send_bg_off", [255, 255, 255, 26]),
    ("kage_send_icon", [31, 31, 31, 255]),
    ("kage_send_icon_off", [255, 255, 255, 71]),
    ("kage_sidebar", [13, 13, 13, 255]),
    ("kage_stop_glyph", [248, 81, 73, 184]),
    ("kage_subtle", [255, 255, 255, 13]),
    ("kage_sunken", [18, 18, 18, 255]),
    ("kage_surface", [31, 31, 31, 255]),
    ("kage_warn", [210, 153, 34, 255]),
    ("kage_warn_bd", [210, 153, 34, 71]),
    ("kage_warn_soft", [210, 153, 34, 36]),
    ("kage_well", [31, 31, 31, 255]),
];

/// The kimi light palette.
pub const KIMI_LIGHT: &[Role] = &[
    ("kage_accent", [23, 131, 255, 255]),
    ("kage_accent_bd", [23, 131, 255, 64]),
    ("kage_accent_hover", [22, 127, 247, 255]),
    ("kage_accent_soft", [232, 243, 255, 255]),
    ("kage_bg", [255, 255, 255, 255]),
    ("kage_bubble", [245, 245, 245, 255]),
    ("kage_code_inline", [0, 0, 0, 8]),
    ("kage_composer_bg", [255, 255, 255, 255]),
    ("kage_composer_focus_line", [0, 0, 0, 64]),
    ("kage_composer_line", [0, 0, 0, 33]),
    ("kage_danger", [192, 57, 43, 255]),
    ("kage_danger_bd", [240, 204, 204, 255]),
    ("kage_danger_soft", [251, 234, 234, 255]),
    ("kage_deep", [255, 255, 255, 255]),
    ("kage_diff_add", [22, 196, 86, 255]),
    ("kage_diff_add_bg", [22, 196, 86, 26]),
    ("kage_diff_del", [255, 71, 86, 255]),
    ("kage_diff_del_bg", [255, 77, 77, 26]),
    ("kage_done", [130, 80, 223, 255]),
    ("kage_done_bd", [224, 204, 255, 255]),
    ("kage_done_soft", [243, 232, 255, 255]),
    ("kage_faint", [0, 0, 0, 138]),
    ("kage_fg", [0, 0, 0, 230]),
    ("kage_fill", [0, 0, 0, 8]),
    ("kage_fill_hover", [0, 0, 0, 13]),
    ("kage_ghost", [0, 0, 0, 77]),
    ("kage_hover", [0, 0, 0, 8]),
    ("kage_info", [23, 131, 255, 255]),
    ("kage_ink", [0, 0, 0, 230]),
    ("kage_ink_strong", [0, 0, 0, 255]),
    ("kage_line", [0, 0, 0, 33]),
    ("kage_line_strong", [0, 0, 0, 38]),
    ("kage_menu", [255, 255, 255, 255]),
    ("kage_muted", [0, 0, 0, 153]),
    ("kage_ok", [14, 122, 56, 255]),
    ("kage_ok_bd", [191, 227, 204, 255]),
    ("kage_ok_ink", [255, 255, 255, 255]),
    ("kage_ok_soft", [231, 246, 238, 255]),
    ("kage_raised", [255, 255, 255, 255]),
    ("kage_selected", [0, 0, 0, 13]),
    ("kage_selected_hover", [0, 0, 0, 20]),
    ("kage_selection", [23, 131, 255, 88]),
    ("kage_send_bg", [0, 0, 0, 230]),
    ("kage_send_bg_hover", [37, 37, 37, 255]),
    ("kage_send_bg_off", [0, 0, 0, 13]),
    ("kage_send_icon", [255, 255, 255, 255]),
    ("kage_send_icon_off", [0, 0, 0, 69]),
    ("kage_sidebar", [249, 251, 252, 255]),
    ("kage_stop_glyph", [192, 57, 43, 255]),
    ("kage_subtle", [0, 0, 0, 13]),
    ("kage_sunken", [245, 245, 245, 255]),
    ("kage_surface", [245, 245, 245, 255]),
    ("kage_warn", [169, 97, 10, 255]),
    ("kage_warn_bd", [240, 217, 184, 255]),
    ("kage_warn_soft", [251, 241, 224, 255]),
    ("kage_well", [245, 245, 245, 255]),
];

/// The `accent` role.
pub const KAGE_ACCENT: ColorToken = ColorToken("kage_accent");
/// The `accent_bd` role.
pub const KAGE_ACCENT_BD: ColorToken = ColorToken("kage_accent_bd");
/// The `accent_hover` role.
pub const KAGE_ACCENT_HOVER: ColorToken = ColorToken("kage_accent_hover");
/// The `accent_soft` role.
pub const KAGE_ACCENT_SOFT: ColorToken = ColorToken("kage_accent_soft");
/// The `bg` role.
pub const KAGE_BG: ColorToken = ColorToken("kage_bg");
/// The `bubble` role.
pub const KAGE_BUBBLE: ColorToken = ColorToken("kage_bubble");
/// The `code_inline` role.
pub const KAGE_CODE_INLINE: ColorToken = ColorToken("kage_code_inline");
/// The `composer_bg` role.
pub const KAGE_COMPOSER_BG: ColorToken = ColorToken("kage_composer_bg");
/// The `composer_focus_line` role.
pub const KAGE_COMPOSER_FOCUS_LINE: ColorToken = ColorToken("kage_composer_focus_line");
/// The `composer_line` role.
pub const KAGE_COMPOSER_LINE: ColorToken = ColorToken("kage_composer_line");
/// The `danger` role.
pub const KAGE_DANGER: ColorToken = ColorToken("kage_danger");
/// The `danger_bd` role.
pub const KAGE_DANGER_BD: ColorToken = ColorToken("kage_danger_bd");
/// The `danger_soft` role.
pub const KAGE_DANGER_SOFT: ColorToken = ColorToken("kage_danger_soft");
/// The `deep` role.
pub const KAGE_DEEP: ColorToken = ColorToken("kage_deep");
/// The `diff_add` role.
pub const KAGE_DIFF_ADD: ColorToken = ColorToken("kage_diff_add");
/// The `diff_add_bg` role.
pub const KAGE_DIFF_ADD_BG: ColorToken = ColorToken("kage_diff_add_bg");
/// The `diff_del` role.
pub const KAGE_DIFF_DEL: ColorToken = ColorToken("kage_diff_del");
/// The `diff_del_bg` role.
pub const KAGE_DIFF_DEL_BG: ColorToken = ColorToken("kage_diff_del_bg");
/// The `done` role.
pub const KAGE_DONE: ColorToken = ColorToken("kage_done");
/// The `done_bd` role.
pub const KAGE_DONE_BD: ColorToken = ColorToken("kage_done_bd");
/// The `done_soft` role.
pub const KAGE_DONE_SOFT: ColorToken = ColorToken("kage_done_soft");
/// The `faint` role.
pub const KAGE_FAINT: ColorToken = ColorToken("kage_faint");
/// The `fg` role.
pub const KAGE_FG: ColorToken = ColorToken("kage_fg");
/// The `fill` role.
pub const KAGE_FILL: ColorToken = ColorToken("kage_fill");
/// The `fill_hover` role.
pub const KAGE_FILL_HOVER: ColorToken = ColorToken("kage_fill_hover");
/// The `ghost` role.
pub const KAGE_GHOST: ColorToken = ColorToken("kage_ghost");
/// The `hover` role.
pub const KAGE_HOVER: ColorToken = ColorToken("kage_hover");
/// The `info` role.
pub const KAGE_INFO: ColorToken = ColorToken("kage_info");
/// The `ink` role.
pub const KAGE_INK: ColorToken = ColorToken("kage_ink");
/// The `ink_strong` role.
pub const KAGE_INK_STRONG: ColorToken = ColorToken("kage_ink_strong");
/// The `line` role.
pub const KAGE_LINE: ColorToken = ColorToken("kage_line");
/// The `line_strong` role.
pub const KAGE_LINE_STRONG: ColorToken = ColorToken("kage_line_strong");
/// The `menu` role.
pub const KAGE_MENU: ColorToken = ColorToken("kage_menu");
/// The `muted` role.
pub const KAGE_MUTED: ColorToken = ColorToken("kage_muted");
/// The `ok` role.
pub const KAGE_OK: ColorToken = ColorToken("kage_ok");
/// The `ok_bd` role.
pub const KAGE_OK_BD: ColorToken = ColorToken("kage_ok_bd");
/// The `ok_ink` role.
pub const KAGE_OK_INK: ColorToken = ColorToken("kage_ok_ink");
/// The `ok_soft` role.
pub const KAGE_OK_SOFT: ColorToken = ColorToken("kage_ok_soft");
/// The `raised` role.
pub const KAGE_RAISED: ColorToken = ColorToken("kage_raised");
/// The `selected` role.
pub const KAGE_SELECTED: ColorToken = ColorToken("kage_selected");
/// The `selected_hover` role.
pub const KAGE_SELECTED_HOVER: ColorToken = ColorToken("kage_selected_hover");
/// The `selection` role.
pub const KAGE_SELECTION: ColorToken = ColorToken("kage_selection");
/// The `send_bg` role.
pub const KAGE_SEND_BG: ColorToken = ColorToken("kage_send_bg");
/// The `send_bg_hover` role.
pub const KAGE_SEND_BG_HOVER: ColorToken = ColorToken("kage_send_bg_hover");
/// The `send_bg_off` role.
pub const KAGE_SEND_BG_OFF: ColorToken = ColorToken("kage_send_bg_off");
/// The `send_icon` role.
pub const KAGE_SEND_ICON: ColorToken = ColorToken("kage_send_icon");
/// The `send_icon_off` role.
pub const KAGE_SEND_ICON_OFF: ColorToken = ColorToken("kage_send_icon_off");
/// The `sidebar` role.
pub const KAGE_SIDEBAR: ColorToken = ColorToken("kage_sidebar");
/// The `stop_glyph` role.
pub const KAGE_STOP_GLYPH: ColorToken = ColorToken("kage_stop_glyph");
/// The `subtle` role.
pub const KAGE_SUBTLE: ColorToken = ColorToken("kage_subtle");
/// The `sunken` role.
pub const KAGE_SUNKEN: ColorToken = ColorToken("kage_sunken");
/// The `surface` role.
pub const KAGE_SURFACE: ColorToken = ColorToken("kage_surface");
/// The `warn` role.
pub const KAGE_WARN: ColorToken = ColorToken("kage_warn");
/// The `warn_bd` role.
pub const KAGE_WARN_BD: ColorToken = ColorToken("kage_warn_bd");
/// The `warn_soft` role.
pub const KAGE_WARN_SOFT: ColorToken = ColorToken("kage_warn_soft");
/// The `well` role.
pub const KAGE_WELL: ColorToken = ColorToken("kage_well");
