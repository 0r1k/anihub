//! Color themes. The names are the ones of Textual: the settings of the Python versions keep them.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier};

#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub name: &'static str,
    pub primary: Color,
    pub accent: Color,
    pub foreground: Color,
    pub background: Color,
    pub surface: Color,
    pub panel: Color,
    pub success: Color,
    pub warning: Color,
    pub error: Color,
    /// Borders of the lists without focus.
    pub border: Color,
    /// The text of the highlighted row (its background is `primary`).
    pub cursor: Color,
    /// The highlighted row of a list without focus, the player bar.
    pub primary_muted: Color,
    pub text_accent: Color,
}

const fn rgb(color: u32) -> Color {
    Color::Rgb((color >> 16) as u8, (color >> 8) as u8, color as u8)
}

const fn theme(name: &'static str, c: [u32; 13]) -> Theme {
    Theme {
        name,
        primary: rgb(c[0]),
        accent: rgb(c[1]),
        foreground: rgb(c[2]),
        background: rgb(c[3]),
        surface: rgb(c[4]),
        panel: rgb(c[5]),
        success: rgb(c[6]),
        warning: rgb(c[7]),
        error: rgb(c[8]),
        border: rgb(c[9]),
        cursor: rgb(c[10]),
        primary_muted: rgb(c[11]),
        text_accent: rgb(c[12]),
    }
}

/// The colors of the terminal itself.
const fn ansi(name: &'static str, dark: bool) -> Theme {
    Theme {
        name,
        primary: Color::Blue,
        accent: if dark { Color::Green } else { Color::Magenta },
        foreground: Color::Reset,
        background: Color::Reset,
        surface: Color::Reset,
        panel: Color::Reset,
        success: Color::Green,
        warning: Color::Yellow,
        error: Color::Red,
        border: Color::DarkGray,
        cursor: Color::White,
        primary_muted: Color::DarkGray,
        text_accent: if dark { Color::Green } else { Color::Magenta },
    }
}

