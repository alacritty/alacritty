//! Frames around the panes of a split window.
//!
//! The frame of the active pane has a different color, which is the only indicator for the pane
//! receiving the input of the window. The frames are drawn by Alacritty itself with colors from
//! its configuration, so no terminal is able to imitate or change them.

use crate::config::UiConfig;
use crate::display::color::Rgb;
use crate::layout::Rect;
use crate::pane::PaneId;
use crate::renderer::rects::RenderRect;

/// Share of the foreground color in the frames of the panes which aren't active.
const INACTIVE_FRAME_MIX: f32 = 0.25;

/// Colors of the frames around the panes of a window.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct FrameColors {
    /// Color for the frame of the active pane.
    pub active: Rgb,

    /// Color for the frames of all other panes.
    pub inactive: Rgb,
}

impl FrameColors {
    /// Colors for the frames of a window with the supplied configuration.
    pub fn new(config: &UiConfig) -> Self {
        let primary = &config.colors.primary;

        Self {
            active: config.colors.normal.blue,
            inactive: mix(primary.background, primary.foreground, INACTIVE_FRAME_MIX),
        }
    }
}

/// Mix two colors, with `ratio` being the share of the second one.
pub fn mix(first: Rgb, second: Rgb, ratio: f32) -> Rgb {
    // Invalid ratios like NaN keep the first color.
    let ratio = if ratio.is_nan() { 0. } else { ratio.clamp(0., 1.) };

    // The conversion never leaves the range of a channel, since the ratio doesn't either.
    let channel = |first: u8, second: u8| {
        let (first, second) = (f32::from(first), f32::from(second));
        (first + (second - first) * ratio).round() as u8
    };

    Rgb::new(
        channel(first.0.r, second.0.r),
        channel(first.0.g, second.0.g),
        channel(first.0.b, second.0.b),
    )
}

