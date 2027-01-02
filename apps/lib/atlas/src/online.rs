//! Foreground fallback outside the installed maps. The source keeps a
//! bounded working set in memory. No provider data is written to storage.
mod downloads;
mod memory;
mod plan;
use super::{
    camera::Camera,
    consent::{network, Network},
    ground::Ground,
    vector::{self, Tile},
};
use downloads::{Downloads, Interest};
use std::{
    io,
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant},
};
use violet::{http, location::Point};

const BASE: &str = "https://tiles.openfreemap.org/planet";
const BODY: usize = 2 << 20;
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

fn fetch(url: &str, limit: usize, token: &http::Transfer) -> io::Result<Vec<u8>> {
    let r = http::get_cancellable(url, &[("User-Agent", "VioletOS-Maps/1.0")], limit, token)?;
    if r.status != 200 {
        return Err(io::Error::other("map request failed"));
    }
    Ok(r.body)
}

#[derive(Default)]
struct Source {
    revision: Option<String>,
    used: usize,
    downloads: Option<Downloads>,
    memory: memory::Memory,
}

// Only the latest cumulative preview matters. The final result travels
// separately with the source, so a busy UI cannot block downloads.
#[derive(Clone, Default)]
struct Preview(Arc<Mutex<Option<Ground>>>);

impl Preview {
    fn publish(&self, ground: Option<Ground>) {
        *self.0.lock().unwrap() = ground;
    }

    fn take(&self) -> Option<Ground> {
        self.0.try_lock().ok()?.take()
    }
}

impl Source {
    fn can_warm(&self, count: usize) -> bool {
        let reserved = self.downloads.as_ref().map_or(0, Downloads::reserved);
        self.used + reserved + (downloads::LANES + count) * BODY <= SESSION
    }

    fn load(
        &mut self,
        origin: Point,
        tiles: &[Tile],
        active: impl Fn() -> bool,
        interest: &Interest,
        metadata: &http::Transfer,
        preview: &Preview,
        get: impl Fn(&str, usize, &http::Transfer) -> io::Result<Vec<u8>> + Send + Sync + 'static,
    ) -> Option<Ground> {
        if self.revision.is_none() {
            let limit = (128 << 10).min(SESSION - self.used);
            if limit == 0 || !active() {
                return None;
            }
            let bytes = get(BASE, limit, metadata).ok();
            self.used += bytes.as_ref().map_or(limit, |v| v.len().min(limit));
            self.revision = revision(&bytes.filter(|b| b.len() <= limit)?);
        }
        if !active() {
            return None;
        }
        let rev = self.revision.as_deref()?;
        let mut missing = self.memory.select(origin, tiles);
        if !missing.is_empty() {
            plan::prioritize(&mut missing, |tile| self.memory.contains(tile));
            preview.publish(self.memory.snapshot(origin, &missing));
            if self.downloads.is_none() {
                self.downloads = Downloads::start(interest.clone(), rev, get);
            }
            self.fill(origin, missing, active, Some(preview))?;
        }
        self.memory.snapshot(origin, &[])
    }

    // A prediction can only populate the recent list. Its completion or
    // failure never replaces visible ground, status or a retry deadline.
    fn fill(
        &mut self,
        origin: Point,
        mut missing: Vec<Tile>,
        active: impl Fn() -> bool,
        preview: Option<&Preview>,
    ) -> Option<()> {
        while !missing.is_empty() {
            let (tile, bytes) = self
                .downloads
                .as_mut()?
                .next(&missing, &mut self.used, &active)?;
            let scene = vector::decode(tile, &bytes)?;
            self.memory
                .insert(tile, Ground::of(&scene, origin), preview.is_some());
            missing.retain(|t| *t != tile);
            if let Some(output) = preview.filter(|_| !missing.is_empty() && active()) {
                output.publish(self.memory.snapshot(origin, &missing));
            }
        }
        Some(())
    }
}

struct Pending {
    ahead: Option<Camera>,
    preview: Preview,
    next_preview: Option<Instant>,
    metadata: http::Transfer,
    active: Option<Arc<()>>,
    reply: mpsc::Receiver<(Source, Option<Ground>)>,
}

#[derive(Default)]
pub struct Online {
    interest: Interest,
    source: Source,
    view: Vec<Tile>,
    pending: Option<Pending>,
    pub status: &'static str,
    retry: Option<Instant>,
}

