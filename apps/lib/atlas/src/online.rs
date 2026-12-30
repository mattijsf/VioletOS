//! Foreground fallback for a view outside the installed maps. Only the
//! current view survives a pan. Only the worker touches private storage.
use super::{
    camera::Camera,
    ground::Ground,
    saved::{now, Store, BODY},
    vector::{self, Tile},
};
use std::{
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};
use violet::{http, location::Point};

const BASE: &str = "https://tiles.openfreemap.org/planet";
const SESSION: usize = 32 << 20;

fn revision(data: &[u8]) -> Option<String> {
    let doc: serde_json::Value = serde_json::from_slice(data).ok()?;
    if doc["maxzoom"] != 14 || doc["minzoom"] != 0 {
        return None;
    }
    // Never follow a host or path supplied by metadata.
    let rev = doc["tiles"][0]
        .as_str()?
        .strip_prefix(BASE)?
        .strip_prefix('/')?
        .strip_suffix("/{z}/{x}/{y}.pbf")?;
    (!rev.is_empty()
        && rev.len() <= 32
        && rev.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'))
    .then(|| rev.to_owned())
}

fn expiry(r: &http::Response) -> Option<u64> {
    let mut seconds = None;
    for (_, v) in r
        .headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("cache-control"))
    {
        for part in v.split(',') {
            let p = part.trim().to_ascii_lowercase();
            if matches!(p.as_str(), "no-store" | "no-cache" | "must-revalidate") {
                return None;
            }
            if let Some(s) = p.strip_prefix("max-age=") {
                seconds = s.parse::<u64>().ok()
            }
        }
    }
    let left = seconds?.saturating_sub(r.header("age").unwrap_or("0").parse().ok()?);
    (left > 0).then(|| now().saturating_add(left.min(365 * 86400)))
}

fn fetch(url: &str, limit: usize) -> Option<http::Response> {
    let r = http::request_with_limit(
        "GET",
        url,
        &[("User-Agent", "VioletOS-Maps/1.0")],
        &[],
        limit,
    )
    .ok()?;
    (r.status == 200).then_some(r)
}

#[derive(Default)]
struct Source {
    store: Option<Store>,
    revision: Option<String>,
    used: usize,
    pieces: Vec<(Tile, Arc<Ground>)>,
}

impl Source {
    fn load(
        &mut self,
        origin: Point,
        tiles: &[Tile],
        net: bool,
        mut get: impl FnMut(&str, usize) -> Option<http::Response>,
    ) -> Option<Ground> {
        let used = &mut self.used;
        let mut read = |url: &str, max: usize| {
            let limit = max.min(SESSION.saturating_sub(*used));
            if !net || limit == 0 {
                return None;
            }
            let bytes = get(url, limit);
            *used += bytes.as_ref().map_or(limit, |r| r.body.len().min(limit));
            bytes.filter(|r| r.body.len() <= limit)
        };
        let store = self
            .store
            .get_or_insert_with(|| Store::open("/data".into()));
        let cached = store.best(tiles);
        let covered = cached
            .as_deref()
            .is_some_and(|rev| tiles.iter().all(|t| store.contains(*t, Some(rev))));
        let live = if net && !covered {
            self.revision
                .clone()
                .or_else(|| read(BASE, 128 << 10).and_then(|r| revision(&r.body)))
        } else {
            None
        };
        let rev = live.as_ref().or(cached.as_ref())?;
        if self.revision.as_ref() != Some(rev) {
            self.pieces.clear();
        }
        self.revision = live.clone();
        self.pieces.retain(|(tile, _)| tiles.contains(tile));
        let mut ground = Ground::default();
        for &tile in tiles {
            let piece = if let Some((_, piece)) = self.pieces.iter().find(|(t, _)| *t == tile) {
                piece.clone()
            } else {
                let Tile(z, x, y) = tile;
                let cached = store
                    .read(tile, Some(rev))
                    .and_then(|(data, _)| vector::decode(tile, data));
                let scene = if let Some(scene) = cached {
                    scene
                } else if live.is_some() {
                    let Some(response) = read(&format!("{BASE}/{rev}/{z}/{x}/{y}.pbf"), BODY)
                    else {
                        continue;
                    };
                    let Some(scene) = vector::decode(tile, &response.body) else {
                        continue;
                    };
                    if let Some(until) = expiry(&response) {
                        let _ = store.put(tile, rev, until, &response.body);
                    }
                    scene
                } else {
                    continue;
                };
                let piece = Arc::new(Ground::of(&scene, origin));
                self.pieces.push((tile, piece.clone()));
                piece
            };
            ground.parts.push((tile.bounds(origin), piece));
        }
        (!ground.parts.is_empty()).then_some(ground)
    }
}

