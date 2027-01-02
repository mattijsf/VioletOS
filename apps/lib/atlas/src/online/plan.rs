//! Choose useful coverage before detail and bound work ahead of a drag.
use super::{vector, Camera, Point, Tile};

pub(super) fn parents(Tile(z, x, y): Tile) -> impl Iterator<Item = Tile> {
    (1..=z.min(3)).map(move |d| Tile(z - d, x >> d, y >> d))
}

// Keep the centre-first order within each tier. Fill holes before replacing
// an overview already available in memory.
pub(super) fn prioritize(missing: &mut [Tile], cached: impl Fn(Tile) -> bool) {
    missing.sort_by_key(|&t| parents(t).any(&cached));
}

const LOOKAHEAD: f32 = 240.;

pub(super) fn approaching(cam: Camera, target: Camera, velocity: Option<(f32, f32)>) -> bool {
    let Some((vx, vy)) = velocity else {
        return false;
    };
    let dx = (target.x - cam.x) * cam.z;
    let dy = (cam.y - target.y) * cam.z;
    cam.z == target.z
        && dx.hypot(dy) <= f64::from(LOOKAHEAD) + 0.01
        && dx * f64::from(vx) + dy * f64::from(vy) >= 0.
}

/// Predict at most one short strip. Input is viewport velocity in logical
/// pixels per second. Screen Y grows south, world Y grows north.
pub(super) fn ahead(
    origin: Point,
    cam: Camera,
    visible: &[Tile],
    velocity: (f32, f32),
) -> Option<(Camera, Vec<Tile>)> {
    let (dx, dy) = velocity;
    let speed = dx.hypot(dy);
    if speed < 80. || !speed.is_finite() || visible.is_empty() {
        return None;
    }
    let seconds = 0.6_f32.min(LOOKAHEAD / speed);
    let future = Camera {
        x: cam.x + f64::from(dx * seconds) / cam.z,
        y: cam.y - f64::from(dy * seconds) / cam.z,
        ..cam
    };
    let extra: Vec<_> = vector::visible(origin, future)
        .into_iter()
        .filter(|t| t.0 == visible[0].0 && !visible.contains(t))
        .take(3)
        .collect();
    (!extra.is_empty()).then_some((future, extra))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gap_precedes_cached_coverage_without_reordering_equal_detail() {
        let mut missing = [
            Tile(14, 8414, 5384),
            Tile(14, 8423, 5384),
            Tile(14, 8416, 5384),
        ];
        prioritize(&mut missing, |p| p == Tile(11, 1051, 673));
        assert_eq!(missing.map(|t| t.1), [8423, 8416, 8414]);
        assert_eq!(parents(Tile(0, 0, 0)).count(), 0);
    }

    #[test]
    fn only_a_pan_towards_the_original_target_keeps_its_prediction() {
        let cam = Camera {
            x: 0.,
            y: 0.,
            z: 1.,
        };
        let target = Camera { y: -200., ..cam };
        let south = Some((0., 380.));
        assert!(approaching(cam, target, south));
        assert!(approaching(cam, target, Some((0., 0.))));
        assert!(!approaching(cam, target, Some((0., -50.))));
        assert!(!approaching(Camera { y: -250., ..cam }, target, south));
        assert!(!approaching(Camera { z: 0.5, ..cam }, target, south));
        assert!(!approaching(cam, target, None));
    }

    #[test]
    fn dam_pan_warms_only_the_leading_edge() {
        let origin = Point {
            lat: 52.37308,
            lon: 4.89255,
        };
        let cam = Camera {
            x: 700.,
            y: 0.,
            z: 0.24,
        };
        let visible = vector::visible(origin, cam);
        let predict = |dx| ahead(origin, cam, &visible, (dx, 0.));
        let (_, east) = predict(400.).unwrap();
        assert_eq!(east.len(), 3);
        assert!(east.iter().all(|t| t.1 == 8416 && !visible.contains(t)));
        assert!(predict(3.).is_none() && predict(f32::NAN).is_none());
        assert!(predict(-400.).is_none_or(|(_, v)| v.iter().all(|t| t.1 < 8416)));
        assert_eq!(predict(5000.).unwrap().1, east);
    }
}
