//! Layout of the panes inside of a window.
//!
//! The layout is a binary tree, with every split dividing its area between two subtrees and every
//! leaf being a pane. It only deals with pane IDs and pixel rectangles, so it is independent from
//! the terminals, their PTYs and the renderer.

use std::mem;

use crate::pane::PaneId;

/// Minimum number of columns for the panes created by a split.
pub const MIN_PANE_COLUMNS: usize = 10;

/// Minimum number of lines for the panes created by a split.
pub const MIN_PANE_LINES: usize = 3;

/// Share of a split's area which is assigned to its first subtree by default.
const DEFAULT_RATIO: f32 = 0.5;

/// Thickness of the frame around the panes of a split window in logical pixels.
const FRAME_THICKNESS: f64 = 2.;

/// Thickness of the frame around the panes of a split window in physical pixels.
///
/// The frame is at least one pixel thick, so it is visible with every scale factor.
pub fn frame_thickness(scale_factor: f64) -> u32 {
    // The conversion saturates, with invalid factors like NaN being treated as zero.
    let thickness = (FRAME_THICKNESS * scale_factor).round() as u32;

    thickness.max(1)
}

/// Rectangle in pixels, with the origin of its coordinates in the top-left corner of the window.
#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self { x, y, width, height }
    }

    /// Check if the rectangle has no pixels.
    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Check if a pixel is inside of the rectangle.
    pub fn contains(&self, x: u32, y: u32) -> bool {
        x >= self.x && x - self.x < self.width && y >= self.y && y - self.y < self.height
    }

    /// Divide the rectangle between the two tiles of a split.
    ///
    /// The first tile gets `ratio` of the rectangle rounded down, the second one the remainder.
    fn split(&self, direction: SplitDirection, ratio: f32) -> (Self, Self) {
        let length = match direction {
            SplitDirection::Right => self.width,
            SplitDirection::Down => self.height,
        };

        // The conversion saturates, so the first tile is never bigger than the rectangle.
        let first = ((f64::from(length) * f64::from(ratio)) as u32).min(length);
        let second = length - first;

        match direction {
            SplitDirection::Right => {
                let x = self.x.saturating_add(first);
                (Self { width: first, ..*self }, Self { x, width: second, ..*self })
            },
            SplitDirection::Down => {
                let y = self.y.saturating_add(first);
                (Self { height: first, ..*self }, Self { y, height: second, ..*self })
            },
        }
    }

    /// Remove a frame from all sides of the rectangle, leaving at least one pixel.
    pub fn inset(&self, frame: u32) -> Self {
        // Reduce the frame if there is no room for it.
        let frame_x = frame.min(self.width.saturating_sub(1) / 2);
        let frame_y = frame.min(self.height.saturating_sub(1) / 2);

        Self {
            x: self.x.saturating_add(frame_x),
            y: self.y.saturating_add(frame_y),
            width: (self.width - 2 * frame_x).max(1),
            height: (self.height - 2 * frame_y).max(1),
        }
    }
}

/// Direction in which a new pane is placed next to an existing one.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum SplitDirection {
    /// The new pane is placed to the right.
    Right,

    /// The new pane is placed below.
    Down,
}

/// Part of a pane containing a pixel of its window.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum PaneHit {
    /// The pixel belongs to the content of the pane.
    Content(PaneId),

    /// The pixel belongs to the frame around the content of the pane.
    Frame(PaneId),
}

impl SplitDirection {
    /// Direction for splitting a tile along its longer side.
    pub fn for_tile(tile: Rect) -> Self {
        if tile.width > tile.height { Self::Right } else { Self::Down }
    }
}

/// Area and sizes the panes of a window are laid out with.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Geometry {
    /// Area of the window which is covered by its panes.
    pub area: Rect,

    /// Thickness of the frame around the panes of a split window.
    pub frame: u32,

    /// Smallest size for the content of the panes created by a split.
    pub min_size: MinSize,
}

/// Smallest size of a pane's content.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct MinSize {
    pub width: u32,
    pub height: u32,
}

impl MinSize {
    /// Size required for a grid of [`MIN_PANE_COLUMNS`] by [`MIN_PANE_LINES`] with its padding.
    pub fn new(cell_width: f32, cell_height: f32, padding_x: f32, padding_y: f32) -> Self {
        // The conversion saturates, with invalid sizes like NaN being treated as zero.
        let size = |cells: usize, cell_size: f32, padding: f32| {
            (cells as f32 * cell_size.max(0.) + 2. * padding.max(0.)).ceil() as u32
        };

        Self {
            width: size(MIN_PANE_COLUMNS, cell_width, padding_x),
            height: size(MIN_PANE_LINES, cell_height, padding_y),
        }
    }

    /// Check if a tile has room for content of this size inside of its frame.
    fn fits(&self, tile: &Rect, frame: u32) -> bool {
        let frame = frame.saturating_mul(2);
        tile.width >= self.width.saturating_add(frame)
            && tile.height >= self.height.saturating_add(frame)
    }
}

/// Reason for a change to the layout being refused.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum LayoutError {
    /// No pane with this ID is part of the layout.
    Missing,

    /// A pane with this ID is part of the layout already.
    Duplicate,

    /// The last pane can't be removed, since the layout is never empty.
    LastPane,
}

/// Part of the layout's tree.
#[derive(Debug, Clone, PartialEq)]
enum Node {
    Pane(PaneId),
    Split {
        direction: SplitDirection,

        /// Share of the area which is assigned to the first subtree.
        ratio: f32,

        /// Subtree on the left or at the top.
        first: Box<Node>,

        /// Subtree on the right or at the bottom.
        second: Box<Node>,
    },
}

impl Node {
    /// Number of panes in this subtree.
    fn len(&self) -> usize {
        match self {
            Self::Pane(_) => 1,
            Self::Split { first, second, .. } => first.len() + second.len(),
        }
    }

    fn contains(&self, pane_id: PaneId) -> bool {
        match self {
            Self::Pane(id) => *id == pane_id,
            Self::Split { first, second, .. } => {
                first.contains(pane_id) || second.contains(pane_id)
            },
        }
    }

    /// Check if this is the leaf of a specific pane.
    fn is_pane(&self, pane_id: PaneId) -> bool {
        matches!(self, Self::Pane(id) if *id == pane_id)
    }

    /// First pane of this subtree in visual order.
    fn first_pane(&self) -> PaneId {
        match self {
            Self::Pane(id) => *id,
            Self::Split { first, .. } => first.first_pane(),
        }
    }

    /// Last pane of this subtree in visual order.
    fn last_pane(&self) -> PaneId {
        match self {
            Self::Pane(id) => *id,
            Self::Split { second, .. } => second.last_pane(),
        }
    }

