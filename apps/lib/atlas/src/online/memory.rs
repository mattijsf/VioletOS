//! Projected geometry belongs to a single map origin and pinned source revision.
//! Visible pieces stay live. The recent list uses only the space they leave.
use super::{Ground, Point, Tile};
use std::{collections::VecDeque, mem::size_of, sync::Arc};

const DETAIL_CACHE: usize = 12 << 20;
const RECENT: usize = 32;

struct Part {
    tile: Tile,
    ground: Arc<Ground>,
    cost: usize,
}

impl Part {
    fn new(tile: Tile, mut ground: Ground) -> Self {
        let mut cost = size_of::<Part>() + size_of::<Ground>();
        for list in [
            &mut ground.land,
            &mut ground.roads,
            &mut ground.buildings,
            &mut ground.water,
            &mut ground.streams,
            &mut ground.rail,
        ] {
            list.shrink_to_fit();
            cost += list.capacity() * size_of::<crate::ground::Feature>();
            for f in list {
                cost += f.points.capacity() * size_of::<(f32, f32)>() + f.name.capacity();
            }
        }
        Self {
            tile,
            ground: Arc::new(ground),
            cost,
        }
    }
}

#[derive(Default)]
pub(super) struct Memory {
    origin: Option<Point>,
    active: Vec<Part>,
    recent: VecDeque<Part>,
    bytes: usize,
}

impl Memory {
    // The source pins its revision for the lifetime of this cache.
    pub(super) fn select(&mut self, origin: Point, tiles: &[Tile]) -> Vec<Tile> {
        if self.origin != Some(origin) {
            *self = Self {
                origin: Some(origin),
                ..Self::default()
            };
        }
        self.recent.extend(self.active.drain(..));
        let mut missing = Vec::new();
        for &tile in tiles {
            if let Some(i) = self.recent.iter().position(|p| p.tile == tile) {
                self.active.push(self.recent.remove(i).unwrap());
            } else {
                missing.push(tile);
            }
        }
        self.trim();
        missing
    }

    pub(super) fn contains(&self, tile: Tile) -> bool {
        self.active
            .iter()
            .chain(&self.recent)
            .any(|p| p.tile == tile)
    }

    pub(super) fn insert(&mut self, tile: Tile, ground: Ground, visible: bool) {
        let part = Part::new(tile, ground);
        self.bytes += part.cost;
        if visible {
            self.active.push(part);
        } else {
            self.recent.push_back(part);
        }
        self.trim();
    }

    fn trim(&mut self) {
        // Never evict a visible tile to admit a prediction, even when a dense
        // view alone exceeds the retention budget.
        while self.bytes > DETAIL_CACHE || self.recent.len() > RECENT {
            let Some(old) = self.recent.pop_front() else {
                break;
            };
            self.bytes -= old.cost;
        }
    }

    pub(super) fn snapshot(&self, origin: Point, missing: &[Tile]) -> Option<Ground> {
        let mut pieces: Vec<_> = self
            .active
            .iter()
            .map(|p| (p.tile, p.ground.clone()))
            .collect();
        // Clip a cached overview to the missing child. Full detail always
        // wins, even when an empty water or land tile has no features.
        for &tile in missing {
            if let Some(p) = super::plan::parents(tile)
                .find_map(|parent| self.recent.iter().find(|p| p.tile == parent))
            {
                pieces.push((tile, p.ground.clone()));
            }
        }
        if pieces.is_empty() {
            return None;
        }
        pieces.sort_unstable_by_key(|(tile, _)| *tile);
        let mut ground = Ground::default();
        for (tile, piece) in pieces {
            ground.parts.push((tile.bounds(origin), piece));
        }
        Some(ground)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const DAM: Point = Point {
        lat: 52.37308,
        lon: 4.89255,
    };
    fn tile(x: i32) -> Tile {
        Tile(14, x, 5384)
    }

    #[test]
    fn backtracking_promotes_a_piece_only_at_the_same_origin() {
        let mut m = Memory::default();
        let a = tile(8414);
        let b = tile(8415);
        assert_eq!(m.select(DAM, &[a]), [a]);
        m.insert(a, Ground::default(), true);
        let first = m.snapshot(DAM, &[]).unwrap();
        assert_eq!(m.select(DAM, &[b]), [b]);
        m.insert(b, Ground::default(), true);
        assert!(m.select(DAM, &[a]).is_empty());
        assert!(Arc::ptr_eq(&first.parts[0].1, &m.active[0].ground));
        assert_eq!(m.select(Point { lon: 5., ..DAM }, &[a, b]), [a, b]);
        assert_eq!(m.bytes, 0);
    }

    #[test]
    fn predictions_never_evict_the_visible_view_or_exceed_the_recent_limit() {
        let mut m = Memory::default();
        m.select(DAM, &[tile(0)]);
        m.insert(tile(0), Ground::default(), true);
        for x in 1..=RECENT + 1 {
            m.insert(tile(x as i32), Ground::default(), false);
        }
        assert_eq!(m.recent.len(), RECENT);
        assert!(!m.contains(tile(1)));
        assert_eq!(m.snapshot(DAM, &[]).unwrap().parts.len(), 1);
        // Spare vector capacity also counts, even when the shape is empty.
        let mut large = Ground::default();
        large.roads.push(crate::ground::Feature {
            class: 1,
            name: String::new(),
            bounds: [0.; 4],
            points: Vec::with_capacity(DETAIL_CACHE / 8),
        });
        m.insert(tile(88), large, false);
        assert!(m.contains(tile(0)));
        assert!(m.recent.is_empty());
        assert_eq!(m.bytes, m.active[0].cost);
    }

    #[test]
    fn preview_clips_the_nearest_parent_until_detail_arrives() {
        let mut m = Memory::default();
        let a = tile(8414);
        let b = tile(8415);
        let parent = Tile(13, 4207, 2692);
        m.select(DAM, &[parent]);
        m.insert(parent, Ground::default(), true);
        let overview = m.active[0].ground.clone();
        m.select(DAM, &[b, a]);
        m.insert(b, Ground::default(), true);
        let preview = m.snapshot(DAM, &[a]).unwrap();
        assert_eq!(preview.parts[0].0, a.bounds(DAM));
        assert!(Arc::ptr_eq(&overview, &preview.parts[0].1));
        assert!(!Arc::ptr_eq(&overview, &preview.parts[1].1));
        m.insert(a, Ground::default(), true);
        let final_view = m.snapshot(DAM, &[]).unwrap();
        assert!(!Arc::ptr_eq(&overview, &final_view.parts[0].1));
        assert!(Arc::ptr_eq(&preview.parts[1].1, &final_view.parts[1].1));
    }
}
