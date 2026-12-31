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
            let directive = p.split('=').next()?.trim();
            if matches!(directive, "no-store" | "no-cache" | "must-revalidate") {
                return None;
            }
            if directive == "max-age" {
                if seconds.is_some() {
                    return None;
                }
                seconds = Some(p.split_once('=')?.1.trim().parse::<u64>().ok()?)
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
        active: impl Fn() -> bool,
        mut get: impl FnMut(&str, usize) -> Option<http::Response>,
    ) -> Option<Ground> {
        let used = &mut self.used;
        let mut read = |url: &str, max: usize| {
            let limit = max.min(SESSION.saturating_sub(*used));
            if !net || limit == 0 || !active() {
                return None;
            }
            let response = get(url, limit);
            *used += response.as_ref().map_or(limit, |r| r.body.len().min(limit));
            response.filter(|r| r.body.len() <= limit && active())
        };

        let store = self
            .store
            .get_or_insert_with(|| Store::open("/data".into()));
        self.pieces.retain(|(tile, _)| net && tiles.contains(tile));
        let saved = store.better_than(tiles, self.pieces.len());
        let mut fallback = Vec::new();
        // Validate the payloads before treating a saved view as complete.
        // The disk revision is never used to construct a request URL.
        if let Some(rev) = saved
            .as_deref()
            .filter(|rev| !net || self.revision.as_deref() != Some(*rev))
        {
            for &tile in tiles {
                if !active() {
                    return None;
                }
                if let Some(piece) = cached_piece(store, tile, rev, origin) {
                    fallback.push((tile, piece));
                }
            }
        }
        let view = |pieces: &[(Tile, Arc<Ground>)]| {
            (!pieces.is_empty()).then(|| Ground {
                parts: pieces
                    .iter()
                    .map(|(tile, piece)| (tile.bounds(origin), piece.clone()))
                    .collect(),
                ..Ground::default()
            })
        };
        if !net || fallback.len() == tiles.len() {
            return view(&fallback);
        }
        if self.revision.is_none() {
            self.revision = read(BASE, 128 << 10).and_then(|r| revision(&r.body));
        }
        let Some(rev) = self.revision.as_deref() else {
            return view(&fallback);
        };
        // Reuse already decoded pieces only within a single edition.
        if saved.as_deref() == Some(rev) {
            self.pieces.append(&mut fallback);
        }
        for &tile in tiles {
            if !active() {
                return None;
            }
            if self.pieces.iter().any(|(t, _)| *t == tile) {
                continue;
            }
            let piece = if let Some(piece) = cached_piece(store, tile, rev, origin) {
                piece
            } else {
                let Tile(z, x, y) = tile;
                let Some(response) = read(&format!("{BASE}/{rev}/{z}/{x}/{y}.pbf"), BODY) else {
                    continue;
                };
                let Some(scene) = vector::decode(tile, &response.body) else {
                    continue;
                };
                if let Some(until) = expiry(&response) {
                    let _ = store.put(tile, rev, until, &response.body);
                }
                Arc::new(Ground::of(&scene, origin))
            };
            self.pieces.push((tile, piece));
        }
        // Never mix editions at a tile edge, even if a refresh failed.
        view(if fallback.len() > self.pieces.len() {
            &fallback
        } else {
            &self.pieces
        })
    }
}

