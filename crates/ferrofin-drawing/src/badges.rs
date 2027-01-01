//! Badges: the short labels plugins put on posters and thumbnails, drawn here
//! in one plain style, white on a dark box.

use std::sync::LazyLock;

use ab_glyph_rasterizer::{Point, Rasterizer, point};
use ferrofin_traits::page_rules::{Badge, BadgeCorner};
use image::{Rgba, RgbaImage};
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::prelude::{LocationRef, Size};
use skrifa::{FontRef, GlyphId, MetadataProvider as _};

use crate::image_encoder::src_over;

/// Noto Sans Bold 2.015, unhinted, as its project released it
/// (<https://github.com/notofonts/latin-greek-cyrillic/releases/tag/NotoSans-v2.015>);
/// its licence is beside it.
static FONT: LazyLock<Option<FontRef<'static>>> =
    LazyLock::new(|| FontRef::new(include_bytes!("../fonts/NotoSans-Bold.ttf")).ok());

/// The lowest image badges are drawn on: on less they cannot be read.
pub(crate) const MIN_HEIGHT: u32 = 120;

/// A badge's height, as a share of the image's. The other sizes are shares of
/// the badge's height.
const HEIGHT: f32 = 0.08;
/// From the box to the edge of the image.
const MARGIN: f32 = 0.35;
/// Between two badges in one corner.
const GAP: f32 = 0.15;
/// From the text to the left and right of its box.
const PADDING: f32 = 0.3;
/// Of the box's corners.
const RADIUS: f32 = 0.2;
/// The box, black but for what shines through.
const BOX_ALPHA: f32 = 190.0;

/// Draws `badges` on `canvas`, those of one corner one after the other from the
/// edge inwards. None is wider than half the image or past its middle, so those
/// of two corners never meet: a long one is drawn smaller, and one there is no
/// room left for is not drawn.
///
/// A character the font does not have is left out, and so is a badge with
/// nothing to read. Everything starts on a whole pixel: between two, rounding
/// would skip a row of the letters.
pub(crate) fn draw(canvas: &mut RgbaImage, badges: &[Badge]) {
    let Some(font) = FONT.as_ref() else {
        return;
    };
    #[allow(clippy::cast_precision_loss)] // an image side is far below 2^24
    let (width, height) = (canvas.width() as f32, canvas.height() as f32);
    let full = (height * HEIGHT).round();
    let margin = (full * MARGIN).round();
    // What each corner has used up, from the edge.
    let mut used = [margin; 4];
    for badge in badges {
        let used = &mut used[badge.corner as usize];
        let box_width = Text::of(font, &badge.text, full).width + 2.0 * PADDING * full;
        let size = (full * ((width / 2.0 - 1.5 * margin) / box_width).min(1.0)).floor();
        if size < 1.0 || *used + size > height / 2.0 {
            continue;
        }
        let text = Text::of(font, &badge.text, size);
        let padding = (PADDING * size).round();
        let box_width = (text.width + 2.0 * padding).floor();
        let Some(ink) = text.ink(font, padding, [box_width, size]) else {
            continue;
        };
        let left = match badge.corner {
            BadgeCorner::TopLeft | BadgeCorner::BottomLeft => margin,
            BadgeCorner::TopRight | BadgeCorner::BottomRight => width - margin - box_width,
        };
        let top = match badge.corner {
            BadgeCorner::TopLeft | BadgeCorner::TopRight => *used,
            BadgeCorner::BottomLeft | BadgeCorner::BottomRight => height - *used - size,
        };
        *used += size + (size * GAP).round();
        draw_box(canvas, [left, top, box_width, size]);
        ink.for_each_pixel_2d(|x, y, coverage| {
            #[allow(clippy::cast_precision_loss)] // within the image
            let (x, y) = (x as f32, y as f32);
            blend(canvas, left + x, top + y, 255, coverage * 255.0);
        });
    }
}

