use gpui::{Rgba, rgb};

/// Restrained macOS / Linear / Codex surface palette with a single Rust-ember accent.
#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub name: &'static str,
    pub is_dark: bool,
    pub canvas: Rgba,
    pub sidebar: Rgba,
    pub surface: Rgba,
    pub surface_hover: Rgba,
    pub surface_active: Rgba,
    pub composer_bg: Rgba,
    pub user_bubble: Rgba,
    pub code_bg: Rgba,
    pub hairline: Rgba,
    pub hairline_strong: Rgba,
    pub ink: Rgba,
    pub ink_secondary: Rgba,
    pub ink_muted: Rgba,
    pub accent: Rgba,
    pub accent_soft: Rgba,
    pub accent_ink: Rgba,
    pub success: Rgba,
    pub error: Rgba,
    pub warning: Rgba,
    pub diff_add_bg: Rgba,
    pub diff_add_fg: Rgba,
    pub diff_del_bg: Rgba,
    pub diff_del_fg: Rgba,
    pub thinking_levels: [Rgba; 7],
}

impl Theme {
    pub fn dark() -> Self {
        Self {
            name: "dark",
            is_dark: true,
            canvas: rgb(0x0c0d10),
            sidebar: rgb(0x101216),
            surface: rgb(0x15171d),
            surface_hover: rgb(0x1c1f27),
            surface_active: rgb(0x222631),
            composer_bg: rgb(0x14161c),
            user_bubble: rgb(0x1a1d26),
            code_bg: rgb(0x111318),
            hairline: rgb(0x20232c),
            hairline_strong: rgb(0x2e3340),
            ink: rgb(0xedf0f5),
            ink_secondary: rgb(0xa3aab8),
            ink_muted: rgb(0x697080),
            accent: rgb(0xe06d44),
            accent_soft: rgb(0x2a1b16),
            accent_ink: rgb(0xffffff),
            success: rgb(0x49b685),
            error: rgb(0xe0635a),
            warning: rgb(0xd9a74a),
            diff_add_bg: rgb(0x13241d),
            diff_add_fg: rgb(0x63c998),
            diff_del_bg: rgb(0x261617),
            diff_del_fg: rgb(0xe87b73),
            thinking_levels: [
                rgb(0x697080),
                rgb(0x7c869c),
                rgb(0x7a96cc),
                rgb(0x9a89d6),
                rgb(0xc780c4),
                rgb(0xdc778c),
                rgb(0xe06d44),
            ],
        }
    }

    pub fn light() -> Self {
        Self {
            name: "light",
            is_dark: false,
            canvas: rgb(0xffffff),
            sidebar: rgb(0xf6f7f9),
            surface: rgb(0xf8f9fb),
            surface_hover: rgb(0xedeff4),
            surface_active: rgb(0xe4e7ef),
            composer_bg: rgb(0xffffff),
            user_bubble: rgb(0xf1f3f7),
            code_bg: rgb(0xf6f7fa),
            hairline: rgb(0xe6e8ef),
            hairline_strong: rgb(0xd3d7e2),
            ink: rgb(0x13151a),
            ink_secondary: rgb(0x525866),
            ink_muted: rgb(0x8890a0),
            accent: rgb(0xd45a31),
            accent_soft: rgb(0xfceee9),
            accent_ink: rgb(0xffffff),
            success: rgb(0x1b8a5a),
            error: rgb(0xc43c35),
            warning: rgb(0xaa7414),
            diff_add_bg: rgb(0xeaf7f0),
            diff_add_fg: rgb(0x17784e),
            diff_del_bg: rgb(0xfceeed),
            diff_del_fg: rgb(0xb8362f),
            thinking_levels: [
                rgb(0x8890a0),
                rgb(0x707b94),
                rgb(0x4b6fb5),
                rgb(0x705ec2),
                rgb(0xa34ea3),
                rgb(0xc44865),
                rgb(0xd45a31),
            ],
        }
    }

    pub fn by_name(name: &str) -> Self {
        match name {
            "light" => Self::light(),
            _ => Self::dark(),
        }
    }

    pub fn thinking_color(&self, level: &str) -> Rgba {
        let idx = match level {
            "minimal" => 1,
            "low" => 2,
            "medium" => 3,
            "high" => 4,
            "xhigh" => 5,
            "max" => 6,
            _ => 0,
        };
        self.thinking_levels[idx]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn themes_have_distinct_modes() {
        let dark = Theme::by_name("dark");
        let light = Theme::by_name("light");
        assert!(dark.is_dark);
        assert!(!light.is_dark);
        assert_ne!(dark.thinking_color("off"), dark.thinking_color("max"));
    }
}