/// Rectangles for drawing the frames around the panes of a split window.
///
/// The frame of a pane is the part of its tile which isn't covered by its content, see
/// [`Rect::inset`]. The only pane of a window has no frame.
pub fn frame_rects(
    tiles: &[(PaneId, Rect)],
    active: PaneId,
    thickness: u32,
    colors: FrameColors,
) -> Vec<RenderRect> {
    let mut rects = Vec::new();

    if tiles.len() < 2 {
        return rects;
    }

    for (pane_id, tile) in tiles {
        let color = if *pane_id == active { colors.active } else { colors.inactive };
        let content = tile.inset(thickness);

        // Coordinates of the first pixels after the tile and its content.
        let end = |start: u32, length: u32| u64::from(start) + u64::from(length);
        let (tile_right, tile_bottom) = (end(tile.x, tile.width), end(tile.y, tile.height));
        let content_right = end(content.x, content.width).min(tile_right);
        let content_bottom = end(content.y, content.height).min(tile_bottom);

        let (left, top) = (u64::from(tile.x), u64::from(tile.y));
        let (content_left, content_top) = (u64::from(content.x), u64::from(content.y));

        // The sides at the top and bottom include the corners of the frame.
        let sides = [
            (left, top, tile_right, content_top),
            (left, content_bottom, tile_right, tile_bottom),
            (left, content_top, content_left, content_bottom),
            (content_right, content_top, tile_right, content_bottom),
        ];

        for (left, top, right, bottom) in sides {
            // Skip the sides of frames which had to be reduced to fit into their tile.
            if right <= left || bottom <= top {
                continue;
            }

            let (width, height) = ((right - left) as f32, (bottom - top) as f32);
            rects.push(RenderRect::new(left as f32, top as f32, width, height, color, 1.));
        }
    }

    rects
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::layout::{Layout, SplitDirection};
    use crate::renderer::rects::RectKind;

    const AREA: Rect = Rect { x: 0, y: 0, width: 800, height: 600 };

    const COLORS: FrameColors =
        FrameColors { active: Rgb::new(0, 0, 255), inactive: Rgb::new(64, 64, 64) };

    /// Create a layout with a pane on the left and three panes on the right.
    fn layout() -> (Layout, [PaneId; 4]) {
        let ids = [(); 4].map(|_| PaneId::next());

        let mut layout = Layout::new(ids[0]);
        layout.split(ids[0], ids[1], SplitDirection::Right).unwrap();
        layout.split(ids[1], ids[2], SplitDirection::Down).unwrap();
        layout.split(ids[2], ids[3], SplitDirection::Right).unwrap();

        (layout, ids)
    }

    /// Edges of a rectangle, as left, top, right and bottom.
    fn edges(rect: &RenderRect) -> [f64; 4] {
        let (x, y) = (f64::from(rect.x), f64::from(rect.y));
        [x, y, x + f64::from(rect.width), y + f64::from(rect.height)]
    }

    fn pixel_edges(rect: &Rect) -> [f64; 4] {
        let (x, y) = (f64::from(rect.x), f64::from(rect.y));
        [x, y, x + f64::from(rect.width), y + f64::from(rect.height)]
    }

    fn inside(inner: [f64; 4], outer: [f64; 4]) -> bool {
        inner[0] >= outer[0] && inner[1] >= outer[1] && inner[2] <= outer[2] && inner[3] <= outer[3]
    }

    fn overlap(a: [f64; 4], b: [f64; 4]) -> bool {
        a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
    }

    fn area(edges: [f64; 4]) -> f64 {
        (edges[2] - edges[0]) * (edges[3] - edges[1])
    }

    /// Ensure the frames fill exactly the space between the tiles and their content.
    fn assert_frames(tiles: &[(PaneId, Rect)], active: PaneId, thickness: u32) {
        let rects = frame_rects(tiles, active, thickness, COLORS);

        for (pane_id, tile) in tiles {
            let tile_edges = pixel_edges(tile);
            let content = pixel_edges(&tile.inset(thickness));

            let frame: Vec<_> =
                rects.iter().filter(|rect| inside(edges(rect), tile_edges)).collect();

            // The frame of a pane surrounds its content without covering any of it.
            let mut frame_area = 0.;
            for (i, rect) in frame.iter().enumerate() {
                assert!(area(edges(rect)) > 0., "empty {rect:?}");
                assert!(!overlap(edges(rect), content), "{rect:?} covers content of {tile:?}");
                frame_area += area(edges(rect));

                for other in &frame[i + 1..] {
                    assert!(!overlap(edges(rect), edges(other)), "{rect:?} overlaps {other:?}");
                }

                // Only the frame of the active pane is highlighted.
                let color = if *pane_id == active { COLORS.active } else { COLORS.inactive };
                assert_eq!(rect.color, color);
                assert_eq!(rect.alpha, 1.);
                assert_eq!(rect.kind, RectKind::Normal);
            }

            let expected_area = area(tile_edges) - area(content);
            assert_eq!(frame_area, expected_area.max(0.), "frame of {tile:?}");
        }

        // No rectangle reaches into the tile of another pane, so it never covers its content.
        for rect in &rects {
            let containing =
                tiles.iter().filter(|(_, tile)| inside(edges(rect), pixel_edges(tile))).count();
            assert!(containing >= 1, "{rect:?} outside of all tiles");

            for (_, tile) in tiles {
                let content = pixel_edges(&tile.inset(thickness));
                assert!(!overlap(edges(rect), content), "{rect:?} covers content of {tile:?}");
            }
        }
    }

    #[test]
    fn single_pane_has_no_frame() {
        let pane_id = PaneId::next();
        let layout = Layout::new(pane_id);

        // No pixel of a window without splits may change.
        for thickness in [0, 2, 1000] {
            let rects = frame_rects(&layout.tiles(AREA), pane_id, thickness, COLORS);
            assert!(rects.is_empty());
        }

        assert!(frame_rects(&[], pane_id, 2, COLORS).is_empty());
    }

    #[test]
    fn every_pane_has_four_frame_rectangles() {
        let (layout, ids) = layout();
        let tiles = layout.tiles(AREA);

        let rects = frame_rects(&tiles, ids[0], 2, COLORS);
        assert_eq!(rects.len(), 4 * ids.len());

        for (_, tile) in &tiles {
            let inside_tile =
                rects.iter().filter(|rect| inside(edges(rect), pixel_edges(tile))).count();
            assert_eq!(inside_tile, 4);
        }

        assert_frames(&tiles, ids[0], 2);
    }

    #[test]
    fn frame_surrounds_content_of_its_tile() {
        let pane_ids = [PaneId::next(), PaneId::next()];
        let tiles =
            [(pane_ids[0], Rect::new(0, 0, 400, 600)), (pane_ids[1], Rect::new(400, 0, 400, 600))];

        let rects = frame_rects(&tiles, pane_ids[1], 2, COLORS);
        let frame: Vec<_> = rects.iter().map(edges).collect();

        // The content of the first pane is the rectangle from 2x2 to 398x598.
        assert!(frame.contains(&[0., 0., 400., 2.]));
        assert!(frame.contains(&[0., 598., 400., 600.]));
        assert!(frame.contains(&[0., 2., 2., 598.]));
        assert!(frame.contains(&[398., 2., 400., 598.]));

        // The frames of both panes are next to each other.
        assert!(frame.contains(&[400., 2., 402., 598.]));
        assert!(frame.contains(&[798., 2., 800., 598.]));
    }

    #[test]
    fn only_frame_of_active_pane_is_highlighted() {
        let (layout, ids) = layout();
        let tiles = layout.tiles(AREA);

        for active in ids {
            let rects = frame_rects(&tiles, active, 3, COLORS);

            let highlighted: Vec<_> =
                rects.iter().filter(|rect| rect.color == COLORS.active).collect();
            assert_eq!(highlighted.len(), 4);

            // The highlight never leaves the tile of the active pane.
            let active_tile = layout.tile(AREA, active).unwrap();
            for rect in highlighted {
                assert!(inside(edges(rect), pixel_edges(&active_tile)));
            }

            assert_eq!(rects.iter().filter(|rect| rect.color == COLORS.inactive).count(), 12);
            assert_frames(&tiles, active, 3);
        }

        // Without an active pane, nothing is highlighted.
        let rects = frame_rects(&tiles, PaneId::next(), 3, COLORS);
        assert!(rects.iter().all(|rect| rect.color == COLORS.inactive));
    }

    #[test]
    fn frames_fill_space_around_content_for_all_sizes() {
        let (layout, ids) = layout();

        for (width, height) in [(801, 601), (799, 599), (1023, 767), (64, 48), (13, 7)] {
            let tiles = layout.tiles(Rect::new(13, 17, width, height));
            for thickness in [0, 1, 2, 5] {
                assert_frames(&tiles, ids[2], thickness);
            }
        }

        // Without thickness there is no frame.
        assert!(frame_rects(&layout.tiles(AREA), ids[0], 0, COLORS).is_empty());
    }

    #[test]
    fn degenerate_tiles_are_safe() {
        let (layout, ids) = layout();

        let areas = [
            Rect::new(0, 0, 0, 0),
            Rect::new(0, 0, 1, 1),
            Rect::new(7, 9, 1, 0),
            Rect::new(5, 5, 4, 100),
            Rect::new(5, 5, 100, 4),
            Rect::new(0, 0, u32::MAX, u32::MAX),
            Rect::new(u32::MAX, u32::MAX - 1, u32::MAX, u32::MAX),
        ];

        for area in areas {
            let tiles = layout.tiles(area);
            for thickness in [1, 2, 50, u32::MAX] {
                for rect in frame_rects(&tiles, ids[1], thickness, COLORS) {
                    assert!(rect.width > 0. && rect.height > 0., "{rect:?} in {area:?}");
                    assert!(rect.x.is_finite() && rect.y.is_finite());
                    assert!(rect.width.is_finite() && rect.height.is_finite());
                }
            }
        }

        // A frame which doesn't fit is reduced instead of covering the content.
        let tiles = layout.tiles(Rect::new(0, 0, 12, 12));
        assert_frames(&tiles, ids[1], 50);
        assert_frames(&layout.tiles(Rect::new(3, 4, 2, 2)), ids[1], 2);
    }

    #[test]
    fn empty_tiles_have_no_frame() {
        let pane_ids = [PaneId::next(), PaneId::next(), PaneId::next()];
        let tiles = [
            (pane_ids[0], Rect::new(0, 0, 0, 600)),
            (pane_ids[1], Rect::new(0, 0, 800, 0)),
            (pane_ids[2], Rect::new(0, 0, 800, 600)),
        ];

        // Only the tile with pixels is surrounded by a frame.
        for thickness in [1, 2, 50, u32::MAX] {
            let rects = frame_rects(&tiles, pane_ids[0], thickness, COLORS);
            assert_eq!(rects.len(), 4);
            assert!(rects.iter().all(|rect| rect.color == COLORS.inactive));
        }

        let tiles = [tiles[0], tiles[1]];
        assert!(frame_rects(&tiles, pane_ids[0], 2, COLORS).is_empty());
    }

    #[test]
    fn mix_interpolates_every_channel() {
        let black = Rgb::new(0, 0, 0);
        let white = Rgb::new(255, 255, 255);

        assert_eq!(mix(black, white, 0.), black);
        assert_eq!(mix(black, white, 1.), white);

        // Channels are rounded to the closest value.
        assert_eq!(mix(black, white, 0.25), Rgb::new(64, 64, 64));
        assert_eq!(mix(black, white, 0.5), Rgb::new(128, 128, 128));
        assert_eq!(mix(white, black, 0.25), Rgb::new(191, 191, 191));

        // Every channel is mixed on its own.
        let first = Rgb::new(0x18, 0x80, 0xff);
        let second = Rgb::new(0xd8, 0x80, 0x0f);
        assert_eq!(mix(first, second, 0.25), Rgb::new(0x48, 0x80, 0xc3));
        assert_eq!(mix(first, first, 0.25), first);
    }

    #[test]
    fn mix_never_leaves_range_of_its_colors() {
        let first = Rgb::new(10, 200, 0);
        let second = Rgb::new(20, 100, 255);

        assert_eq!(mix(first, second, -1.), first);
        assert_eq!(mix(first, second, 7.), second);
        assert_eq!(mix(first, second, f32::INFINITY), second);
        assert_eq!(mix(first, second, f32::NEG_INFINITY), first);
        assert_eq!(mix(first, second, f32::NAN), first);
    }

    #[test]
    fn frame_colors_are_taken_from_configuration() {
        let mut config = UiConfig::default();
        config.colors.normal.blue = Rgb::new(1, 2, 3);
        config.colors.primary.background = Rgb::new(0, 0, 0);
        config.colors.primary.foreground = Rgb::new(200, 100, 40);

        let colors = FrameColors::new(&config);

        assert_eq!(colors.active, Rgb::new(1, 2, 3));
        assert_eq!(colors.inactive, Rgb::new(50, 25, 10));
    }
}