/// A line of text in one size.
struct Text {
    /// Its glyphs, and where each starts.
    glyphs: Vec<(GlyphId, f32)>,
    /// How wide it is.
    width: f32,
    /// The size of the font's em.
    em: Size,
    /// From the top of the line to its letters' feet.
    ascent: f32,
}

impl Text {
    /// `text` in lines `height` high, without what the font does not have.
    fn of(font: &FontRef<'_>, text: &str, height: f32) -> Self {
        let here = LocationRef::default();
        let units = font.metrics(Size::unscaled(), here);
        let scale = height / (units.ascent - units.descent);
        let em = Size::new(f32::from(units.units_per_em) * scale);
        let widths = font.glyph_metrics(em, here);
        let letters = font.charmap();
        let (mut glyphs, mut width) = (Vec::new(), 0.0_f32);
        let shown = text.trim().chars().filter(|c| !is_invisible(*c));
        for id in shown.filter_map(|c| letters.map(c)) {
            glyphs.push((id, width.round()));
            width += widths.advance_width(id).unwrap_or_default();
        }
        Self {
            glyphs,
            width,
            em,
            ascent: (units.ascent * scale).round(),
        }
    }

    /// How much of each pixel of a box of `size` it covers, `padding` from the
    /// left. `None` when there is nothing to see.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // a box within the image
    fn ink(&self, font: &FontRef<'_>, padding: f32, size: [f32; 2]) -> Option<Rasterizer> {
        let outlines = font.outline_glyphs();
        let mut pen = Pen {
            ink: Rasterizer::new(size[0] as usize, size[1] as usize),
            right: size[0],
            origin: point(0.0, self.ascent),
            from: point(0.0, 0.0),
            to: point(0.0, 0.0),
            drew: false,
        };
        for (id, at) in &self.glyphs {
            pen.origin.x = padding + at;
            if let Some(glyph) = outlines.get(*id) {
                let how = DrawSettings::unhinted(self.em, LocationRef::default());
                glyph.draw(how, &mut pen).ok()?;
            }
        }
        pen.drew.then_some(pen.ink)
    }
}

/// Fills the outlines of glyphs, whose y goes up.
struct Pen {
    /// What they cover so far.
    ink: Rasterizer,
    /// Where the box ends: nothing is drawn past its sides.
    right: f32,
    /// Where the glyph starts, at the feet of the letters.
    origin: Point,
    /// Where the outline started, and where it is.
    from: Point,
    to: Point,
    /// Whether there was any outline.
    drew: bool,
}

impl Pen {
    /// The point of the box at `x`, `y` of the glyph.
    fn point(&self, x: f32, y: f32) -> Point {
        point(
            (self.origin.x + x).clamp(0.0, self.right),
            self.origin.y - y,
        )
    }

    /// The outline goes on to `to`; returns where it was.
    fn go_to(&mut self, to: Point) -> Point {
        self.drew = true;
        std::mem::replace(&mut self.to, to)
    }
}

impl OutlinePen for Pen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.from = self.point(x, y);
        self.to = self.from;
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let to = self.point(x, y);
        let from = self.go_to(to);
        self.ink.draw_line(from, to);
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        let (control, to) = (self.point(cx0, cy0), self.point(x, y));
        let from = self.go_to(to);
        self.ink.draw_quad(from, control, to);
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        let controls = (self.point(cx0, cy0), self.point(cx1, cy1));
        let to = self.point(x, y);
        let from = self.go_to(to);
        self.ink.draw_cubic(from, controls.0, controls.1, to);
    }

    fn close(&mut self) {
        let from = self.go_to(self.from);
        self.ink.draw_line(from, self.from);
    }
}

/// Whether `c` only says how the text around it is set. The font has shapes for
/// some of these, for an editor to show.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}'
    )
}

