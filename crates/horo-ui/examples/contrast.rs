//! WCAG 2.x contrast of the shipped palettes (default accent, shade and contrast).
//! Prints `{"<theme>":{"normal":N,"large":N,"accent":N}}`, each the worst ratio over
//! the text/surface pairings the views draw; translucent text is first blended over
//! its surface in sRGB, as gpui draws it. Run: `cargo run -q -p horo-ui --example contrast`
use gpui::{Hsla, Rgba};
use horo_ui::theme::{Appearance, Palette, ThemeName};

fn luminance(c: Rgba) -> f32 {
    let lin = |v: f32| if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
    0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b)
}

/// Contrast of `fg` drawn over the opaque surface `bg`.
fn ratio(fg: Hsla, bg: Hsla) -> f32 {
    let bg = Rgba::from(bg);
    let (l1, l2) = (luminance(bg.blend(fg.into())), luminance(bg));
    (l1.max(l2) + 0.05) / (l1.min(l2) + 0.05)
}

/// Lowest contrast of any foreground over any background, rounded to 2 decimals.
fn worst(fgs: &[Hsla], bgs: &[Hsla]) -> f64 {
    let min = fgs.iter().flat_map(|&f| bgs.iter().map(move |&b| ratio(f, b))).fold(f32::INFINITY, f32::min);
    (f64::from(min) * 100.).round() / 100.
}

fn main() {
    let mut out = serde_json::Map::new();
    for theme in ThemeName::ALL {
        let p = Palette::build(&Appearance { theme, ..Appearance::default() });
        let surfaces = [p.app, p.card, p.raised];
        let accents = [p.accent, p.accent_secondary, p.accent_tertiary, p.accent_quaternary];
        out.insert(
            theme.label().into(),
            serde_json::json!({
                "normal": worst(&[p.text, p.text_secondary, p.text_tertiary], &[p.app, p.card, p.raised, p.inset]),
                "large": worst(&[p.text, p.text_secondary], &surfaces),
                "accent": worst(&accents, &surfaces).min(worst(&[p.text_on_accent], &accents)),
            }),
        );
    }
    println!("{}", serde_json::Value::Object(out));
}