    /// Add the panes of this subtree in visual order.
    fn panes(&self, panes: &mut Vec<PaneId>) {
        match self {
            Self::Pane(id) => panes.push(*id),
            Self::Split { first, second, .. } => {
                first.panes(panes);
                second.panes(panes);
            },
        }
    }

    /// Add the tiles of this subtree in visual order.
    fn tiles(&self, area: Rect, tiles: &mut Vec<(PaneId, Rect)>) {
        match self {
            Self::Pane(id) => tiles.push((*id, area)),
            Self::Split { direction, ratio, first, second } => {
                let (first_area, second_area) = area.split(*direction, *ratio);
                first.tiles(first_area, tiles);
                second.tiles(second_area, tiles);
            },
        }
    }

    /// Replace the leaf of the `target` pane with a split of it and the `new` pane.
    ///
    /// Returns `false` if the target isn't part of this subtree.
    fn split(&mut self, target: PaneId, new: PaneId, direction: SplitDirection) -> bool {
        match self {
            Self::Pane(id) if *id == target => {
                *self = Self::Split {
                    direction,
                    ratio: DEFAULT_RATIO,
                    first: Box::new(Self::Pane(target)),
                    second: Box::new(Self::Pane(new)),
                };
                true
            },
            Self::Pane(_) => false,
            Self::Split { first, second, .. } => {
                first.split(target, new, direction) || second.split(target, new, direction)
            },
        }
    }

    /// Pane taking over the focus when a pane of this subtree is removed.
    fn successor(&self, pane_id: PaneId) -> Option<PaneId> {
        match self {
            Self::Pane(_) => None,
            Self::Split { first, second, .. } if first.is_pane(pane_id) => {
                Some(second.first_pane())
            },
            Self::Split { first, second, .. } if second.is_pane(pane_id) => Some(first.last_pane()),
            Self::Split { first, second, .. } => {
                first.successor(pane_id).or_else(|| second.successor(pane_id))
            },
        }
    }

    /// Replace the split of a pane with the subtree it was sharing its area with.
    ///
    /// Returns `false` if the pane isn't part of a split in this subtree.
    fn remove(&mut self, pane_id: PaneId) -> bool {
        let (first, second) = match self {
            Self::Pane(_) => return false,
            Self::Split { first, second, .. } => (first, second),
        };

        let sibling = if first.is_pane(pane_id) {
            second
        } else if second.is_pane(pane_id) {
            first
        } else {
            return first.remove(pane_id) || second.remove(pane_id);
        };

        *self = mem::replace(&mut **sibling, Self::Pane(pane_id));

        true
    }
}

/// Arrangement of the panes of a window.
///
/// There always is at least one pane and no pane is part of the layout more than once.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    root: Node,
}

impl Layout {
    /// Create the layout of a window from its initial pane, which fills the entire window.
    pub fn new(pane_id: PaneId) -> Self {
        Self { root: Node::Pane(pane_id) }
    }

    /// Number of panes, which is never zero.
    pub fn len(&self) -> usize {
        self.root.len()
    }

    /// Check if the window is split into more than one pane.
    pub fn is_split(&self) -> bool {
        matches!(self.root, Node::Split { .. })
    }

    /// Check if a pane is part of the layout.
    pub fn contains(&self, pane_id: PaneId) -> bool {
        self.root.contains(pane_id)
    }

    /// Panes in visual order.
    ///
    /// The order is the one of reading the panes of every split from left to right, or from top
    /// to bottom.
    pub fn panes(&self) -> Vec<PaneId> {
        let mut panes = Vec::new();
        self.root.panes(&mut panes);
        panes
    }

    /// Pane after the supplied one in visual order, wrapping around to the first pane.
    ///
    /// Returns `None` if there is no other pane, or the supplied one is missing.
    pub fn next(&self, pane_id: PaneId) -> Option<PaneId> {
        self.neighbor(pane_id, 1)
    }

    /// Pane before the supplied one in visual order, wrapping around to the last pane.
    ///
    /// Returns `None` if there is no other pane, or the supplied one is missing.
    pub fn previous(&self, pane_id: PaneId) -> Option<PaneId> {
        let panes = self.len();
        self.neighbor(pane_id, panes - 1)
    }

    /// Pane taking over the focus when the supplied one is removed.
    ///
    /// This is the pane next to the removed one in the subtree it shared its area with: The
    /// last pane of that subtree in visual order if it comes before the removed pane, or its
    /// first pane otherwise.
    ///
    /// Returns `None` if there is no other pane, or the supplied one is missing.
    pub fn successor(&self, pane_id: PaneId) -> Option<PaneId> {
        self.root.successor(pane_id)
    }

    /// Check if a pane is big enough for being split.
    ///
    /// Both of the resulting panes must have room for content of the minimum size and the frame
    /// around it, with the window's panes covering `area`.
    ///
    /// This doesn't depend on the new pane, so it can be checked before spawning its shell.
    pub fn can_split(
        &self,
        target: PaneId,
        direction: SplitDirection,
        area: Rect,
        frame: u32,
        min_size: MinSize,
    ) -> bool {
        let (first, second) = match self.tile(area, target) {
            Some(tile) => tile.split(direction, DEFAULT_RATIO),
            None => return false,
        };

        min_size.fits(&first, frame) && min_size.fits(&second, frame)
    }

    /// Place a new pane next to an existing one.
    ///
    /// The area of the `target` pane is divided evenly between both panes, with `new` getting the
    /// half in the supplied direction. Nothing is changed if the split is refused.
    ///
    /// This doesn't ensure a minimum size for the panes, see [`Self::can_split`].
    pub fn split(
        &mut self,
        target: PaneId,
        new: PaneId,
        direction: SplitDirection,
    ) -> Result<(), LayoutError> {
        if self.contains(new) {
            return Err(LayoutError::Duplicate);
        }

        if self.root.split(target, new, direction) { Ok(()) } else { Err(LayoutError::Missing) }
    }

    /// Remove a pane, handing its area to the subtree it was sharing it with.
    ///
    /// Returns the pane which takes over the focus, see [`Self::successor`]. Nothing is changed
    /// if the removal is refused.
    pub fn remove(&mut self, pane_id: PaneId) -> Result<PaneId, LayoutError> {
        if !self.contains(pane_id) {
            return Err(LayoutError::Missing);
        }

        let successor = self.successor(pane_id).ok_or(LayoutError::LastPane)?;
        self.root.remove(pane_id);

        Ok(successor)
    }

    /// Tiles of all panes in visual order.
    ///
    /// The tiles cover `area` without gaps or overlaps. With an odd number of pixels, the pane on
    /// the right or at the bottom of a split gets the extra one. Tiles are empty if the area is
    /// too small for all panes.
    pub fn tiles(&self, area: Rect) -> Vec<(PaneId, Rect)> {
        let mut tiles = Vec::new();
        self.root.tiles(area, &mut tiles);
        tiles
    }