impl Drop for Online {
    fn drop(&mut self) {
        if let Some(job) = &mut self.pending {
            job.active = None;
            job.metadata.cancel();
        }
        self.interest.retain(&[]);
    }
}

impl Online {
    // A drag can warm one leading strip after the visible view is complete.
    // Keep four full reservations available for the next visible request.
    pub fn moving(
        &mut self,
        origin: Point,
        cam: Camera,
        velocity: Option<(f32, f32)>,
        online_only: impl Fn(Camera) -> bool,
    ) {
        if let Some(job) = &self.pending {
            // A short pause can shrink the prediction before the tiles
            // reach the screen. Keep the original target until we turn
            // away or pass it. Always preserve transfers now in view.
            if job.active.is_some()
                && job
                    .ahead
                    .is_some_and(|target| plan::approaching(cam, target, velocity))
            {
                return;
            }
            self.retarget(&vector::visible(origin, cam));
            return;
        }
        if self.view.is_empty() || !self.status.is_empty() || self.retry.is_some() {
            return;
        }
        let Some((future, mut extra)) =
            velocity.and_then(|v| plan::ahead(origin, cam, &self.view, v))
        else {
            return;
        };
        extra.retain(|&t| !self.source.memory.contains(t));
        if extra.is_empty()
            || self.source.downloads.is_none()
            || !self.source.can_warm(extra.len())
            || !online_only(future)
            || network() != Network::Allowed
        {
            return;
        }
        self.dispatch(origin, extra, Instant::now(), fetch, Some(future));
    }

    fn retarget(&mut self, tiles: &[Tile]) {
        let changed = !self.same_view(tiles);
        if let Some(job) = &mut self.pending {
            if job.active.is_none() || changed || job.ahead.is_some() {
                job.active = None;
                self.interest.retain(tiles);
            }
        }
    }

    fn same_view(&self, tiles: &[Tile]) -> bool {
        tiles.len() == self.view.len() && tiles.iter().all(|t| self.view.contains(t))
    }