fn cached_piece(store: &mut Store, tile: Tile, rev: &str, origin: Point) -> Option<Arc<Ground>> {
    let data = store.read(tile, rev)?;
    Some(Arc::new(Ground::of(&vector::decode(tile, data)?, origin)))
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
    /// Retire the worker without blocking on its current GET. Reuse its
    /// byte count and geometry if the user later opts back in.
    pub fn pause(&mut self) {
        if let Some(job) = &mut self.pending {
            job.active = None;
        }
        self.view.clear();
        self.retry = None;
        self.status = "";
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
    pub fn update(
        &mut self,
        origin: Point,
        cam: Camera,
        now: Instant,
        allowed: bool,
    ) -> Option<Ground> {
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
                    self.status = "Network access is off";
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
        // Staying offline still allows a disk lookup. Only an explicit
        // opt-in can trigger the system prompt or give the worker a GET.
        let net = allowed
            && match violet::sys("consent net").trim() {
                "allow" => true,
                "pending" => {
                    self.status = "Waiting for network permission";
                    self.retry = Some(now + Duration::from_millis(250));
                    return None;
                }
                _ => false,
            };
        self.start(origin, tiles, now, net, fetch);
        None
    }

    fn start(
        &mut self,
        origin: Point,
        tiles: Vec<Tile>,
        now: Instant,
        net: bool,
        get: impl FnMut(&str, usize) -> Option<http::Response> + Send + 'static,
    ) {
        let (send, reply) = mpsc::channel();
        let active = Arc::new(());
        let client = Arc::downgrade(&active);
        self.view = tiles.clone();
        let mut source = std::mem::take(&mut self.source);
        if std::thread::Builder::new()
            .name("online maps".into())
            .spawn(move || {
                let data = source.load(origin, &tiles, net, || client.strong_count() > 0, get);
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
                ""
            };
        } else {
            self.status = "Online map unavailable";
            self.view.clear();
            self.retry = Some(now + Duration::from_secs(30));
        }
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

    fn response(body: Vec<u8>) -> http::Response {
        http::Response {
            status: 200,
            body,
            headers: vec![("Cache-Control".into(), "max-age=600".into())],
        }
    }

    fn source(dir: &std::path::Path) -> Source {
        Source {
            store: Some(Store::open(dir.to_owned())),
            ..Default::default()
        }
    }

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
    fn going_offline_during_metadata_prevents_the_next_get() {
        let mut online = Online::default();
        let (began, started) = mpsc::channel();
        let (finish, ready) = mpsc::channel();
        let timeout = Duration::from_secs(5);
        online.start(
            DAM,
            vec![Tile(14, 8414, 5384)],
            Instant::now(),
            true,
            move |url, _| {
                assert_eq!(url, BASE);
                began.send(()).unwrap();
                ready.recv_timeout(timeout).unwrap();
                Some(response(META.to_vec()))
            },
        );
        started.recv_timeout(timeout).unwrap();
        online.pause();
        finish.send(()).unwrap();
        let job = online.pending.take().unwrap();
        assert!(job.active.is_none());
        let (source, data) = job.reply.recv_timeout(timeout).unwrap();
        assert!(data.is_none());
        assert_eq!(source.used, META.len(), "a cancelled GET costs no data");
        assert!(online.view.is_empty() && online.wake().is_none());
    }

    #[test]
    fn reuse_overlap_and_stop_at_the_session_limit() {
        let mut source = Source::default();
        let tile = Tile(14, 8414, 5384);
        let mut requests = Vec::new();
        let mut get = |url: &str, _: usize| {
            requests.push(url.to_string());
            Some(http::Response {
                headers: vec![],
                ..response(if url == BASE { META.to_vec() } else { vec![] })
            })
        };
        source.load(DAM, &[tile], true, || true, &mut get).unwrap();
        source
            .load(DAM, &[tile, Tile(14, 8415, 5384)], true, || true, &mut get)
            .unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[1], format!("{BASE}/edition_1/14/8414/5384.pbf"));
        source.used = SESSION;
        assert!(source
            .load(DAM, &[Tile(14, 8415, 5385)], true, || true, |_, _| panic!())
            .is_none());
    }

    #[test]
    #[ignore = "requires six local Amsterdam PBFs in ATLAS_SAMPLE"]
    fn dam_sample() {
        let root = std::path::PathBuf::from(std::env::var_os("ATLAS_SAMPLE").unwrap());
        let dir = std::env::temp_dir().join(format!("atlas-dam-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let mut first = source(&dir);
        let tiles: Vec<_> = (8414..=8415)
            .flat_map(|x| (5383..=5385).map(move |y| Tile(14, x, y)))
            .collect();
        let ground = first
            .load(
                DAM,
                &tiles,
                true,
                || true,
                |url, _| {
                    if url == BASE {
                        return Some(response(META.to_vec()));
                    }
                    std::fs::read(root.join(url.split("/14/").nth(1)?.replace('/', "-")))
                        .ok()
                        .map(response)
                },
            )
            .unwrap();
        assert_eq!(ground.parts.len(), 6);
        let ground = source(&dir)
            .load(DAM, &tiles, false, || true, |_, _| panic!())
            .unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(ground.parts.len(), 6);
        assert!(ground.parts.iter().all(|(_, part)| !part.roads.is_empty()));
    }

    #[test]
    fn reopen_without_metadata_and_repair_a_corrupt_slot() {
        let dir = std::env::temp_dir().join(format!("atlas-reopen-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let tile = Tile(14, 8414, 5384);
        let get =
            |url: &str, _: usize| Some(response(if url == BASE { META.to_vec() } else { vec![] }));
        source(&dir).load(DAM, &[tile], true, || true, get).unwrap();
        for net in [false, true] {
            let mut reopened = source(&dir);
            assert!(reopened
                .load(DAM, &[tile], net, || true, |_, _| panic!())
                .is_some());
            assert_eq!(reopened.used, 0);
        }
        let other = Tile(14, 8415, 5384);
        assert!(source(&dir)
            .load(DAM, &[other], false, || true, |_, _| panic!())
            .is_none());
        let slot = dir.join("maps.ofm0");
        let mut bytes = std::fs::read(&slot).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(slot, bytes).unwrap();
        assert!(source(&dir)
            .load(DAM, &[tile], false, || true, |_, _| panic!())
            .is_none());
        source(&dir).load(DAM, &[tile], true, || true, get).unwrap();
        source(&dir)
            .load(DAM, &[tile], false, || true, |_, _| panic!())
            .unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn partial_cover_never_combines_different_editions() {
        let dir = std::env::temp_dir().join(format!("atlas-partial-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let tiles = [Tile(14, 8414, 5384), Tile(14, 8415, 5384)];
        Store::open(dir.clone())
            .put(tiles[0], "old", now() + 600, &[])
            .unwrap();
        let ground = source(&dir)
            .load(
                DAM,
                &tiles,
                true,
                || true,
                |url, _| {
                    if url == BASE {
                        Some(response(META.to_vec()))
                    } else {
                        assert!(url.starts_with(&format!("{BASE}/edition_1/")));
                        url.ends_with("/8415/5384.pbf").then(|| response(vec![]))
                    }
                },
            )
            .unwrap();
        assert_eq!(ground.parts.len(), 1);
        assert_eq!(ground.parts[0].0, tiles[1].bounds(DAM));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cache_directives_and_age_limit_reuse() {
        let mut r = response(vec![]);
        r.headers.push(("Age".into(), "600".into()));
        assert_eq!(expiry(&r), None);
        r.headers.pop();
        for value in [
            "no-cache",
            "no-store",
            "No-Cache=\"field\"",
            "must-revalidate",
            "max-age=1",
        ] {
            r.headers.truncate(1);
            r.headers.push(("cache-control".into(), value.into()));
            assert_eq!(expiry(&r), None);
        }
    }
}
