/// Formats an `[r, g, b, a]` color as `#RRGGBB` (alpha dropped).
pub fn accent_hex(rgba: [u8; 4]) -> String {
    format!("#{:02X}{:02X}{:02X}", rgba[0], rgba[1], rgba[2])
}

/// The Windows accent color, or `None` when it can't be read.
#[cfg(windows)]
pub fn system_accent() -> Option<String> {
    use windows::UI::ViewManagement::{UIColorType, UISettings};
    let settings = UISettings::new().ok()?;
    let c = settings.GetColorValue(UIColorType::Accent).ok()?;
    Some(accent_hex([c.R, c.G, c.B, c.A]))
}

#[cfg(not(windows))]
pub fn system_accent() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accent_hex_formats_rgb_uppercase() {
        assert_eq!(accent_hex([0xE3, 0x00, 0x8C, 0xFF]), "#E3008C");
    }

    #[test]
    fn accent_hex_ignores_alpha() {
        assert_eq!(accent_hex([0x00, 0x67, 0xC0, 0x10]), "#0067C0");
    }
}
