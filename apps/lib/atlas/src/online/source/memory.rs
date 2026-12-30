//! Project decoded shapes into one local coordinate frame. Account
//! for overview and detail separately and decode annotations on demand.
use crate::{
    ground::Ground,
    vector::{self, Tile},
    world::Scene,
};
use std::sync::Arc;
use violet::location::Point;

const ACTIVE_BYTES: usize = 8 << 20;
// Spare room in a small view can keep more neighbours decoded. The
// active view is still capped separately, even when the LRU is empty.
const DETAIL_CACHE: usize = 12 << 20;
const OVERVIEW_CACHE: usize = 4 << 20;
const OVERVIEW_BYTES: usize = 2 << 20;

// Full and simplified geometry can share XYZ, but not a cache entry.
#[derive(Clone, Copy, Default)]
pub(super) struct Usage {
    detail: usize,
    overview: usize,
}
impl Usage {
    fn fits(self, coarse: bool, bytes: usize) -> bool {
        if coarse {
            bytes <= OVERVIEW_BYTES && self.overview + bytes <= OVERVIEW_CACHE
        } else {
            self.detail + bytes <= ACTIVE_BYTES
        }
    }

    fn charge(&mut self, coarse: bool, bytes: usize) {
        if coarse {
            self.overview += bytes;
        } else {
            self.detail += bytes;
        }
    }
}

pub(super) struct Part {
    coarse: bool,
    pub(super) tile: Tile,
    pub(super) ground: Arc<Ground>,
    overlays: vector::Overlays,
    cost: usize,
}
fn cost(g: &Ground) -> usize {
    [
        &g.land,
        &g.roads,
        &g.buildings,
        &g.water,
        &g.streams,
        &g.rail,
    ]
    .iter()
    .map(|list| {
        list.capacity() * std::mem::size_of::<crate::ground::Feature>()
            + list
                .iter()
                .map(|f| f.points.capacity() * 8 + f.name.capacity())
                .sum::<usize>()
    })
    .sum()
}
#[derive(Default)]
pub(in crate::online) struct Memory {
    pub(super) decoder: vector::Decoder,
    pub(super) key: Option<(Point, String)>,
    pub(super) parts: Vec<Part>,
    // Most recently visible at the back. Never shared across map revisions.
    recent: std::collections::VecDeque<Part>,
    sizes: std::collections::VecDeque<(Tile, bool, usize)>,
}
impl Memory {
    pub(super) fn select(&mut self, tiles: &[Tile], parents: &[Tile]) -> Usage {
        let mut used = Usage::default();
        self.recent.extend(self.parts.drain(..));
        for (wanted, coarse) in [(tiles, false), (parents, true)] {
            for tile in wanted {
                if let Some(i) = self
                    .recent
                    .iter()
                    .position(|p| p.tile == *tile && p.coarse == coarse)
                {
                    if used.fits(coarse, self.recent[i].cost) {
                        let part = self.recent.remove(i).unwrap();
                        used.charge(coarse, part.cost);
                        self.parts.push(part);
                    }
                }
            }
        }
        self.trim(used);
        used
    }

    fn trim(&mut self, mut used: Usage) {
        for p in &self.recent {
            used.charge(p.coarse, p.cost);
        }
        for (coarse, mut total, limit) in [
            (true, used.overview, OVERVIEW_CACHE),
            (false, used.detail, DETAIL_CACHE),
        ] {
            let mut count = self.recent.iter().filter(|p| p.coarse == coarse).count();
            self.recent.retain(|p| {
                if p.coarse == coarse && (total > limit || count > 32) {
                    total -= p.cost;
                    count -= 1;
                    false
                } else {
                    true
                }
            });
        }
    }

    pub(super) fn fits(&self, tile: Tile, bytes: Usage, overview: bool) -> bool {
        if self
            .recent
            .iter()
            .any(|p| p.tile == tile && p.coarse == overview)
        {
            return false;
        }
        self.sizes
            .iter()
            .find(|(t, c, _)| *t == tile && *c == overview)
            .is_none_or(|(_, _, size)| bytes.fits(overview, *size))
    }

