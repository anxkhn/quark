use gpui::{Rgba, rgb};

/// Dark and light theme tokens, based on pi's dark.json and light.json.
#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub name: &'static str,
    pub is_dark: bool,
    pub bg: Rgba,
    pub surface: Rgba,
    pub surface_elevated: Rgba,
    pub accent: Rgba,
    pub border: Rgba,
    pub border_accent: Rgba,
    pub border_muted: Rgba,
    pub success: Rgba,
    pub error: Rgba,
    pub warning: Rgba,
    pub muted: Rgba,
    pub dim: Rgba,
    pub text: Rgba,
    pub thinking_text: Rgba,
    pub selected_bg: Rgba,
    pub user_msg_bg: Rgba,
    pub custom_msg_bg: Rgba,
    pub tool_pending_bg: Rgba,
    pub tool_success_bg: Rgba,
    pub tool_error_bg: Rgba,
    pub md_heading: Rgba,
    pub md_link: Rgba,
    pub md_code: Rgba,
    pub md_code_block: Rgba,
    pub diff_added: Rgba,
    pub diff_removed: Rgba,
    pub bash_mode: Rgba,
    pub thinking_levels: [Rgba; 7],
}

impl Theme {
    pub fn dark() -> Self {
        Self {
            name: "dark",
            is_dark: true,
            bg: rgb(0x161520),
            surface: rgb(0x1c1b28),
            surface_elevated: rgb(0x232234),
            accent: rgb(0xc38ef0),
            border: rgb(0x6d84d6),
            border_accent: rgb(0xb87ee8),
            border_muted: rgb(0x3a3b4a),
            success: rgb(0x5fd1a4),
            error: rgb(0xe87b64),
            warning: rgb(0xd9c25b),
            muted: rgb(0xa3a6b3),
            dim: rgb(0x7e8191),
            text: rgb(0xe3e4e8),
            thinking_text: rgb(0x9a9eb0),
            selected_bg: rgb(0x252d4f),
            user_msg_bg: rgb(0x252d4f),
            custom_msg_bg: rgb(0x38254a),
            tool_pending_bg: rgb(0x262733),
            tool_success_bg: rgb(0x1e3830),
            tool_error_bg: rgb(0x3d2220),
            md_heading: rgb(0xd9c25b),
            md_link: rgb(0x7d96f0),
            md_code: rgb(0xc38ef0),
            md_code_block: rgb(0x5fd1a4),
            diff_added: rgb(0x5fd1a4),
            diff_removed: rgb(0xe87b64),
            bash_mode: rgb(0x5ad4a4),
            thinking_levels: [
                rgb(0x707382), // off
                rgb(0x747ca0), // minimal
                rgb(0x6880c8), // low
                rgb(0x9272d4), // medium
                rgb(0xbd6be0), // high
                rgb(0xe0609a), // xhigh
                rgb(0xf26e44), // max
            ],
        }
    }

    pub fn light() -> Self {
        Self {
            name: "light",
            is_dark: false,
            bg: rgb(0xf2f1f4),
            surface: rgb(0xf8f8fa),
            surface_elevated: rgb(0xffffff),
            accent: rgb(0x8a47c2),
            border: rgb(0x4c68c9),
            border_accent: rgb(0x9b57d4),
            border_muted: rgb(0xc9cbd4),
            success: rgb(0x1f8f63),
            error: rgb(0xc7442a),
            warning: rgb(0xa67c10),
            muted: rgb(0x636778),
            dim: rgb(0x888c9c),
            text: rgb(0x2b2d36),
            thinking_text: rgb(0x727688),
            selected_bg: rgb(0xdfe4f5),
            user_msg_bg: rgb(0xdfe4f5),
            custom_msg_bg: rgb(0xede0f7),
            tool_pending_bg: rgb(0xe8e8ee),
            tool_success_bg: rgb(0xdef0e8),
            tool_error_bg: rgb(0xf5e0dc),
            md_heading: rgb(0x9e740b),
            md_link: rgb(0x3354c4),
            md_code: rgb(0x8a47c2),
            md_code_block: rgb(0x1f8f63),
            diff_added: rgb(0x1f8f63),
            diff_removed: rgb(0xc7442a),
            bash_mode: rgb(0x1a9c6d),
            thinking_levels: [
                rgb(0xc6c8d1),
                rgb(0xb6bcd4),
                rgb(0x9eb0e0),
                rgb(0xb39de3),
                rgb(0xcf8ee8),
                rgb(0xe384b2),
                rgb(0xf08c67),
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
