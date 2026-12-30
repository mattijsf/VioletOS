//! Foreground fallback for a view outside the installed maps. Only the
//! current view survives a pan. Only the worker touches private storage.
mod plan;
mod source;
use super::{
    camera::Camera,
    ground::{Ground, Tones},
    tiles::Cache,
    vector::{self, Tile},
};
use source::{Interest, Memory, Source};
use std::{
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant},
};
use violet::location::Point;

#[cfg(test)]
pub const DAM: Point = Point {
    lat: 52.37308,
    lon: 4.89255,
};

// Failures are data. UI wording and tile retry policy are independent.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Issue {
    Unavailable,
    SessionLimit,
    Unsupported,
    DetailLimit,
    InvalidData,
    Storage,
    Worker,
}

#[derive(PartialEq, Clone)]
struct View {
    corridor: Option<Camera>,
    origin: Point,
    tiles: Vec<Tile>,
    net: bool,
    style: usize,
}
#[derive(Clone)]
struct Job {
    reuse: bool,
    view: View,
    cam: Camera,
    tones: Tones,
}
pub struct Frame {
    pub ground: Arc<Ground>,
    pub cache: Option<Box<Cache>>,

    issue: Option<Issue>,
    refresh: Option<Instant>,
    pub(super) preview: bool,
    complete: bool,
}
struct Pending {
    net: bool,
    active: Option<Arc<()>>,
    reply: mpsc::Receiver<(Source, Memory, Option<Frame>)>,
}

#[derive(Default)]
pub struct Online {
    interest: Arc<Mutex<Interest>>,
    source: Option<Source>,
    memory: Memory,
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
    pub fn update(
        &mut self,
        origin: Point,
        cam: Camera,
        style: usize,
        now: Instant,
    ) -> Option<Arc<Ground>> {
        if self.retry.is_some_and(|at| now < at) {
            return None;
        }
        self.retry = None;
        let mut tiles = vector::visible(origin, cam);
        tiles.sort();
        if let Some(job) = &mut self.pending {
            if tiles != self.view {
                job.active = None;
                self.interest.lock().unwrap().set(tiles.clone());
            }
            let current = job.active.is_some();
            let net = job.net;
            let result = match job.reply.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => None,
                Ok((source, memory, data)) => {
                    self.memory = memory;
                    self.source = Some(source);
                    data
                }
            };
            self.pending = None;
            if !current {
                self.view.clear();
            } else if tiles == self.view {
                if result.as_ref().is_some_and(|f| !f.ground.is_empty()) {
                    self.status = "";
                } else if !net {
                    self.status = "No saved map here";
                } else if result
                    .as_ref()
                    .is_some_and(|f| f.issue == Some(Issue::SessionLimit))
                {
                    self.status = "Map data limit reached";
                } else {
                    self.status = "Online map unavailable";
                    self.retry = Some(now + Duration::from_secs(30));
                    self.view.clear();
                }
                return result.filter(|f| !f.ground.is_empty()).map(|f| f.ground);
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
        let interest = self.interest.clone();
        let mut wanted = tiles.clone();
        wanted.extend(plan::supporting(&tiles, cam.z, None, origin));
        interest.lock().unwrap().set(wanted);
        let source = self.source.take();
        let mut memory = std::mem::take(&mut self.memory);
        let job = Job {
            reuse: true,
            view: View {
                origin,
                tiles,
                style,
                net,
                corridor: None,
            },
            cam,
            tones: Tones::drawn(super::sheets::STYLES[style].sheet.as_ref()),
        };
        if std::thread::Builder::new()
            .name("online maps".into())
            .spawn(move || {
                let mut source = source.unwrap_or_else(|| Source::open(interest.clone()));
                let data = memory.stream(
                    &mut source,
                    job,
                    &|| client.upgrade().is_some(),
                    &|tile| interest.lock().unwrap().tiles.contains(&tile),
                    &mut |_| {},
                );
                let _ = send.send((source, memory, data));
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

impl Drop for Online {
    fn drop(&mut self) {
        self.interest.lock().unwrap().set(vec![]);
    }
}