/// The first one is the default.
#[rustfmt::skip]
pub const THEMES: [Theme; 21] = [
    theme("textual-dark", [0x0178D4, 0xFEA62B, 0xE0E0E0, 0x121212, 0x1E1E1E, 0x242F38, 0x4EBF71, 0xFEA62B, 0xB93C5B, 0x45505A, 0xF4F4F4, 0x0C304C, 0xFFC473]),
    theme("textual-light", [0x004578, 0xFEA62B, 0x1F1F1F, 0xE0E0E0, 0xD8D8D8, 0xD0D0D0, 0x4EBF71, 0xFEA62B, 0xB93C5B, 0xFAFAFA, 0xF4F4F4, 0x9CB1C0, 0xA86D1C]),
    theme("nord", [0x88C0D0, 0xB48EAD, 0xD8DEE9, 0x2E3440, 0x3B4252, 0x434C5E, 0xA3BE8C, 0xEACB8B, 0xBE616A, 0x677083, 0x2E3440, 0x495E6B, 0xCDB4C8]),
    theme("gruvbox", [0x85A598, 0xF9BD2F, 0xFBF1C7, 0x282828, 0x3C3836, 0x504945, 0xB7BB26, 0xFD8019, 0xFA4934, 0x746C68, 0xFBF1C7, 0x434D49, 0xFBD375]),
    theme("catppuccin-mocha", [0xF5C2E7, 0xF9B387, 0xCDD6F4, 0x181825, 0x313244, 0x45475A, 0xABE9B3, 0xFAE3B0, 0xF28FAD, 0x696A7F, 0x1E1E2E, 0x5A4B5F, 0xFBCCAF]),
    theme("dracula", [0xBD93F9, 0xFF79C6, 0xF8F8F2, 0x282A36, 0x2B2E3B, 0x313442, 0x50FA7B, 0xFEB86C, 0xFE5555, 0x535665, 0x101010, 0x544970, 0xFFA6D9]),
    theme("tokyo-night", [0xBB9AF7, 0xFE9E64, 0xA9B1D6, 0x1A1B26, 0x24283B, 0x414868, 0x9ECE6A, 0xDFAF68, 0xF6768E, 0x656B8E, 0x101010, 0x4A4164, 0xFFBE98]),
    theme("monokai", [0xAE81FF, 0x66D9EF, 0xD6D6D6, 0x272822, 0x2E2E2E, 0x3E3D32, 0xA5E22E, 0xFC971F, 0xF82672, 0x616054, 0x101010, 0x4F4264, 0x9AE5F4]),
    theme("flexoki", [0x205EA6, 0x9B76C8, 0xFFFCF0, 0x100F0F, 0x1C1B1A, 0x282726, 0x65800B, 0xAC8301, 0xAE3029, 0x494846, 0xF4F4F4, 0x14263C, 0xBDA4DA]),
    theme("catppuccin-latte", [0x8839EF, 0xFD640B, 0x4C4F69, 0xEFF1F5, 0xE6E9EF, 0xCCD0DA, 0x40A02B, 0xDE8E1D, 0xD10F39, 0xF6FAFF, 0xF4F4F4, 0xD0B9F3, 0xA74207]),
    theme("catppuccin-frappe", [0xCA9EE6, 0xF4B8E4, 0xC6D0F5, 0x303446, 0x414559, 0x51576D, 0xA6D189, 0xE4C890, 0xE68284, 0x767B93, 0x292C3C, 0x5E5376, 0xF7D0ED]),
    theme("catppuccin-macchiato", [0xC6A0F6, 0xF5BDE6, 0xCAD3F5, 0x24273A, 0x363A4F, 0x494D64, 0xA6DA95, 0xEED49F, 0xED8796, 0x6D7189, 0x1E2030, 0x544B72, 0xF8D3EE]),
    theme("solarized-light", [0x268BD2, 0x6C71C4, 0x586E75, 0xFDF6E3, 0xEEE8D5, 0xEEE8D5, 0x849900, 0xCA4B16, 0xDB322F, 0xFFFFFF, 0xF4F4F4, 0xBCD5DD, 0x474A81]),
    theme("solarized-dark", [0x268BD2, 0x6C71C4, 0x839496, 0x002B36, 0x073642, 0x073642, 0x849900, 0xCA4B16, 0xDB322F, 0x305865, 0xF4F4F4, 0x0B4764, 0x9DA1D8]),
    theme("rose-pine", [0xC4A7E7, 0xEBBCBA, 0xE0DEF4, 0x191724, 0x1F1D2E, 0x26233A, 0x9CCFD8, 0xF5C177, 0xEA6F92, 0x47435D, 0x191724, 0x4C425E, 0xF1D2D1]),
    theme("rose-pine-moon", [0xC4A7E7, 0xEA9A97, 0xE0DEF4, 0x232136, 0x2A273F, 0x393552, 0x9CCFD8, 0xF5C177, 0xEA6F92, 0x5C5776, 0x232136, 0x53496B, 0xF1BCBA]),
    theme("rose-pine-dawn", [0x907AA9, 0xD6827E, 0x575279, 0xFAF4ED, 0xFFFAF3, 0xF2E9E1, 0x56949F, 0xE99D34, 0xB4637A, 0xFFFFFF, 0xFAF4ED, 0xDACFD8, 0x8D5553]),
    theme("atom-one-dark", [0x61AFEF, 0xA378C2, 0xABB2BF, 0x282C34, 0x3B414D, 0x4F5666, 0x62F062, 0xDDB25B, 0xEF6262, 0x737A8B, 0x101010, 0x39536C, 0xC2A5D6]),
    theme("atom-one-light", [0x4078F2, 0xBE9232, 0x383A42, 0xFAFAFA, 0xE0E0E0, 0xCCCCCC, 0x6BF23F, 0xD7D938, 0xF13F3F, 0xF6F6F6, 0xF4F4F4, 0xC2D3F7, 0x7E6021]),
    ansi("ansi-dark", true),
    ansi("ansi-light", false),
];

/// The theme of the settings, the default one for an unknown name.
pub fn get(name: &str) -> &'static Theme {
    THEMES.iter().find(|t| t.name == name).unwrap_or(&THEMES[0])
}

