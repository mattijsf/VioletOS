//! Foreground fallback for a view outside the installed maps. Only the
//! current view survives a pan. Only the worker touches private storage.
mod source;
use super::{
    camera::Camera,
    ground::Ground,
    vector::{self, Tile},
};
use source::{Interest, Source};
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
}

struct Pending {
    net: bool,
    active: Option<Arc<()>>,
    reply: mpsc::Receiver<(Source, Option<Ground>)>,
}

#[derive(Default)]
pub struct Online {
    interest: Arc<Mutex<Interest>>,
    source: Option<Source>,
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
        self.interest.lock().unwrap().set(vec![]);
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
            if job.active.is_some() && tiles != self.view {
                job.active = None;
                self.interest.lock().unwrap().set(tiles.clone());
            }
            let current = job.active.is_some();
            let net = job.net;
            let result = match job.reply.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => None,
                Ok((source, data)) => {
                    self.source = Some(source);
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
                } else if self.source.as_ref().is_some_and(Source::exhausted) {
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
        self.start(origin, tiles, now, net);
        None
    }

    fn start(&mut self, origin: Point, tiles: Vec<Tile>, now: Instant, net: bool) {
        let (send, reply) = mpsc::channel();
        let active = Arc::new(());
        let client = Arc::downgrade(&active);
        self.view = tiles.clone();
        let interest = self.interest.clone();
        interest
            .lock()
            .unwrap()
            .set(if net { tiles.clone() } else { vec![] });
        let source = self.source.take();
        if std::thread::Builder::new()
            .name("online maps".into())
            .spawn(move || {
                let mut source = source.unwrap_or_else(|| Source::open(interest));
                let data = source.load(origin, &tiles, net, || client.upgrade().is_some());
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

impl Drop for Online {
    fn drop(&mut self) {
        self.pause();
    }
}