struct Pending {
    net: bool,
    active: Option<Arc<()>>,
    reply: mpsc::Receiver<(Source, Option<Ground>)>,
}

#[derive(Default)]
pub struct Online {
    source: Source,
    view: Vec<Tile>,
    pending: Option<Pending>,
    pub status: &'static str,
    retry: Option<Instant>,
}

impl Online {
    pub fn loading(&self) -> bool {
        self.pending.as_ref().is_some_and(|p| p.net)
    }

    pub fn wake(&self) -> Option<Instant> {
        if self.pending.is_some() {
            Some(Instant::now() + Duration::from_millis(50))
        } else {
            self.retry
        }
    }

    /// One worker at a time. If the camera moved, ignore its old view but
    /// retain any overlapping geometry. Dropping Maps stops further requests.
    pub fn update(&mut self, origin: Point, cam: Camera, now: Instant) -> Option<Ground> {
        if self.retry.is_some_and(|at| now < at) {
            return None;
        }
        self.retry = None;
        let mut tiles = vector::visible(origin, cam);
        tiles.sort();
        if let Some(job) = &mut self.pending {
            if tiles != self.view {
                job.active = None;
            }
            let current = job.active.is_some();
            let net = job.net;
            let result = match job.reply.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => None,
                Ok((source, data)) => {
                    self.source = source;
                    data
                }
            };
            self.pending = None;
            if !current {
                self.view.clear();
            } else if tiles == self.view {
                if result.is_some() {
                    self.status = "";
                } else if !net {
                    self.status = "No saved map here";
                } else if self.source.used >= SESSION {
                    self.status = "Map data limit reached";
                } else {
                    self.status = "Online map unavailable";
                    self.retry = Some(now + Duration::from_secs(30));
                    self.view.clear();
                }
                return result;
            }
        }
        if tiles.is_empty() {
            self.status = "Outside online map coverage";
            self.view.clear();
            return None;
        }
        if tiles == self.view {
            return None;
        }
        let net = match violet::sys("consent net").trim() {
            "allow" => true,
            "pending" => {
                self.status = "Waiting for network permission";
                self.retry = Some(now + Duration::from_millis(250));
                return None;
            }
            _ => false,
        };
        let (send, reply) = mpsc::channel();
        let active = Arc::new(());
        let client = Arc::downgrade(&active);
        self.view = tiles.clone();
        let mut source = std::mem::take(&mut self.source);
        if std::thread::Builder::new()
            .name("online maps".into())
            .spawn(move || {
                let data = source.load(origin, &tiles, net, |url, limit| {
                    client.upgrade()?;
                    fetch(url, limit)
                });
                let _ = send.send((source, data));
            })
            .is_ok()
        {
            self.pending = Some(Pending {
                net,
                active: Some(active),
                reply,
            });
            self.status = if net {
                "Loading from OpenFreeMap…"
            } else {
                "Checking saved map…"
            };
        } else {
            self.status = "Online map unavailable";
            self.view.clear();
            self.retry = Some(now + Duration::from_secs(30));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const META: &[u8] = br#"{"minzoom":0,"maxzoom":14,"tiles":["https://tiles.openfreemap.org/planet/edition_1/{z}/{x}/{y}.pbf"]}"#;
    const DAM: Point = Point {
        lat: 52.37308,
        lon: 4.89255,
    };

    #[test]
    fn only_a_version_under_the_provider_root_is_accepted() {
        let json = std::str::from_utf8(META).unwrap();
        assert_eq!(revision(META).as_deref(), Some("edition_1"));
        for bad in ["../other", "x/y", "x?y", ""] {
            assert!(revision(json.replace("edition_1", bad).as_bytes()).is_none());
        }
        assert!(revision(json.replace("tiles.", "other.").as_bytes()).is_none());
    }

    #[test]
    fn offline_reopen_uses_saved_geometry_without_requesting_metadata() {
        let dir = std::env::temp_dir().join(format!("atlas-saved-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let open = || Source {
            store: Some(Store::open(dir.clone())),
            ..Default::default()
        };
        let tile = Tile(14, 8414, 5384);
        let mut source = open();
        source
            .load(DAM, &[tile], true, |url, _| {
                Some(http::Response {
                    status: 200,
                    body: if url == BASE { META.to_vec() } else { vec![] },
                    headers: vec![("Cache-Control".into(), "max-age=600".into())],
                })
            })
            .unwrap();
        assert!(open().load(DAM, &[tile], false, |_, _| panic!()).is_some());
        assert!(open()
            .load(DAM, &[Tile(14, 8415, 5384)], false, |_, _| panic!())
            .is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