/// Colors by their role: widgets draw with them, `Theme::finish` puts the colors of the theme in their place.
/// So labels made once follow the theme.
pub mod role {
    use ratatui::style::Color;

    pub const PRIMARY: Color = Color::Indexed(200);
    pub const ACCENT: Color = Color::Indexed(201);
    pub const SURFACE: Color = Color::Indexed(202);
    pub const PANEL: Color = Color::Indexed(203);
    pub const SUCCESS: Color = Color::Indexed(204);
    pub const WARNING: Color = Color::Indexed(205);
    pub const ERROR: Color = Color::Indexed(206);
    pub const BORDER: Color = Color::Indexed(207);
    pub const CURSOR: Color = Color::Indexed(208);
    pub const PRIMARY_MUTED: Color = Color::Indexed(209);
    pub const TEXT_ACCENT: Color = Color::Indexed(210);
}

/// `top` over `bottom` with the opacity.
pub fn blend(top: Color, bottom: Color, opacity: f32) -> Color {
    match (top, bottom) {
        (Color::Rgb(r, g, b), Color::Rgb(r2, g2, b2)) => {
            let mix = |a: u8, b: u8| (f32::from(a) * opacity + f32::from(b) * (1.0 - opacity)).round() as u8;
            Color::Rgb(mix(r, r2), mix(g, g2), mix(b, b2))
        }
        _ => top,
    }
}

impl Theme {
    fn resolve(&self, color: Color, default: Color) -> Color {
        match color {
            Color::Reset => default,
            role::PRIMARY => self.primary,
            role::ACCENT => self.accent,
            role::SURFACE => self.surface,
            role::PANEL => self.panel,
            role::SUCCESS => self.success,
            role::WARNING => self.warning,
            role::ERROR => self.error,
            role::BORDER => self.border,
            role::CURSOR => self.cursor,
            role::PRIMARY_MUTED => self.primary_muted,
            role::TEXT_ACCENT => self.text_accent,
            other => other,
        }
    }

    /// Turn the roles into the colors of the theme, `image`: the area not to touch.
    pub fn finish(&self, buf: &mut Buffer, image: Option<Rect>) {
        let area = buf.area;
        for position in area.positions().filter(|p| !image.is_some_and(|i| i.contains(*p))) {
            let cell = &mut buf[position];
            cell.bg = self.resolve(cell.bg, self.background);
            cell.fg = self.resolve(cell.fg, self.foreground);
            if cell.modifier.contains(Modifier::DIM) && matches!((cell.fg, cell.bg), (Color::Rgb(..), Color::Rgb(..))) {
                cell.fg = blend(cell.fg, cell.bg, 0.6);
                cell.modifier.remove(Modifier::DIM);
            }
        }
    }

    /// The finished screen under a dialog.
    pub fn shade(&self, buf: &mut Buffer) {
        for cell in &mut buf.content {
            if let Color::Rgb(..) = self.background {
                cell.fg = blend(self.background, cell.fg, 0.6);
                cell.bg = blend(self.background, cell.bg, 0.6);
            } else {
                cell.modifier.insert(Modifier::DIM);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::style::Style;

    use super::*;

    #[test]
    fn roles_become_colors() {
        let theme = get("nord");
        let mut buf = Buffer::empty(Rect::new(0, 0, 3, 1));
        buf.set_string(0, 0, "a", Style::new().add_modifier(Modifier::DIM));
        buf.set_string(1, 0, "b", Style::new().fg(role::CURSOR).bg(role::PRIMARY));
        theme.finish(&mut buf, None);
        assert_eq!((buf[(0, 0)].bg, buf[(1, 0)].bg, buf[(1, 0)].fg), (theme.background, theme.primary, theme.cursor));
        assert_eq!(buf[(0, 0)].fg, blend(theme.foreground, theme.background, 0.6));
        let finished = buf.clone();
        theme.finish(&mut buf, None);
        assert_eq!(buf, finished);
        assert_eq!(get("unknown").name, "textual-dark");
    }
}