/// Draws a dark box with round corners: its left, top, width and height, in
/// whole pixels.
fn draw_box(canvas: &mut RgbaImage, [left, top, width, height]: [f32; 4]) {
    let radius = height * RADIUS;
    let (half_width, half_height) = (width / 2.0, height / 2.0);
    let mut y = top;
    while y < top + height {
        let mut x = left;
        while x < left + width {
            // How far the middle of the pixel is outside the box.
            let beyond = |at: f32, from: f32, half: f32| {
                ((at + 0.5 - from - half).abs() - half + radius).max(0.0)
            };
            let outside = beyond(x, left, half_width).hypot(beyond(y, top, half_height)) - radius;
            blend(canvas, x, y, 0, (0.5 - outside).clamp(0.0, 1.0) * BOX_ALPHA);
            x += 1.0;
        }
        y += 1.0;
    }
}

/// Draws one pixel of `grey` at `alpha` (0 to 255) over the one at `x`, `y`, if
/// the image has it.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // `as` saturates
fn blend(canvas: &mut RgbaImage, x: f32, y: f32, grey: u8, alpha: f32) {
    if x >= 0.0
        && y >= 0.0
        && let Some(pixel) = canvas.get_pixel_mut_checked(x as u32, y as u32)
    {
        *pixel = src_over(Rgba([grey, grey, grey, alpha.round() as u8]), *pixel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GREY: Rgba<u8> = Rgba([128, 128, 128, 255]);

    fn badge(text: &str, corner: BadgeCorner) -> Badge {
        Badge {
            text: text.to_owned(),
            corner,
        }
    }

    /// The smallest rectangle around what `badges` changed on a grey picture:
    /// left, top, right and bottom.
    fn changed(size: (u32, u32), badges: &[Badge]) -> Option<[u32; 4]> {
        let mut canvas = RgbaImage::from_pixel(size.0, size.1, GREY);
        draw(&mut canvas, badges);
        let changed = canvas.enumerate_pixels().filter(|(_, _, p)| **p != GREY);
        changed.fold(None, |all, (x, y, _)| {
            let [left, top, right, bottom] = all.unwrap_or([x, y, x, y]);
            Some([left.min(x), top.min(y), right.max(x), bottom.max(y)])
        })
    }

    #[test]
    fn a_badge_is_white_text_on_a_dark_box_in_its_corner() {
        let poster = (400, 600);
        for (corner, is_right, is_bottom) in [
            (BadgeCorner::TopLeft, false, false),
            (BadgeCorner::TopRight, true, false),
            (BadgeCorner::BottomLeft, false, true),
            (BadgeCorner::BottomRight, true, true),
        ] {
            let at = changed(poster, &[badge("4K", corner)]).expect("drawn");
            let [left, top, right, bottom] = at;
            assert_eq!((left > 200, right > 200), (is_right, is_right), "{at:?}");
            assert_eq!((top > 300, bottom > 300), (is_bottom, is_bottom), "{at:?}");
            assert!(bottom - top > 40 && bottom - top < 52, "{at:?}");
        }
        let mut canvas = RgbaImage::from_pixel(400, 600, GREY);
        draw(&mut canvas, &[badge("4K", BadgeCorner::TopLeft)]);
        let has = |wanted: fn(u8) -> bool| canvas.pixels().any(|pixel| wanted(pixel[0]));
        assert!(has(|grey| grey > 250), "no white");
        assert!(has(|grey| grey < 40), "no dark");
    }

    #[test]
    fn only_what_can_be_read_is_drawn() {
        let drawn = |text: &str| changed((400, 600), &[badge(text, BadgeCorner::TopLeft)]);
        // Control characters, an emoji and what has no shape are not in the
        // font, and a badge of nothing else is none.
        for nothing in ["", "   ", "\u{7}\n", "🎬", "\u{200b}\u{202e}"] {
            assert_eq!(drawn(nothing), None, "{nothing:?}");
        }
        assert_eq!(drawn("🎬4\u{ad}K\u{7}"), drawn("4K"));
        // Markup is text.
        assert!(drawn("<b>4K</b>") > drawn("4K"));
    }

    #[test]
    fn badges_of_two_corners_never_meet_whatever_they_say() {
        let long = "WWWWWWWWWWWW";
        for size in [(400, 600), (400, 225), (300, 300), (240, 1200), (1200, 120)] {
            let many = |corner| vec![badge(long, corner); 20];
            let (middle, half) = (size.0 / 2, size.1 / 2);
            let [_, _, right, bottom] = changed(size, &many(BadgeCorner::TopLeft)).expect("drawn");
            assert!(right < middle && bottom <= half, "{size:?}");
            let [left, top, ..] = changed(size, &many(BadgeCorner::BottomRight)).expect("drawn");
            assert!(left >= middle && top >= half, "{size:?}");
        }
    }

    /// Those of one corner follow each other, the last the furthest from the
    /// edge.
    #[test]
    fn badges_in_one_corner_stack() {
        let corner = BadgeCorner::BottomLeft;
        let [_, one, ..] = changed((400, 600), &[badge("4K", corner)]).expect("drawn");
        let both = [badge("4K", corner), badge("HDR", corner)];
        let [_, two, ..] = changed((400, 600), &both).expect("drawn");
        assert!(one - two > 45 && one - two < 65, "{one} {two}");
    }

    /// The letters are the same wherever they are, at every size: none loses a
    /// row or a column to rounding.
    #[test]
    fn a_badge_looks_the_same_in_every_corner() {
        let look = |side: u32, corner, before: &[Badge]| {
            let mut plain = RgbaImage::from_pixel(side, side, GREY);
            let mut canvas = plain.clone();
            draw(&mut plain, before);
            draw(&mut canvas, &[before, &[badge("HDR", corner)]].concat());
            let drawn = canvas.enumerate_pixels().zip(plain.pixels());
            let drawn = drawn.filter(|((_, _, now), before)| now != before);
            let drawn: Vec<_> = drawn.map(|((x, y, now), _)| (x, y, now.0)).collect();
            let left = drawn.iter().map(|(x, ..)| *x).min().expect("drawn");
            let top = drawn.iter().map(|(_, y, _)| *y).min().expect("drawn");
            let drawn = drawn.into_iter();
            let drawn = drawn.map(|(x, y, now)| (x - left, y - top, now));
            drawn.collect::<Vec<_>>()
        };
        let left = BadgeCorner::TopLeft;
        for side in (120..400).step_by(3) {
            let first = look(side, left, &[]);
            let under = look(side, left, &[badge("4K", left)]);
            assert!(under == first, "under another at {side}");
            let right = look(side, BadgeCorner::BottomRight, &[]);
            assert!(right == first, "bottom right at {side}");
        }
    }

    /// None makes the drawing fail, however small, and each has something to
    /// show or is not drawn.
    #[test]
    fn every_character_of_the_font_can_be_drawn() {
        let letters = FONT.as_ref().expect("the font").charmap();
        let letters = letters.mappings().filter_map(|(c, _)| char::from_u32(c));
        let letters: Vec<char> = letters.collect();
        assert!(letters.len() > 2_000, "{}", letters.len());
        for size in [(400, 600), (40, 120), (18, 120)] {
            for four in letters.chunks(4) {
                let text: String = four.iter().collect();
                draw(
                    &mut RgbaImage::from_pixel(size.0, size.1, GREY),
                    &[badge(&text, BadgeCorner::TopLeft)],
                );
            }
        }
        for c in ['A', 'ß', 'Ω', 'Я', '8', '+'] {
            let badge = badge(&c.to_string(), BadgeCorner::TopLeft);
            assert!(changed((400, 600), &[badge]).is_some(), "{c}");
        }
    }

    #[test]
    fn a_picture_with_no_room_is_left_alone() {
        for size in [(0, 0), (1, 600), (40, 1200)] {
            let badge = badge("4K", BadgeCorner::TopLeft);
            assert_eq!(changed(size, &[badge]), None, "{size:?}");
        }
    }
}