    /// A preview has its own sharp opening frame. Leave the margin and
    /// overview to the final result instead of repainting them for each tile.
    pub fn previewing(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|p| p.next_preview.is_some())
    }

    pub fn wake(&self) -> Option<Instant> {
        if self.pending.is_some() {
            Some(Instant::now() + Duration::from_millis(50))
        } else {
            self.retry
        }
    }

    /// Poll the final reply first. Intermediate views share a single slot
    /// and can never be published after their camera has been superseded.
    pub fn update(&mut self, origin: Point, cam: Camera, now: Instant) -> Option<Ground> {
        if self.retry.is_some_and(|at| now < at) {
            return None;
        }
        self.retry = None;
        let tiles = vector::visible(origin, cam);
        self.retarget(&tiles);
        if let Some(job) = &mut self.pending {
            let current = job.active.is_some();
            let warming = job.ahead.is_some();
            let result = match job.reply.try_recv() {
                Err(mpsc::TryRecvError::Empty) => {
                    if current && job.next_preview.is_none_or(|t| now >= t) {
                        if let Some(ground) = job.preview.take() {
                            job.next_preview = Some(now + Duration::from_millis(150));
                            return Some(ground);
                        }
                    }
                    return None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    // A lost worker cannot return its session accounting.
                    self.source.used = SESSION;
                    None
                }
                Ok((source, data)) => {
                    self.source = source;
                    data
                }
            };
            self.pending = None;
            if current && !warming {
                if result.is_some() {
                    self.status = "";
                } else if self.source.used >= SESSION {
                    self.status = "Map data limit reached";
                } else {
                    self.interest.retain(&[]);
                    let rejected = self
                        .source
                        .downloads
                        .as_ref()
                        .and_then(|d| d.rejected_limit(&tiles));
                    self.status = match rejected {
                        Some(limit) if limit < BODY => "Map data limit reached",
                        Some(_) => "Online map unavailable",
                        None => {
                            self.retry = Some(now + Duration::from_secs(30));
                            self.view.clear();
                            "Online map unavailable"
                        }
                    };
                }
                return result;
            }
            if !warming {
                self.view.clear();
            }
        }
        if tiles.is_empty() {
            self.status = "Outside online map coverage";
            self.view.clear();
            return None;
        }
        if self.same_view(&tiles) {
            return None;
        }
        match network() {
            Network::Allowed => {}
            Network::Pending => {
                self.interest.retain(&[]);
                self.status = "Waiting for network permission";
                self.retry = Some(now + Duration::from_millis(250));
                return None;
            }
            Network::Denied => {
                self.interest.retain(&[]);
                self.status = "Network access is off";
                self.view = tiles;
                return None;
            }
        }
        self.start(origin, tiles, now, fetch);
        None
    }

    fn start(
        &mut self,
        origin: Point,
        tiles: Vec<Tile>,
        now: Instant,
        get: impl Fn(&str, usize, &http::Transfer) -> io::Result<Vec<u8>> + Send + Sync + 'static,
    ) {
        self.dispatch(origin, tiles, now, get, None);
    }

    fn dispatch(
        &mut self,
        origin: Point,
        tiles: Vec<Tile>,
        now: Instant,
        get: impl Fn(&str, usize, &http::Transfer) -> io::Result<Vec<u8>> + Send + Sync + 'static,
        ahead: Option<Camera>,
    ) {
        let (send, reply) = mpsc::channel();
        let preview = Preview::default();
        let output = preview.clone();
        let active = Arc::new(());
        let client = Arc::downgrade(&active);
        let metadata = http::Transfer::default();
        let token = metadata.clone();
        let interest = self.interest.clone();
        let warming = ahead.is_some();
        if !warming {
            self.view = tiles.clone();
        }
        let cached = tiles.iter().all(|&tile| self.source.memory.contains(tile));
        let mut source = std::mem::take(&mut self.source);
        // If the thread cannot start, the closure (and its pool) is dropped.
        // Keep the byte accounting, including outstanding reservations.
        self.source.used = source.used + source.downloads.as_ref().map_or(0, Downloads::reserved);
        if std::thread::Builder::new()
            .name("online maps".into())
            .spawn(move || {
                let current = || client.strong_count() > 0;
                let data = if warming {
                    source.fill(origin, tiles, current, None);
                    None
                } else {
                    source.load(origin, &tiles, current, &interest, &token, &output, get)
                };
                let _ = send.send((source, data));
            })
            .is_ok()
        {
            self.pending = Some(Pending {
                ahead,
                preview,
                next_preview: None,
                metadata,
                active: Some(active),
                reply,
            });
            if !warming {
                self.status = if cached {
                    ""
                } else {
                    "Loading from OpenFreeMap…"
                };
            }
        } else {
            self.interest.retain(&[]);
            self.interest = Interest::default();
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
    fn leaving_maps_during_metadata_prevents_the_next_get() {
        let mut online = Online::default();
        let (send, requests) = mpsc::channel();
        let (finish, ready) = mpsc::channel();
        let ready = std::sync::Mutex::new(ready);
        let timeout = Duration::from_secs(5);
        online.start(
            DAM,
            vec![Tile(14, 8414, 5384)],
            Instant::now(),
            move |url, _, _| {
                send.send(url.to_owned()).unwrap();
                ready.lock().unwrap().recv_timeout(timeout).unwrap();
                Ok(META.to_vec())
            },
        );
        assert_eq!(requests.recv_timeout(timeout).unwrap(), BASE);
        drop(online);
        finish.send(()).unwrap();
        assert_eq!(
            requests.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn reordering_the_same_view_keeps_work_and_leaving_cancels_it() {
        let mut online = Online::default();
        let (send, started) = mpsc::channel();
        let (finish, ready) = mpsc::channel();
        let ready = std::sync::Mutex::new(ready);
        let timeout = Duration::from_secs(3);
        let a = Tile(14, 8414, 5384);
        let b = Tile(14, 8415, 5384);
        online.start(DAM, vec![a, b], Instant::now(), move |url, _, token| {
            if url == BASE {
                return Ok(META.to_vec());
            }
            send.send(token.clone()).unwrap();
            ready.lock().unwrap().recv_timeout(timeout).unwrap();
            Err(io::ErrorKind::Interrupted.into())
        });
        let first = started.recv_timeout(timeout).unwrap();
        let second = started.recv_timeout(timeout).unwrap();
        online.retarget(&[b, a]);
        assert!(online.pending.as_ref().unwrap().active.is_some());
        assert!(!first.cancelled() && !second.cancelled());
        drop(online);
        assert!(first.cancelled() && second.cancelled());
        finish.send(()).unwrap();
        finish.send(()).unwrap();
    }

    #[test]
    fn only_temporary_failures_schedule_another_attempt() {
        use io::ErrorKind::{FileTooLarge, TimedOut};
        let cam = Camera {
            x: 0.,
            y: 0.,
            z: 0.24,
        };
        // The sixth trip east in the Amsterdam replay had 234,979 bytes left.
        let unavailable = "Online map unavailable";
        for (remaining, error, status, retry) in [
            (234_979, FileTooLarge, "Map data limit reached", false),
            (SESSION, FileTooLarge, unavailable, false),
            (234_979, TimedOut, unavailable, true),
        ] {
            let mut online = Online::default();
            online.source.revision = Some("v1".into());
            online.source.used = SESSION - remaining;
            let now = Instant::now();
            online.start(DAM, vector::visible(DAM, cam), now, move |_, limit, _| {
                assert_eq!(limit, remaining.min(BODY));
                Err(error.into())
            });
            while online.pending.is_some() {
                assert!(now.elapsed() < Duration::from_secs(3));
                online.update(DAM, cam, now);
                std::thread::yield_now();
            }
            assert_eq!(online.status, status);
            assert_eq!(online.source.used, SESSION - remaining);
            assert_eq!(
                online.wake(),
                retry.then_some(now + Duration::from_secs(30))
            );
        }
    }

    #[test]
    fn reuse_overlap_and_stop_at_the_session_limit() {
        let mut source = Source::default();
        let tile = Tile(14, 8414, 5384);
        let interest = Interest::default();
        let token = http::Transfer::default();
        let (send, requests) = mpsc::channel();
        let get = move |url: &str, _: usize, _: &http::Transfer| {
            send.send(url.to_string()).unwrap();
            Ok(if url == BASE { META.to_vec() } else { vec![] })
        };
        source
            .load(
                DAM,
                &[tile],
                || true,
                &interest,
                &token,
                &Preview::default(),
                get.clone(),
            )
            .unwrap();
        source
            .load(
                DAM,
                &[tile, Tile(14, 8415, 5384)],
                || true,
                &interest,
                &token,
                &Preview::default(),
                get,
            )
            .unwrap();
        let requests: Vec<_> = requests.try_iter().collect();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[1], format!("{BASE}/edition_1/14/8414/5384.pbf"));
        source.used = SESSION;
        assert!(source
            .load(
                DAM,
                &[Tile(14, 8415, 5385)],
                || true,
                &interest,
                &token,
                &Preview::default(),
                |_, _, _| panic!()
            )
            .is_none());
    }

    #[test]
    #[ignore = "requires six local Amsterdam PBFs in ATLAS_SAMPLE"]
    fn dam_sample() {
        let root = std::path::PathBuf::from(std::env::var_os("ATLAS_SAMPLE").unwrap());
        let mut source = Source::default();
        let tiles: Vec<_> = (8414..=8415)
            .flat_map(|x| (5383..=5385).map(move |y| Tile(14, x, y)))
            .collect();
        let ground = source
            .load(
                DAM,
                &tiles,
                || true,
                &Interest::default(),
                &http::Transfer::default(),
                &Preview::default(),
                move |url, _, _| {
                    if url == BASE {
                        return Ok(META.to_vec());
                    }
                    std::fs::read(root.join(url.split_once("/14/").unwrap().1.replace('/', "-")))
                },
            )
            .unwrap();
        assert_eq!(ground.parts.len(), 6);
        assert!(ground.parts.iter().all(|(_, part)| !part.roads.is_empty()));
    }

    #[test]
    fn slow_last_tile_allows_a_preview_then_a_complete_view() {
        let cam = Camera {
            x: 0.,
            y: 0.,
            z: 0.24,
        };
        let tiles = vector::visible(DAM, cam);
        let Tile(z, x, y) = *tiles.last().unwrap();
        let slow = format!("/{z}/{x}/{y}.pbf");
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        let mut online = Online::default();
        let start = Instant::now();
        online.start(DAM, tiles.clone(), start, move |url, _, _| {
            if url == BASE {
                return Ok(META.to_vec());
            }
            if url.ends_with(&slow) {
                wait.lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
            Ok(Vec::new())
        });
        let mut next = || loop {
            assert!(start.elapsed() < Duration::from_secs(4));
            if let Some(view) = online.update(DAM, cam, start) {
                break view;
            }
            std::thread::yield_now();
        };
        let first = next();
        assert!(!first.parts.is_empty() && first.parts.len() < tiles.len());
        release.send(()).unwrap();
        // Final delivery bypasses preview pacing even at the same instant.
        let complete = next();
        assert_eq!(complete.parts.len(), tiles.len());
        assert!(!online.previewing());
        assert!(online.wake().is_none());
        assert_eq!(online.status, "");
    }

    #[test]
    fn moving_away_discards_a_queued_preview_even_if_the_camera_returns() {
        let cam = Camera {
            x: 0.,
            y: 0.,
            z: 0.24,
        };
        let mut online = Online::default();
        let (finish, block) = mpsc::channel::<()>();
        let block = Mutex::new(block);
        let now = Instant::now();
        online.start(DAM, vector::visible(DAM, cam), now, move |_, _, _| {
            let _ = block.lock().unwrap().recv_timeout(Duration::from_secs(3));
            Ok(META.to_vec())
        });
        online
            .pending
            .as_ref()
            .unwrap()
            .preview
            .publish(Some(Ground::default()));
        online.retarget(&[]);
        assert!(online.update(DAM, cam, now).is_none());
        assert!(!online.previewing());
        drop(online);
        drop(finish);
    }

    #[test]
    fn a_pause_keeps_transfers_but_reversing_the_pan_cancels_them() {
        let cam = Camera {
            x: 700.,
            y: 0.,
            z: 0.24,
        };
        let mut online = Online::default();
        online.view = vector::visible(DAM, cam);
        let (future, ahead) = plan::ahead(DAM, cam, &online.view, (400., 0.)).unwrap();
        let (send, started) = mpsc::channel();
        let (release, block) = mpsc::channel::<()>();
        let block = Mutex::new(block);
        let timeout = Duration::from_secs(3);
        online.source.downloads =
            Downloads::start(online.interest.clone(), "v1", move |_, _, token| {
                let _ = send.send(token.clone());
                let _ = block.lock().unwrap().recv_timeout(timeout);
                Ok(Vec::new())
            });
        online.dispatch(DAM, ahead, Instant::now(), fetch, Some(future));
        let token = started.recv_timeout(timeout).unwrap();
        online.moving(DAM, cam, Some((400., 0.)), |_| true);
        // A slow sample alone would no longer predict the next column.
        online.moving(DAM, cam, Some((95., 0.)), |_| true);
        online.moving(DAM, cam, Some((0., 0.)), |_| true);
        assert!(!token.cancelled());
        online.moving(DAM, cam, Some((-400., 0.)), |_| true);
        assert!(token.cancelled());
        assert_eq!(online.status, "");
        drop(online);
        drop(release);
    }

    #[test]
    fn a_warm_tile_costs_one_get_and_remains_usable_at_the_limit() {
        let (send, gets) = mpsc::channel();
        let get = move |url: &str, _: usize, _: &http::Transfer| {
            send.send(url.to_string()).unwrap();
            Ok(if url == BASE {
                META.to_vec()
            } else {
                Vec::new()
            })
        };
        let mut source = Source::default();
        let interest = Interest::default();
        let token = http::Transfer::default();
        let preview = Preview::default();
        let a = Tile(14, 8414, 5384);
        let b = Tile(14, 8415, 5384);
        source
            .load(DAM, &[a], || true, &interest, &token, &preview, get.clone())
            .unwrap();
        source.fill(DAM, vec![b], || true, None).unwrap();
        assert_eq!(source.memory.snapshot(DAM, &[]).unwrap().parts.len(), 1);
        assert!(preview.take().is_none());
        source.used = SESSION - (downloads::LANES + 2) * BODY;
        assert!(source.can_warm(2));
        assert!(!source.can_warm(3));
        source.used = SESSION;
        let view = source
            .load(DAM, &[a, b], || true, &interest, &token, &preview, get)
            .unwrap();
        assert_eq!(view.parts.len(), 2);
        assert_eq!(gets.try_iter().count(), 3); // Metadata, a and b.
    }
}