    /// Content rectangles of all panes in visual order.
    ///
    /// With more than one pane, the content of every pane is its tile without a frame of `frame`
    /// pixels on each side. The only pane of a layout has no frame, so its content is the entire
    /// area.
    ///
    /// Every rectangle is at least one pixel wide and high. A frame which doesn't leave room for
    /// that is reduced, and the content of a tile which is still too small reaches beyond it.
    /// That means the content rectangles of an area which is too small for all panes can overlap
    /// each other and exceed the area.
    pub fn rects(&self, area: Rect, frame: u32) -> Vec<(PaneId, Rect)> {
        let mut rects = self.tiles(area);

        let frame = if rects.len() > 1 { frame } else { 0 };
        for (_, rect) in &mut rects {
            *rect = rect.inset(frame);
        }

        rects
    }

    /// Tile of a pane, with the window's panes covering `area`.
    pub fn tile(&self, area: Rect, pane_id: PaneId) -> Option<Rect> {
        self.tiles(area).into_iter().find(|(id, _)| *id == pane_id).map(|(_, tile)| tile)
    }

    /// Content rectangle of a pane, see [`Self::rects`].
    pub fn rect(&self, area: Rect, frame: u32, pane_id: PaneId) -> Option<Rect> {
        self.rects(area, frame).into_iter().find(|(id, _)| *id == pane_id).map(|(_, rect)| rect)
    }

    /// Pane with the tile containing a pixel, with the window's panes covering `area`.
    fn pane_at(&self, area: Rect, x: u32, y: u32) -> Option<PaneId> {
        self.tiles(area)
            .into_iter()
            .find(|(_, tile)| tile.contains(x, y))
            .map(|(pane_id, _)| pane_id)
    }

    /// Part of a pane which contains a pixel, with the window's panes covering `area`.
    ///
    /// The pane is the one with the tile containing the pixel. Every pixel of its tile which
    /// isn't part of its content rectangle belongs to its frame, see [`Self::rects`].
    pub fn hit_test(&self, area: Rect, frame: u32, x: u32, y: u32) -> Option<PaneHit> {
        let pane_id = self.pane_at(area, x, y)?;
        let in_content = self.rect(area, frame, pane_id).is_some_and(|rect| rect.contains(x, y));

        Some(if in_content { PaneHit::Content(pane_id) } else { PaneHit::Frame(pane_id) })
    }

