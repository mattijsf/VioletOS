//! UI boundary for online Maps. A view is a foreground request. Its
//! source publishes cumulative previews before the completed ground.
mod plan;
mod source;
mod worker;

use super::{
    camera::Camera,
    ground::{Ground, Tones},
    tiles::Cache,
    vector::{self, Tile},
};
use std::{
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};
use violet::location::Point;
use worker::Worker;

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
pub enum Update {
    Base(Frame),
}

#[derive(Default)]
pub struct Online {
    worker: Option<Worker>,
    view: Option<View>,
    refresh: Option<Instant>,
    permission: Option<bool>,
    issue: Option<Issue>,
    pub waiting: bool,
    pub showing: bool,
}
impl Online {
    pub fn requesting(&self) -> bool {
        self.waiting && self.permission == Some(true)
    }

    pub fn missing(&self) -> &'static str {
        match self.issue {
            Some(Issue::SessionLimit) => "Map data limit reached",
            Some(Issue::Unavailable) => "Map service unavailable",
            Some(Issue::Worker) => "Could not load map",
            Some(Issue::Unsupported | Issue::InvalidData) => "Unsupported map data",
            _ if self.permission == Some(false) => "No saved map here",
            _ => "No map available here",
        }
    }

    pub fn cancel(&mut self) {
        if let Some(w) = &mut self.worker {
            w.submit(None);
        }
        *self = Self {
            worker: self.worker.take(),
            ..Self::default()
        };
    }
    fn submit(&mut self, job: Job) {
        if self.worker.is_none() {
            self.worker = Worker::start()
        }
        if let Some(w) = &mut self.worker {
            self.waiting = true;
            w.submit(Some(job))
        } else {
            self.waiting = false;
            self.refresh = Some(Instant::now() + Duration::from_secs(60));
            self.issue = Some(Issue::Worker);
        }
    }
    pub fn update(
        &mut self,
        origin: Point,
        cam: Camera,
        style: usize,
        reuse: bool,
        corridor: Option<Camera>,
    ) {
        // Only a local coverage miss reaches this path. Ask the system
        // before DNS or HTTP. Cached tiles remain usable after a denial.
        if self.permission.is_none() {
            match violet::sys("consent net").trim() {
                "pending" => {
                    self.waiting = true;
                    return;
                }
                "allow" => self.permission = Some(true),
                _ => self.permission = Some(false),
            }
        }
        let tiles = vector::visible(origin, cam);
        let mut key = tiles.clone();
        key.sort();
        let view = View {
            corridor,
            origin,
            tiles: key,
            net: self.permission == Some(true),
            style,
        };
        if self.view.as_ref().is_some_and(|prev| {
            prev.origin == view.origin
                && prev.tiles == view.tiles
                && prev.net == view.net
                && prev.style == view.style
                && (corridor.is_none() || prev.corridor == corridor)
        }) && self.refresh.is_none_or(|t| t > Instant::now())
        {
            return;
        }
        self.refresh = None;
        self.view = Some(view.clone());
        self.submit(Job {
            reuse,
            view: View { tiles, ..view },
            cam,
            tones: Tones::drawn(super::sheets::STYLES[style].sheet.as_ref()),
        });
    }
    pub fn poll(&mut self) -> Option<Frame> {
        let frame = match self.worker.as_mut()?.poll() {
            Ok(Update::Base(f)) => f,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.waiting = false;
                self.worker = None;
                self.refresh = Some(Instant::now() + Duration::from_secs(60));
                self.issue = Some(Issue::Worker);
                return None;
            }
        };
        self.waiting = frame.preview;
        if !frame.preview {
            self.issue = frame.issue;
            self.refresh = frame.refresh;
        }
        Some(frame)
    }
}