    pub(super) fn admit(
        &mut self,
        tile: Tile,
        coarse: bool,
        origin: Point,
        revision: &str,
        decoded: (Scene, vector::Overlays),
        bytes: &mut Usage,
    ) -> bool {
        let (scene, mut overlays) = decoded;
        let mut piece = Ground::of(&scene, origin);
        self.decoder.recycle(scene);
        if coarse {
            overlays = vector::Overlays::default();
            piece.roads.retain(|f| f.class >= 2);
        }
        // Discard geometric Vec growth slack before charging the tile.
        for features in [
            &mut piece.land,
            &mut piece.water,
            &mut piece.roads,
            &mut piece.rail,
            &mut piece.buildings,
            &mut piece.streams,
        ] {
            features.shrink_to_fit();
        }
        overlays.streets.shrink_to_fit();
        overlays.pins.shrink_to_fit();
        let cost = cost(&piece)
            + overlays.streets.capacity()
            + overlays.pins.capacity()
            + std::mem::size_of::<Part>()
            + std::mem::size_of::<Ground>();
        self.key = Some((origin, revision.to_owned()));

        self.sizes.retain(|(t, c, _)| *t != tile || *c != coarse);
        self.sizes.push_back((tile, coarse, cost));
        if self.sizes.len() > 64 {
            self.sizes.pop_front();
        }
        if !bytes.fits(coarse, cost) {
            return false;
        }
        bytes.charge(coarse, cost);
        self.trim(*bytes);
        self.parts.push(Part {
            coarse,
            tile,
            ground: Arc::new(piece),
            overlays,
            cost,
        });

        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::online::DAM;
    #[test]
    fn backtracking_promotes_recent_geometry_within_both_budgets() {
        let mut mem = Memory::default();
        let tile = |x| Tile(14, x, 1);
        let part = |x| Part {
            coarse: false,
            tile: tile(x),
            ground: Arc::new(Ground::default()),
            overlays: vector::Overlays::default(),
            cost: 3 << 20,
        };
        mem.parts = vec![part(0), part(1)];
        let one = mem.parts[1].ground.clone();
        mem.select(&[tile(2), tile(3)], &[]);
        mem.parts = vec![part(2), part(3)];
        mem.select(&[tile(1), tile(2)], &[]);
        assert!(mem.parts.iter().any(|p| Arc::ptr_eq(&one, &p.ground)));
        assert_eq!(mem.recent.len(), 2);
        mem.select(&[tile(4)], &[]);
        assert_eq!(mem.recent.len(), 4);
        mem.trim(Usage {
            detail: ACTIVE_BYTES,
            overview: 0,
        });
        assert_eq!(mem.recent.len(), 1);
        assert!(mem.recent.iter().all(|p| p.tile != tile(0)));
        mem.sizes.push_back((tile(5), false, 3 << 20));
        assert!(!mem.fits(
            tile(5),
            Usage {
                detail: 6 << 20,
                overview: 0
            },
            false
        ));
        assert!(mem.fits(
            tile(5),
            Usage {
                detail: 5 << 20,
                overview: OVERVIEW_CACHE
            },
            false
        ));
        assert!(mem.fits(tile(5), Usage::default(), true));
        mem.select(&[Tile(11, 0, 0)], &[]);
        assert_eq!(mem.recent.len(), 1);
        assert_eq!(mem.sizes.len(), 1);
    }

    #[test]
    fn overview_cannot_evict_or_impersonate_detail_at_the_same_xyz() {
        let mut mem = Memory::default();
        let tile = Tile(11, 100, 100);
        let full = Arc::new(Ground::default());
        mem.parts.push(Part {
            tile,
            coarse: false,
            cost: 5 << 20,
            ground: full.clone(),
            overlays: Default::default(),
        });
        mem.select(&[], &[tile]);
        assert!(mem.parts.is_empty());
        for x in 100..103 {
            mem.recent.push_back(Part {
                tile: Tile(11, x, 100),
                coarse: true,
                cost: 2 << 20,
                ground: Arc::default(),
                overlays: Default::default(),
            });
        }
        mem.trim(Usage::default());
        assert_eq!(mem.recent.len(), 3);
        mem.select(&[tile], &[]);
        assert!(Arc::ptr_eq(&full, &mem.parts[0].ground));
    }
}