    /// Pane at an offset from the supplied one in visual order, wrapping around.
    fn neighbor(&self, pane_id: PaneId, offset: usize) -> Option<PaneId> {
        let panes = self.panes();
        let index = panes.iter().position(|id| *id == pane_id)?;

        Some(panes[(index + offset) % panes.len()]).filter(|neighbor| *neighbor != pane_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashSet;

    use SplitDirection::{Down, Right};

    const AREA: Rect = Rect { x: 0, y: 0, width: 800, height: 600 };

    /// Create a layout by splitting its initial pane, with the splits referring to panes by index.
    fn split_layout<const N: usize>(
        splits: &[(usize, usize, SplitDirection)],
    ) -> (Layout, [PaneId; N]) {
        let ids = [(); N].map(|_| PaneId::next());

        let mut layout = Layout::new(ids[0]);
        for (target, new, direction) in splits {
            assert_eq!(layout.split(ids[*target], ids[*new], *direction), Ok(()));
        }

        (layout, ids)
    }

    /// Create the following layout, with the panes in visual order being `a`, `c`, `e`, `b`, `d`.
    ///
    /// ```text
    /// +---+---+-------+
    /// | a     |   b   |
    /// +---+---+-------+
    /// | c | e |   d   |
    /// +---+---+-------+
    /// ```
    fn nested_layout() -> (Layout, [PaneId; 5]) {
        split_layout(&[(0, 1, Right), (0, 2, Down), (1, 3, Down), (2, 4, Right)])
    }

    fn tile(tiles: &[(PaneId, Rect)], pane_id: PaneId) -> Rect {
        let matches: Vec<_> = tiles.iter().filter(|(id, _)| *id == pane_id).collect();
        assert_eq!(matches.len(), 1);
        matches[0].1
    }

    fn area_of(rect: &Rect) -> u128 {
        u128::from(rect.width) * u128::from(rect.height)
    }

    /// Coordinates of the first column and line after a rectangle.
    fn end(rect: &Rect) -> (u64, u64) {
        (u64::from(rect.x) + u64::from(rect.width), u64::from(rect.y) + u64::from(rect.height))
    }

    fn overlap(a: &Rect, b: &Rect) -> bool {
        let (a_right, a_bottom) = end(a);
        let (b_right, b_bottom) = end(b);

        area_of(a) != 0
            && area_of(b) != 0
            && u64::from(a.x) < b_right
            && u64::from(b.x) < a_right
            && u64::from(a.y) < b_bottom
            && u64::from(b.y) < a_bottom
    }

    /// Ensure tiles cover an area without gaps or overlaps.
    fn assert_exact_tiling(tiles: &[(PaneId, Rect)], area: Rect) {
        let (right, bottom) = end(&area);

        for (i, (_, tile)) in tiles.iter().enumerate() {
            // Tiles never reach beyond the area.
            let (tile_right, tile_bottom) = end(tile);
            assert!(tile.x >= area.x && tile.y >= area.y, "{tile:?} outside of {area:?}");
            assert!(tile_right <= right && tile_bottom <= bottom, "{tile:?} outside of {area:?}");

            for (_, other) in &tiles[i + 1..] {
                assert!(!overlap(tile, other), "{tile:?} overlaps {other:?}");
            }
        }

        // Without overlaps, tiles as big as the area leave no gaps.
        let covered: u128 = tiles.iter().map(|(_, tile)| area_of(tile)).sum();
        assert_eq!(covered, area_of(&area));
    }

    #[test]
    fn single_pane_fills_area_without_frame() {
        let (layout, [a]) = split_layout(&[]);
        let area = Rect::new(3, 5, 801, 601);

        assert_eq!(layout.len(), 1);
        assert_eq!(layout.tiles(area), [(a, area)]);

        // No pixel of the window may change while there are no splits.
        assert_eq!(layout.rects(area, 0), [(a, area)]);
        assert_eq!(layout.rects(area, 2), [(a, area)]);
        assert_eq!(layout.rects(area, 1000), [(a, area)]);
    }

    #[test]
    fn split_right_divides_width() {
        let (layout, [a, b]) = split_layout(&[(0, 1, Right)]);

        let tiles = layout.tiles(AREA);
        assert_eq!(tiles, [(a, Rect::new(0, 0, 400, 600)), (b, Rect::new(400, 0, 400, 600))]);
        assert_exact_tiling(&tiles, AREA);
    }

    #[test]
    fn split_down_divides_height() {
        let (layout, [a, b]) = split_layout(&[(0, 1, Down)]);

        let tiles = layout.tiles(AREA);
        assert_eq!(tiles, [(a, Rect::new(0, 0, 800, 300)), (b, Rect::new(0, 300, 800, 300))]);
        assert_exact_tiling(&tiles, AREA);
    }

    #[test]
    fn odd_sizes_give_extra_pixel_to_second_pane() {
        let area = Rect::new(10, 20, 801, 601);

        let (layout, [a, b]) = split_layout(&[(0, 1, Right)]);
        let tiles = layout.tiles(area);
        assert_eq!(tiles, [(a, Rect::new(10, 20, 400, 601)), (b, Rect::new(410, 20, 401, 601))]);
        assert_exact_tiling(&tiles, area);

        let (layout, [a, b]) = split_layout(&[(0, 1, Down)]);
        let tiles = layout.tiles(area);
        assert_eq!(tiles, [(a, Rect::new(10, 20, 801, 300)), (b, Rect::new(10, 320, 801, 301))]);
        assert_exact_tiling(&tiles, area);
    }

    #[test]
    fn nested_splits_tile_area_exactly() {
        let (layout, [a, b, c, d, e]) = nested_layout();

        let tiles = layout.tiles(AREA);
        let expected = [
            (a, Rect::new(0, 0, 400, 300)),
            (c, Rect::new(0, 300, 200, 300)),
            (e, Rect::new(200, 300, 200, 300)),
            (b, Rect::new(400, 0, 400, 300)),
            (d, Rect::new(400, 300, 400, 300)),
        ];
        assert_eq!(tiles, expected);
        assert_exact_tiling(&tiles, AREA);

        // Sizes which can't be divided evenly at any level, with an origin inside of the window.
        for (width, height) in [(801, 601), (799, 599), (1023, 767), (7, 5), (3, 3)] {
            let area = Rect::new(13, 17, width, height);
            let tiles = layout.tiles(area);
            assert_eq!(tiles.len(), 5);
            assert_exact_tiling(&tiles, area);
        }
    }

    #[test]
    fn deep_splits_tile_area_exactly() {
        // Keep splitting the pane created last, alternating the direction.
        let ids: Vec<_> = (0..12).map(|_| PaneId::next()).collect();
        let mut layout = Layout::new(ids[0]);
        for (i, pair) in ids.windows(2).enumerate() {
            let direction = if i % 2 == 0 { Right } else { Down };
            assert_eq!(layout.split(pair[0], pair[1], direction), Ok(()));
        }

        for (width, height) in [(1920, 1080), (1919, 1079), (333, 77), (12, 12)] {
            let area = Rect::new(1, 2, width, height);
            let tiles = layout.tiles(area);
            assert_eq!(tiles.len(), ids.len());
            assert_exact_tiling(&tiles, area);
        }
    }

    #[test]
    fn frame_is_removed_from_every_tile_of_split_layout() {
        let (layout, [a, b]) = split_layout(&[(0, 1, Right)]);

        let rects = layout.rects(AREA, 2);
        assert_eq!(rects, [(a, Rect::new(2, 2, 396, 596)), (b, Rect::new(402, 2, 396, 596))]);

        // Without a frame the content is the entire tile.
        assert_eq!(layout.rects(AREA, 0), layout.tiles(AREA));
    }

    #[test]
    fn content_stays_inside_of_its_tile() {
        let (layout, _) = nested_layout();

        for frame in [0, 1, 2, 5] {
            let tiles = layout.tiles(AREA);
            let rects = layout.rects(AREA, frame);
            assert_eq!(tiles.len(), 5);
            assert_eq!(rects.len(), tiles.len());

            for ((tile_id, tile), (rect_id, rect)) in tiles.iter().zip(&rects) {
                assert_eq!(tile_id, rect_id);

                // No terminal may ever draw into the frame of a pane.
                assert_eq!(rect.x, tile.x + frame);
                assert_eq!(rect.y, tile.y + frame);
                assert_eq!(rect.width, tile.width - 2 * frame);
                assert_eq!(rect.height, tile.height - 2 * frame);
            }
        }
    }

    #[test]
    fn frame_disappears_with_last_split() {
        let (mut layout, [a, b]) = split_layout(&[(0, 1, Down)]);
        assert_eq!(tile(&layout.rects(AREA, 3), a), Rect::new(3, 3, 794, 294));

        assert_eq!(layout.remove(b), Ok(a));

        assert_eq!(layout.rects(AREA, 3), [(a, AREA)]);
    }

    #[test]
    fn panes_are_listed_in_visual_order() {
        let (layout, [a, b, c, d, e]) = nested_layout();

        assert_eq!(layout.len(), 5);
        assert_eq!(layout.panes(), [a, c, e, b, d]);

        let tile_order: Vec<_> = layout.tiles(AREA).into_iter().map(|(id, _)| id).collect();
        assert_eq!(tile_order, [a, c, e, b, d]);

        let rect_order: Vec<_> = layout.rects(AREA, 1).into_iter().map(|(id, _)| id).collect();
        assert_eq!(rect_order, [a, c, e, b, d]);
    }

    #[test]
    fn new_pane_follows_its_target_in_visual_order() {
        let (mut layout, [a, b, c]) = split_layout(&[(0, 1, Right)]);

        // The first pane stays in the top-left corner, no matter how often it is split.
        assert_eq!(layout.split(a, c, Right), Ok(()));
        assert_eq!(layout.panes(), [a, c, b]);

        let tiles = layout.tiles(AREA);
        let expected = [
            (a, Rect::new(0, 0, 200, 600)),
            (c, Rect::new(200, 0, 200, 600)),
            (b, Rect::new(400, 0, 400, 600)),
        ];
        assert_eq!(tiles, expected);
    }

    #[test]
    fn next_and_previous_wrap_around_in_visual_order() {
        let (layout, [a, b, c, d, e]) = nested_layout();
        let order = [a, c, e, b, d];

        for (i, pane_id) in order.iter().enumerate() {
            assert_eq!(layout.next(*pane_id), Some(order[(i + 1) % order.len()]));
            assert_eq!(layout.previous(*pane_id), Some(order[(i + order.len() - 1) % order.len()]));
        }

        assert_eq!(layout.next(d), Some(a));
        assert_eq!(layout.previous(a), Some(d));
    }

    #[test]
    fn navigation_requires_another_pane() {
        let (layout, [a]) = split_layout(&[]);
        assert_eq!(layout.next(a), None);
        assert_eq!(layout.previous(a), None);
        assert_eq!(layout.successor(a), None);

        // Missing panes have no neighbors.
        let (layout, _) = nested_layout();
        let missing = PaneId::next();
        assert_eq!(layout.next(missing), None);
        assert_eq!(layout.previous(missing), None);
        assert_eq!(layout.successor(missing), None);
    }

    #[test]
    fn two_panes_toggle_in_both_directions() {
        let (layout, [a, b]) = split_layout(&[(0, 1, Down)]);

        assert_eq!(layout.next(a), Some(b));
        assert_eq!(layout.previous(a), Some(b));
        assert_eq!(layout.next(b), Some(a));
        assert_eq!(layout.previous(b), Some(a));
    }

    #[test]
    fn contains_only_panes_of_layout() {
        let (layout, ids) = nested_layout();

        for pane_id in ids {
            assert!(layout.contains(pane_id));
        }
        assert!(!layout.contains(PaneId::next()));
    }

    #[test]
    fn remove_first_pane_focuses_start_of_sibling() {
        let (mut layout, [a, b, c, d, e]) = nested_layout();

        // The sibling of `a` is the split of `c` and `e` below it.
        assert_eq!(layout.successor(a), Some(c));
        assert_eq!(layout.remove(a), Ok(c));

        assert_eq!(layout.panes(), [c, e, b, d]);
        assert!(!layout.contains(a));

        // The sibling takes over the area.
        let tiles = layout.tiles(AREA);
        assert_eq!(tile(&tiles, c), Rect::new(0, 0, 200, 600));
        assert_eq!(tile(&tiles, e), Rect::new(200, 0, 200, 600));
        assert_exact_tiling(&tiles, AREA);
    }

    #[test]
    fn remove_middle_pane_focuses_its_sibling() {
        let (mut layout, [a, b, c, d, e]) = nested_layout();

        assert_eq!(layout.successor(e), Some(c));
        assert_eq!(layout.remove(e), Ok(c));

        assert_eq!(layout.panes(), [a, c, b, d]);
        let tiles = layout.tiles(AREA);
        assert_eq!(tile(&tiles, c), Rect::new(0, 300, 400, 300));
        assert_exact_tiling(&tiles, AREA);
    }

    #[test]
    fn remove_last_pane_focuses_its_sibling() {
        let (mut layout, [a, b, c, d, e]) = nested_layout();

        assert_eq!(layout.successor(d), Some(b));
        assert_eq!(layout.remove(d), Ok(b));

        assert_eq!(layout.panes(), [a, c, e, b]);
        let tiles = layout.tiles(AREA);
        assert_eq!(tile(&tiles, b), Rect::new(400, 0, 400, 600));
        assert_exact_tiling(&tiles, AREA);
    }

    #[test]
    fn remove_second_subtree_pane_focuses_end_of_sibling() {
        let (mut layout, [a, b, c, e]) =
            split_layout(&[(0, 1, Right), (0, 2, Down), (2, 3, Right)]);
        assert_eq!(layout.panes(), [a, c, e, b]);

        // The sibling of `b` is everything on its left, with `e` being the pane before it.
        assert_eq!(layout.successor(b), Some(e));
        assert_eq!(layout.remove(b), Ok(e));

        assert_eq!(layout.panes(), [a, c, e]);
        let tiles = layout.tiles(AREA);
        let expected = [
            (a, Rect::new(0, 0, 800, 300)),
            (c, Rect::new(0, 300, 400, 300)),
            (e, Rect::new(400, 300, 400, 300)),
        ];
        assert_eq!(tiles, expected);
    }

    #[test]
    fn remove_child_of_root_leaves_sibling_as_root() {
        let (mut layout, [a, b, c]) = split_layout(&[(0, 1, Right), (1, 2, Down)]);

        assert_eq!(layout.remove(a), Ok(b));

        assert_eq!(layout.panes(), [b, c]);
        let tiles = layout.tiles(AREA);
        assert_eq!(tiles, [(b, Rect::new(0, 0, 800, 300)), (c, Rect::new(0, 300, 800, 300))]);

        assert_eq!(layout.remove(c), Ok(b));
        assert_eq!(layout, Layout::new(b));
    }

    #[test]
    fn successor_is_pane_focused_by_removal() {
        let (layout, ids) = nested_layout();

        for pane_id in ids {
            let mut layout = layout.clone();

            let successor = layout.successor(pane_id).unwrap();
            assert_ne!(successor, pane_id);

            assert_eq!(layout.remove(pane_id), Ok(successor));
            assert!(layout.contains(successor));
            assert_eq!(layout.len(), ids.len() - 1);
        }
    }

    #[test]
    fn remove_down_to_last_pane() {
        let (mut layout, ids) = nested_layout();

        for pane_id in &ids[..4] {
            assert!(layout.remove(*pane_id).is_ok());
            assert_exact_tiling(&layout.tiles(AREA), AREA);
        }

        assert_eq!(layout, Layout::new(ids[4]));
        assert_eq!(layout.tiles(AREA), [(ids[4], AREA)]);
    }

    #[test]
    fn remove_keeps_last_pane() {
        let (mut layout, [a]) = split_layout(&[]);

        assert_eq!(layout.remove(a), Err(LayoutError::LastPane));

        assert_eq!(layout, Layout::new(a));
        assert_eq!(layout.len(), 1);
    }

    #[test]
    fn remove_missing_pane_changes_nothing() {
        let (mut layout, _) = nested_layout();
        let unchanged = layout.clone();

        assert_eq!(layout.remove(PaneId::next()), Err(LayoutError::Missing));
        assert_eq!(layout, unchanged);

        // A missing pane is reported as such, even if it couldn't be removed anyway.
        let (mut layout, [a]) = split_layout(&[]);
        assert_eq!(layout.remove(PaneId::next()), Err(LayoutError::Missing));
        assert_eq!(layout, Layout::new(a));
    }

    #[test]
    fn split_of_missing_pane_changes_nothing() {
        let (mut layout, _) = nested_layout();
        let unchanged = layout.clone();

        let result = layout.split(PaneId::next(), PaneId::next(), Right);

        assert_eq!(result, Err(LayoutError::Missing));
        assert_eq!(layout, unchanged);
    }

    #[test]
    fn pane_ids_are_never_duplicated() {
        let (mut layout, [a, b, c, ..]) = nested_layout();
        let unchanged = layout.clone();

        assert_eq!(layout.split(a, b, Right), Err(LayoutError::Duplicate));
        assert_eq!(layout.split(c, c, Down), Err(LayoutError::Duplicate));
        assert_eq!(layout, unchanged);

        // Removed panes can be added again.
        assert!(layout.remove(b).is_ok());
        assert_eq!(layout.split(a, b, Down), Ok(()));

        let panes = layout.panes();
        let unique: HashSet<_> = panes.iter().collect();
        assert_eq!(unique.len(), panes.len());
        assert_eq!(panes.len(), layout.len());
    }

    #[test]
    fn min_size_covers_minimum_grid_with_padding() {
        let min_size = MinSize::new(9., 18., 5., 3.);

        assert_eq!(min_size.width, MIN_PANE_COLUMNS as u32 * 9 + 2 * 5);
        assert_eq!(min_size.height, MIN_PANE_LINES as u32 * 18 + 2 * 3);

        // Fractions are rounded up, while invalid sizes are never negative.
        assert_eq!(MinSize::new(0.5, 0.5, 0.25, 0.25), MinSize { width: 6, height: 2 });
        assert_eq!(MinSize::new(-1., f32::NAN, -5., f32::NAN), MinSize { width: 0, height: 0 });

        let max_size = MinSize { width: u32::MAX, height: u32::MAX };
        assert_eq!(MinSize::new(f32::MAX, f32::INFINITY, 1., 1.), max_size);
    }

    #[test]
    fn split_requires_room_for_both_panes() {
        let (layout, [a]) = split_layout(&[]);
        let frame = 2;
        let min_size = MinSize { width: 100, height: 60 };

        // Both panes get a frame as soon as there is a split.
        let min_width = 2 * (100 + 2 * frame);
        let min_height = 60 + 2 * frame;

        let area = Rect::new(0, 0, min_width, min_height);
        assert!(layout.can_split(a, Right, area, frame, min_size));

        // The first pane is the one which doesn't get the extra pixel.
        let area = Rect::new(0, 0, min_width + 1, min_height);
        assert!(layout.can_split(a, Right, area, frame, min_size));

        let area = Rect::new(0, 0, min_width - 1, min_height);
        assert!(!layout.can_split(a, Right, area, frame, min_size));

        let area = Rect::new(0, 0, min_width, min_height - 1);
        assert!(!layout.can_split(a, Right, area, frame, min_size));

        // The other dimension has to be divided when splitting downwards.
        let area = Rect::new(0, 0, min_width, min_height);
        assert!(!layout.can_split(a, Down, area, frame, min_size));

        let area = Rect::new(0, 0, 100 + 2 * frame, 2 * min_height);
        assert!(layout.can_split(a, Down, area, frame, min_size));

        let area = Rect::new(0, 0, 100 + 2 * frame, 2 * min_height - 1);
        assert!(!layout.can_split(a, Down, area, frame, min_size));
    }

    #[test]
    fn split_room_depends_on_tile_of_target() {
        let (layout, [a, b, c]) = split_layout(&[(0, 1, Right), (1, 2, Down)]);
        let min_size = MinSize { width: 100, height: 100 };

        // The tile of `a` is 400x600, while `b` and `c` are 400x300.
        assert!(layout.can_split(a, Down, AREA, 0, min_size));
        assert!(layout.can_split(a, Right, AREA, 0, min_size));
        assert!(layout.can_split(b, Right, AREA, 0, min_size));
        assert!(layout.can_split(c, Down, AREA, 0, min_size));

        let min_size = MinSize { width: 100, height: 200 };
        assert!(layout.can_split(a, Down, AREA, 0, min_size));
        assert!(!layout.can_split(b, Down, AREA, 0, min_size));
        assert!(!layout.can_split(c, Down, AREA, 0, min_size));

        let min_size = MinSize { width: 1, height: 1 };
        assert!(!layout.can_split(PaneId::next(), Right, AREA, 0, min_size));
    }

    #[test]
    fn split_room_is_never_found_by_overflow() {
        let (layout, [a]) = split_layout(&[]);
        let area = Rect::new(0, 0, u32::MAX, u32::MAX);

        assert!(layout.can_split(a, Right, area, 2, MinSize { width: 100, height: 100 }));
        assert!(!layout.can_split(a, Right, area, 2, MinSize { width: u32::MAX, height: 1 }));
        assert!(!layout.can_split(a, Down, area, u32::MAX, MinSize { width: 1, height: 1 }));
    }

    #[test]
    fn refused_split_check_leaves_layout_unchanged() {
        let (layout, [a, ..]) = nested_layout();
        let unchanged = layout.clone();

        let min_size = MinSize { width: 100, height: 100 };
        assert!(!layout.can_split(a, Right, Rect::new(0, 0, 10, 10), 2, min_size));

        assert_eq!(layout, unchanged);
        assert_eq!(layout.len(), 5);
    }

    #[test]
    fn tiny_areas_never_produce_empty_content() {
        let (layout, _) = nested_layout();

        let areas = [
            Rect::new(0, 0, 0, 0),
            Rect::new(0, 0, 1, 1),
            Rect::new(7, 9, 1, 0),
            Rect::new(7, 9, 0, 1),
            Rect::new(0, 0, 3, 3),
            Rect::new(5, 5, 4, 100),
            Rect::new(5, 5, 100, 4),
        ];

        for area in areas {
            for frame in [0, 1, 2, 50, u32::MAX] {
                let rects = layout.rects(area, frame);
                assert_eq!(rects.len(), 5);

                for (_, rect) in rects {
                    assert!(rect.width >= 1 && rect.height >= 1, "{rect:?} in {area:?}");

                    // The content never starts outside of its window.
                    assert!(rect.x >= area.x && rect.y >= area.y, "{rect:?} in {area:?}");
                }

                assert_exact_tiling(&layout.tiles(area), area);
            }
        }
    }

    #[test]
    fn rectangle_without_width_or_height_is_empty() {
        assert!(Rect::new(0, 0, 0, 0).is_empty());
        assert!(Rect::new(7, 9, 0, 5).is_empty());
        assert!(Rect::new(7, 9, 5, 0).is_empty());
        assert!(Rect::new(u32::MAX, u32::MAX, 0, u32::MAX).is_empty());

        assert!(!Rect::new(0, 0, 1, 1).is_empty());
        assert!(!Rect::new(7, 9, u32::MAX, 1).is_empty());
    }

    #[test]
    fn content_only_reaches_beyond_empty_tiles() {
        let (layout, _) = nested_layout();

        for (width, height) in (0..12).flat_map(|width| (0..12).map(move |height| (width, height)))
        {
            let area = Rect::new(3, 4, width, height);
            let tiles = layout.tiles(area);

            for frame in [0, 1, 2, 5] {
                let rects = layout.rects(area, frame);

                let mut drawn = Vec::new();
                for ((_, tile), (_, rect)) in tiles.iter().zip(&rects) {
                    // The content of an empty tile is the only one without pixels of its own.
                    let (rect_end, tile_end) = (end(rect), end(tile));
                    let inside = rect.x >= tile.x
                        && rect.y >= tile.y
                        && rect_end.0 <= tile_end.0
                        && rect_end.1 <= tile_end.1;
                    assert_eq!(inside, !tile.is_empty(), "{rect:?} in {tile:?} of {area:?}");

                    if !tile.is_empty() {
                        drawn.push(*rect);
                    }
                }

                // Without the panes of empty tiles, no pane is drawn over another one.
                for (i, rect) in drawn.iter().enumerate() {
                    for other in &drawn[i + 1..] {
                        assert!(!overlap(rect, other), "{rect:?} overlaps {other:?} in {area:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn tiny_area_of_single_pane_is_never_empty() {
        let (layout, [a]) = split_layout(&[]);

        assert_eq!(layout.rects(Rect::new(4, 6, 0, 0), 2), [(a, Rect::new(4, 6, 1, 1))]);
        assert_eq!(layout.rects(Rect::new(4, 6, 0, 9), 2), [(a, Rect::new(4, 6, 1, 9))]);
        assert_eq!(layout.rects(Rect::new(4, 6, 1, 1), 2), [(a, Rect::new(4, 6, 1, 1))]);
    }

    #[test]
    fn frame_is_reduced_for_tiles_which_are_too_small() {
        let (layout, [a, b]) = split_layout(&[(0, 1, Right)]);

        // Tiles of 5x4 pixels only have room for a frame of 2 by 1 pixels.
        let rects = layout.rects(Rect::new(0, 0, 10, 4), 3);
        assert_eq!(rects, [(a, Rect::new(2, 1, 1, 2)), (b, Rect::new(7, 1, 1, 2))]);

        // An empty tile still has content, which reaches beyond it.
        let rects = layout.rects(Rect::new(0, 0, 1, 1), 3);
        assert_eq!(rects, [(a, Rect::new(0, 0, 1, 1)), (b, Rect::new(0, 0, 1, 1))]);
    }

    #[test]
    fn huge_areas_never_overflow() {
        let (layout, _) = nested_layout();

        let area = Rect::new(0, 0, u32::MAX, u32::MAX);
        let tiles = layout.tiles(area);
        assert_exact_tiling(&tiles, area);

        for (_, rect) in layout.rects(area, u32::MAX) {
            assert!(rect.width >= 1 && rect.height >= 1);
        }

        // An area reaching beyond the largest coordinate is cut off instead of wrapping around.
        let area = Rect::new(u32::MAX, u32::MAX - 1, u32::MAX, u32::MAX);
        for frame in [0, 2, u32::MAX] {
            let rects = layout.rects(area, frame);
            assert_eq!(rects.len(), 5);
            for (_, rect) in rects {
                assert!(rect.width >= 1 && rect.height >= 1);
                assert!(rect.x >= area.x && rect.y >= area.y);
            }
        }
        assert!(layout.pane_at(area, u32::MAX, u32::MAX).is_some());
    }

    #[test]
    fn frame_thickness_follows_scale_factor() {
        assert_eq!(frame_thickness(1.), 2);
        assert_eq!(frame_thickness(2.), 4);
        assert_eq!(frame_thickness(3.), 6);

        // Fractional scale factors are rounded to full pixels.
        assert_eq!(frame_thickness(1.5), 3);
        assert_eq!(frame_thickness(1.2), 2);
        assert_eq!(frame_thickness(1.25), 3);
        assert_eq!(frame_thickness(0.7), 1);
    }

    #[test]
    fn frame_is_never_invisible() {
        assert_eq!(frame_thickness(0.2), 1);
        assert_eq!(frame_thickness(0.), 1);

        // Invalid scale factors neither panic nor remove the frame.
        assert_eq!(frame_thickness(-3.), 1);
        assert_eq!(frame_thickness(f64::NAN), 1);
        assert_eq!(frame_thickness(f64::NEG_INFINITY), 1);
        assert_eq!(frame_thickness(f64::INFINITY), u32::MAX);
    }

    #[test]
    fn automatic_split_divides_longer_side() {
        assert_eq!(SplitDirection::for_tile(Rect::new(0, 0, 800, 600)), Right);
        assert_eq!(SplitDirection::for_tile(Rect::new(7, 9, 601, 600)), Right);

        assert_eq!(SplitDirection::for_tile(Rect::new(0, 0, 600, 800)), Down);
        assert_eq!(SplitDirection::for_tile(Rect::new(7, 9, 600, 601)), Down);

        // Squares are split downwards.
        assert_eq!(SplitDirection::for_tile(Rect::new(0, 0, 600, 600)), Down);
        assert_eq!(SplitDirection::for_tile(Rect::new(0, 0, 0, 0)), Down);
    }

    #[test]
    fn tile_and_rect_of_single_pane_match_listing() {
        let (layout, ids) = nested_layout();
        let area = Rect::new(13, 17, 801, 601);

        let tiles = layout.tiles(area);
        let rects = layout.rects(area, 3);
        for pane_id in ids {
            assert_eq!(layout.tile(area, pane_id), Some(tile(&tiles, pane_id)));
            assert_eq!(layout.rect(area, 3, pane_id), Some(tile(&rects, pane_id)));
        }

        let missing = PaneId::next();
        assert_eq!(layout.tile(area, missing), None);
        assert_eq!(layout.rect(area, 3, missing), None);

        // The only pane of a layout has no frame.
        let (layout, [a]) = split_layout(&[]);
        assert_eq!(layout.rect(area, 3, a), Some(area));
    }

    #[test]
    fn layout_is_only_split_with_more_than_one_pane() {
        let (mut layout, [a, b]) = split_layout(&[(0, 1, Right)]);
        assert!(layout.is_split());

        assert_eq!(layout.remove(b), Ok(a));
        assert!(!layout.is_split());
    }

    #[test]
    fn rect_contains_only_its_own_pixels() {
        let rect = Rect::new(10, 20, 30, 40);

        assert!(rect.contains(10, 20));
        assert!(rect.contains(39, 59));
        assert!(rect.contains(25, 40));

        // The right and bottom edges belong to the next rectangle.
        assert!(!rect.contains(40, 20));
        assert!(!rect.contains(10, 60));
        assert!(!rect.contains(9, 20));
        assert!(!rect.contains(10, 19));

        assert!(!Rect::new(10, 20, 0, 40).contains(10, 20));
        assert!(!Rect::new(10, 20, 30, 0).contains(10, 20));

        // The last pixel is contained without overflowing.
        assert!(Rect::new(u32::MAX - 1, u32::MAX - 1, 5, 5).contains(u32::MAX, u32::MAX));
    }

    #[test]
    fn pane_at_finds_tile_of_pixel() {
        let (layout, [a, b, c, d, e]) = nested_layout();
        let area = Rect::new(100, 50, 800, 600);

        // The frame of a pane is part of its tile.
        assert_eq!(layout.pane_at(area, 100, 50), Some(a));
        assert_eq!(layout.pane_at(area, 499, 349), Some(a));
        assert_eq!(layout.pane_at(area, 500, 349), Some(b));
        assert_eq!(layout.pane_at(area, 499, 350), Some(e));
        assert_eq!(layout.pane_at(area, 299, 350), Some(c));
        assert_eq!(layout.pane_at(area, 300, 649), Some(e));
        assert_eq!(layout.pane_at(area, 899, 649), Some(d));

        // Pixels outside of the area belong to no pane.
        assert_eq!(layout.pane_at(area, 99, 50), None);
        assert_eq!(layout.pane_at(area, 100, 49), None);
        assert_eq!(layout.pane_at(area, 900, 50), None);
        assert_eq!(layout.pane_at(area, 100, 650), None);
        assert_eq!(layout.pane_at(area, 0, 0), None);
    }

    #[test]
    fn hit_test_tells_content_from_frame() {
        let (layout, [a, b, c, d, e]) = nested_layout();
        let area = Rect::new(100, 50, 800, 600);

        // The content of the first pane is the rectangle from 102x52 to 497x347.
        assert_eq!(layout.hit_test(area, 2, 102, 52), Some(PaneHit::Content(a)));
        assert_eq!(layout.hit_test(area, 2, 300, 200), Some(PaneHit::Content(a)));
        assert_eq!(layout.hit_test(area, 2, 497, 347), Some(PaneHit::Content(a)));

        // Every other pixel of its tile is part of its frame.
        assert_eq!(layout.hit_test(area, 2, 100, 50), Some(PaneHit::Frame(a)));
        assert_eq!(layout.hit_test(area, 2, 101, 200), Some(PaneHit::Frame(a)));
        assert_eq!(layout.hit_test(area, 2, 300, 51), Some(PaneHit::Frame(a)));
        assert_eq!(layout.hit_test(area, 2, 498, 200), Some(PaneHit::Frame(a)));
        assert_eq!(layout.hit_test(area, 2, 499, 349), Some(PaneHit::Frame(a)));
        assert_eq!(layout.hit_test(area, 2, 300, 348), Some(PaneHit::Frame(a)));

        // The frames of neighboring panes meet at the edge which is shared by their tiles.
        assert_eq!(layout.hit_test(area, 2, 500, 200), Some(PaneHit::Frame(b)));
        assert_eq!(layout.hit_test(area, 2, 501, 200), Some(PaneHit::Frame(b)));
        assert_eq!(layout.hit_test(area, 2, 502, 200), Some(PaneHit::Content(b)));
        assert_eq!(layout.hit_test(area, 2, 200, 350), Some(PaneHit::Frame(c)));
        assert_eq!(layout.hit_test(area, 2, 200, 352), Some(PaneHit::Content(c)));
        assert_eq!(layout.hit_test(area, 2, 299, 400), Some(PaneHit::Frame(c)));
        assert_eq!(layout.hit_test(area, 2, 300, 400), Some(PaneHit::Frame(e)));
        assert_eq!(layout.hit_test(area, 2, 302, 400), Some(PaneHit::Content(e)));
        assert_eq!(layout.hit_test(area, 2, 897, 647), Some(PaneHit::Content(d)));
        assert_eq!(layout.hit_test(area, 2, 899, 649), Some(PaneHit::Frame(d)));

        // Pixels outside of the area belong to no pane.
        assert_eq!(layout.hit_test(area, 2, 99, 50), None);
        assert_eq!(layout.hit_test(area, 2, 100, 49), None);
        assert_eq!(layout.hit_test(area, 2, 900, 50), None);
        assert_eq!(layout.hit_test(area, 2, 100, 650), None);
        assert_eq!(layout.hit_test(area, 2, 0, 0), None);
        assert_eq!(layout.hit_test(area, 2, u32::MAX, u32::MAX), None);

        // Panes without a frame only have content.
        assert_eq!(layout.hit_test(area, 0, 100, 50), Some(PaneHit::Content(a)));
        assert_eq!(layout.hit_test(area, 0, 500, 349), Some(PaneHit::Content(b)));
    }

    #[test]
    fn hit_test_of_single_pane_is_always_its_content() {
        let (layout, [a]) = split_layout(&[]);
        let area = Rect::new(100, 50, 800, 600);

        // The only pane of a window has no frame.
        for (x, y) in [(100, 50), (101, 51), (500, 300), (899, 649)] {
            assert_eq!(layout.hit_test(area, 2, x, y), Some(PaneHit::Content(a)));
        }
        assert_eq!(layout.hit_test(area, 2, 99, 50), None);
        assert_eq!(layout.hit_test(area, 2, 900, 649), None);

        // A window of a single pixel still has its pane.
        let area = Rect::new(0, 0, 1, 1);
        assert_eq!(layout.hit_test(area, 2, 0, 0), Some(PaneHit::Content(a)));
        assert_eq!(layout.hit_test(area, 2, 1, 0), None);
        assert_eq!(layout.hit_test(Rect::new(0, 0, 0, 0), 2, 0, 0), None);
    }

    #[test]
    fn hit_test_is_total_for_tiny_areas() {
        let (layout, _) = nested_layout();

        for (width, height) in (0..12).flat_map(|width| (0..12).map(move |height| (width, height)))
        {
            let area = Rect::new(3, 4, width, height);
            let tiles = layout.tiles(area);

            for frame in [0, 1, 2, 5] {
                let rects = layout.rects(area, frame);

                for (x, y) in (0..20).flat_map(|x| (0..20).map(move |y| (x, y))) {
                    // The pane is always the one with the tile of the pixel, even if the
                    // content of another pane reaches beyond its empty tile.
                    let expected = layout.pane_at(area, x, y).map(|pane_id| {
                        assert!(tile(&tiles, pane_id).contains(x, y), "{x}x{y} in {area:?}");

                        if tile(&rects, pane_id).contains(x, y) {
                            PaneHit::Content(pane_id)
                        } else {
                            PaneHit::Frame(pane_id)
                        }
                    });

                    let hit = layout.hit_test(area, frame, x, y);
                    assert_eq!(hit, expected, "{x}x{y} in {area:?} with frame {frame}");
                    assert_eq!(hit.is_some(), area.contains(x, y));
                }
            }
        }

        // A window of a single pixel belongs to the pane with the only tile which isn't empty.
        let area = Rect::new(0, 0, 1, 1);
        let owner = layout.pane_at(area, 0, 0).unwrap();
        assert_eq!(layout.hit_test(area, 2, 0, 0), Some(PaneHit::Content(owner)));
    }

    #[test]
    fn every_pixel_belongs_to_exactly_one_tile() {
        let (layout, _) = nested_layout();
        let area = Rect::new(3, 4, 37, 23);
        let tiles = layout.tiles(area);

        for x in 0..45 {
            for y in 0..30 {
                let containing: Vec<_> = tiles
                    .iter()
                    .filter(|(_, tile)| tile.contains(x, y))
                    .map(|(id, _)| *id)
                    .collect();

                if area.contains(x, y) {
                    assert_eq!(containing.len(), 1, "pixel {x}x{y}");
                    assert_eq!(layout.pane_at(area, x, y), Some(containing[0]));
                } else {
                    assert_eq!(containing, []);
                    assert_eq!(layout.pane_at(area, x, y), None);
                }
            }
        }
    }
}
