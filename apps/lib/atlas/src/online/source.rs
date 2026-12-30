//! OpenFreeMap session. Only the source thread touches provider metadata,
//! cache files and the decoder. A view always uses one coherent edition.
mod downloads;
mod memory;
use memory::Memory;
#[cfg(test)]
mod tests;

use super::Issue;
use crate::{
    ground::Ground,
    saved::{now, Store, BODY},
    vector::{self, Tile},
};
pub(super) use downloads::Interest;
use downloads::{Downloads, Work};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use violet::{http, location::Point};

const BASE: &str = "https://tiles.openfreemap.org/planet";
const CAP: usize = 32 << 20;
const HEADERS: &[(&str, &str)] = &[("User-Agent", "VioletOS-Maps/1.0")];
type Fetch = fn(&str, usize) -> std::io::Result<http::Response>;
fn https(url: &str, limit: usize) -> std::io::Result<http::Response> {
    http::request_with_limit("GET", url, HEADERS, &[], limit)
}
fn revision(data: &[u8]) -> Option<String> {
    let doc: serde_json::Value = serde_json::from_slice(data).ok()?;
    if doc["maxzoom"] != 14 || doc["minzoom"] != 0 {
        return None;
    }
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

fn download(w: &Work) -> std::io::Result<http::Response> {
    let Tile(z, x, y) = w.tile;
    http::get_cancellable(
        &format!("{BASE}/{}/{z}/{x}/{y}.pbf", w.rev),
        HEADERS,
        w.limit,
        &w.token,
    )
}
pub(super) struct Source {
    memory: Memory,
    downloads: Option<Downloads>,
    fetch: Fetch,
    store: Store,
    revision: Option<(String, Instant)>,
    retry: Instant,
    used: usize,
    issue: Option<Issue>,
}
impl Source {
    pub(super) fn open(interest: Arc<Mutex<Interest>>) -> Self {
        Self {
            memory: Memory::default(),
            downloads: Downloads::start(interest, download),
            fetch: https,
            store: Store::open("/data".into()),
            revision: None,
            retry: Instant::now(),
            used: 0,
            issue: None,
        }
    }

    fn paused(&mut self) -> bool {
        if Instant::now() >= self.retry {
            return false;
        }
        self.issue = Some(Issue::Unavailable);
        true
    }

    fn get(&mut self, url: &str, limit: usize) -> Option<http::Response> {
        if self.paused() {
            return None;
        }
        let limit = limit.min(CAP - self.used);
        if limit == 0 {
            self.issue = Some(Issue::SessionLimit);
            return None;
        }
        let response = (self.fetch)(url, limit);
        self.used += response.as_ref().map_or(limit, |r| r.body.len().min(limit));
        self.accept(response, limit)
    }
    fn accept(
        &mut self,
        response: std::io::Result<http::Response>,
        limit: usize,
    ) -> Option<http::Response> {
        match response {
            Ok(r) if r.status == 200 && r.body.len() <= limit => Some(r),
            Ok(r) if r.status == 404 => {
                self.revision = None;
                self.issue = Some(Issue::Unavailable);
                None
            }
            other => {
                let delay = other
                    .ok()
                    .and_then(|r| r.header("retry-after")?.parse::<u64>().ok())
                    .unwrap_or(30);
                self.retry = Instant::now() + Duration::from_secs(delay.clamp(1, 86400));
                self.issue = Some(Issue::Unavailable);
                None
            }
        }
    }
    fn version(&mut self) -> Option<String> {
        if let Some((rev, t)) = &self.revision {
            if t.elapsed() < Duration::from_secs(3600) {
                return Some(rev.clone());
            }
        }
        let r = self.get(BASE, 256 << 10)?;
        let Some(rev) = revision(&r.body) else {
            self.retry = Instant::now() + Duration::from_secs(60);
            self.issue = Some(Issue::Unsupported);
            return None;
        };
        self.revision = Some((rev.clone(), Instant::now()));
        Some(rev)
    }

    // Move the first completed candidate to the head even on HTTP
    // failure. The scheduler must retire exactly the tile we consumed.
    fn request(
        &mut self,
        queue: &mut [Tile],
        r: &str,
        current: &dyn Fn() -> bool,
        eligible: impl Fn(&Tile) -> bool,
    ) -> Option<http::Response> {
        let tile = *queue.first()?;
        if self.paused() {
            return None;
        }
        if let Some(pool) = &self.downloads {
            let candidates: Vec<_> = queue
                .iter()
                .copied()
                .filter(|t| *t == tile || (eligible(t) && !self.store.contains(*t, Some(r))))
                .collect();
            let Some((work, reply)) = pool.next(&candidates, r, &mut self.used, current) else {
                if !current() {
                    return None;
                }
                self.issue = Some(Issue::SessionLimit);
                return None;
            };
            let offset = queue.iter().position(|t| *t == work.tile)?;
            queue.swap(0, offset);
            self.accept(reply, work.limit)
        } else {
            let Tile(z, x, y) = tile;
            self.get(&format!("{BASE}/{r}/{z}/{x}/{y}.pbf"), BODY)
        }
    }
}

impl Source {
    pub(super) fn exhausted(&self) -> bool {
        self.used >= CAP
    }

    pub(super) fn load(
        &mut self,
        origin: Point,
        tiles: &[Tile],
        net: bool,
        current: impl Fn() -> bool,
    ) -> Option<Ground> {
        let cached = self.store.best(tiles);
        let covered = cached
            .as_deref()
            .is_some_and(|r| tiles.iter().all(|t| self.store.contains(*t, Some(r))));
        let live = if net && !covered {
            self.version()
        } else {
            None
        };
        let rev = live.as_ref().or(cached.as_ref())?;
        if self
            .memory
            .key
            .as_ref()
            .is_some_and(|(o, r)| *o != origin || r != rev)
        {
            self.memory = Memory::default();
        }
        let mut bytes = self.memory.select(tiles, &[]);
        let mut queue = Vec::new();
        for &tile in tiles {
            if !current() {
                return None;
            }
            if self.memory.parts.iter().any(|p| p.tile == tile)
                || !self.memory.fits(tile, bytes, false)
            {
                continue;
            }
            if let Some(decoded) = self
                .store
                .read(tile, Some(rev))
                .and_then(|(data, _)| self.memory.decoder.base(tile, data))
            {
                self.memory
                    .admit(tile, false, origin, rev, decoded, &mut bytes);
            } else if live.is_some() {
                queue.push(tile);
            }
        }
        while current() && !queue.is_empty() {
            let response = self.request(&mut queue, rev, &current, |_| true);
            let tile = queue.remove(0);
            let Some(response) = response else { continue };
            let Some(decoded) = self.memory.decoder.base(tile, &response.body) else {
                continue;
            };
            if let Some(until) = expiry(&response) {
                let _ = self.store.put(tile, rev, until, &response.body);
            }
            self.memory
                .admit(tile, false, origin, rev, decoded, &mut bytes);
        }
        let mut ground = Ground::default();
        for part in &self.memory.parts {
            ground
                .parts
                .push((part.tile.bounds(origin), part.ground.clone()));
        }
        (current() && !ground.parts.is_empty()).then_some(ground)
    }
}
