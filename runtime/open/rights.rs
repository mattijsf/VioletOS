//! In-flight SCM_RIGHTS on an AF_UNIX stream. Only the receiver owns its
//! inbox. A sender (including a sleeping sendmsg) cannot keep it alive.
use super::errno::{ENOMEM, EPIPE};
use super::FileRef;
use alloc::collections::VecDeque;
use alloc::rc::{Rc, Weak};
use alloc::vec::Vec;
use core::cell::RefCell;

// Two maximum messages per direction, four descriptor tables across the
// runtime. Include sleeping sends in both limits, even across fork/dup.
const LIMIT: usize = 2 * super::cmsg::SCM_MAX_FD;
const TOTAL: usize = 4096;
const ENOBUFS: i32 = -105;

#[derive(Default)]
pub struct Budget {
    live: usize,
    // Scratch space for iterative teardown. Reserved alongside the slots
    // so closing the last endpoint never needs to allocate.
    releasing: Vec<FileRef>,
    draining: bool,
}

struct Inbox {
    budget: Rc<RefCell<Budget>>,
    // One slot per reference. The marker preserves send boundaries when
    // recvmsg has room for some, but not all, of the waiting batches.
    queued: VecDeque<(FileRef, bool)>,
    reserved: usize,
}

pub struct End {
    rx: Rc<RefCell<Inbox>>,
    tx: Weak<RefCell<Inbox>>,
}

impl Drop for Inbox {
    fn drop(&mut self) {
        // Dropping a file can close another receiver. Let the outermost
        // drop drain all of them without recursing down the ownership graph.
        let mut budget = self.budget.borrow_mut();
        budget.live -= self.queued.len();
        budget.releasing.extend(self.queued.drain(..).map(|(f, _)| f));
        if budget.draining { return; }
        budget.draining = true;
        while let Some(file) = budget.releasing.pop() {
            drop(budget);
            drop(file);
            budget = self.budget.borrow_mut();
        }
        budget.draining = false;
    }
}

pub fn pair(budget: &Rc<RefCell<Budget>>) -> (End, End) {
    let inbox = || Rc::new(RefCell::new(Inbox {
        budget: budget.clone(), queued: VecDeque::new(), reserved: 0,
    }));
    let (a, b) = (inbox(), inbox());
    let tx = Rc::downgrade(&a);
    (End { rx: a, tx: Rc::downgrade(&b) }, End { rx: b, tx })
}

impl End {
    pub fn reserve(&self, files: Vec<FileRef>) -> Result<Pending, i32> {
        let to = self.tx.upgrade().ok_or(EPIPE)?;
        let mut q = to.borrow_mut();
        let needed = q.reserved + files.len();
        let budget = q.budget.clone();
        let mut total = budget.borrow_mut();
        if needed > LIMIT - q.queued.len() || files.len() > TOTAL - total.live {
            return Err(ENOBUFS);
        }
        let live = total.live + files.len();
        total.releasing.try_reserve(live).map_err(|_| ENOMEM)?;
        q.queued.try_reserve(needed).map_err(|_| ENOMEM)?;
        total.live = live;
        drop(total);
        q.reserved = needed;
        Ok(Pending { to: self.tx.clone(), budget, files: RefCell::new(files) })
    }

    /// Take whole batches together, splitting only an oversized first one.
    pub fn count(&self, room: usize) -> usize {
        let q = self.rx.borrow();
        let n = room.min(q.queued.len());
        (0..n).rev().find(|&i| q.queued[i].1).map_or(n, |i| i + 1)
    }

    pub fn take(&self, n: usize, files: &mut Vec<FileRef>) {
        let mut q = self.rx.borrow_mut();
        files.extend(q.queued.drain(..n).map(|(file, _)| file));
        q.budget.borrow_mut().live -= n;
    }
}

/// A wait owns its files and a reservation, never its destination. Cloning
/// a wait shares the reservation. Cancellation, exit and failed writes all
/// return the charge through Drop.
pub struct Pending {
    budget: Rc<RefCell<Budget>>,
    to: Weak<RefCell<Inbox>>,
    files: RefCell<Vec<FileRef>>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        let n = self.files.get_mut().len();
        self.budget.borrow_mut().live -= n;
        if let Some(to) = self.to.upgrade() {
            to.borrow_mut().reserved -= n;
        }
    }
}

impl Pending {
    /// Adding receiver -> file is safe iff the file does not already own
    /// the receiver, even indirectly. Follow only strong edges, visiting
    /// each inbox once. Check again after a wait, before writing any bytes.
    pub fn check(&self) -> Result<(), i32> {
        let to = self.to.upgrade().ok_or(EPIPE)?;
        let mut seen = Vec::new();
        let visit = |seen: &mut Vec<Rc<RefCell<Inbox>>>, f: &FileRef, direct: bool| {
            let file = f.borrow();
            let Some(end) = &file.unix_fds else { return Ok(()) };
            // Both ends of the carrier itself remain unsupported.
            if Rc::ptr_eq(&end.rx, &to) || (direct && Weak::ptr_eq(&end.tx, &self.to)) {
                return Err(super::cmsg::EOPNOTSUPP);
            }
            if !seen.iter().any(|rx| Rc::ptr_eq(rx, &end.rx)) {
                seen.try_reserve(1).map_err(|_| ENOMEM)?;
                seen.push(end.rx.clone());
            }
            Ok(())
        };
        for f in self.files.borrow().iter() {
            visit(&mut seen, f, true)?;
        }
        let mut next = 0;
        while next < seen.len() {
            let rx = seen[next].clone();
            next += 1;
            for (f, _) in &rx.borrow().queued {
                visit(&mut seen, f, false)?;
            }
        }
        Ok(())
    }

    /// The runtime serves one call at a time. Between check and commit no
    /// other call can change the graph or consume this reservation.
    pub fn commit(&self) {
        if let Some(to) = self.to.upgrade() {
            let mut q = to.borrow_mut();
            let files = self.files.take();
            let n = files.len();
            q.reserved -= n;
            for (i, f) in files.into_iter().enumerate() {
                q.queued.push_back((f, i + 1 == n));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(unix_fds: Option<End>) -> FileRef {
        Rc::new(RefCell::new(crate::File { unix_fds }))
    }

    #[test]
    fn reservations_and_queued_files_share_one_limit() {
        let budget = Default::default();
        let (tx, rx) = pair(&budget);
        let f = file(None);
        let half = LIMIT / 2;
        let a = tx.reserve(vec![f.clone(); half]).unwrap();
        let b = Rc::new(tx.reserve(vec![f.clone(); half]).unwrap());
        let wait = b.clone();
        drop(b);
        a.commit();
        assert!(matches!(tx.reserve(vec![f.clone()]), Err(ENOBUFS)));
        drop(wait);
        let c = tx.reserve(vec![f.clone(); half]).unwrap();
        c.commit();
        assert_eq!(rx.count(half + 1), half);
        let mut taken = Vec::with_capacity(1);
        rx.take(rx.count(1), &mut taken);
        assert_eq!(rx.count(half), half - 1);
        assert!(tx.reserve(vec![f.clone()]).is_ok());
        drop(rx);
        assert_eq!(budget.borrow().live, 0);
        assert_eq!(Rc::strong_count(&f), 2); // the caller and taken
        assert!(matches!(tx.reserve(vec![f]), Err(EPIPE)));
    }

    #[test]
    fn a_wait_stays_charged_after_receiver_close_until_cancelled() {
        let budget = Rc::new(RefCell::new(Budget { live: TOTAL - 1, ..Budget::default() }));
        let (tx, rx) = pair(&budget);
        let (other, _peer) = pair(&budget);
        let wait = tx.reserve(vec![file(None)]).unwrap();
        drop(rx);
        assert_eq!(wait.check(), Err(EPIPE));
        assert!(matches!(other.reserve(vec![file(None)]), Err(ENOBUFS)));
        drop(wait);
        assert!(other.reserve(vec![file(None)]).is_ok());
        assert_eq!(budget.borrow().live, TOTAL - 1);
    }

    #[test]
    fn a_pending_transfer_rechecks_reachability_without_making_a_cycle() {
        let budget = Default::default();
        let (a, ar) = pair(&budget);
        let (b, br) = pair(&budget);
        let (c, cr) = pair(&budget);
        let (x, y, z) = (file(Some(ar)), file(Some(br)), file(Some(cr)));
        let pending = c.reserve(vec![x.clone()]).unwrap();
        pending.check().unwrap();
        for (sender, target) in [(&a, &y), (&b, &z)] {
            let next = sender.reserve(vec![target.clone()]).unwrap();
            next.check().unwrap();
            next.commit();
        }
        assert_eq!(pending.check(), Err(crate::cmsg::EOPNOTSUPP));
        drop(pending);
        drop(y);
        drop(x);
        assert_eq!(budget.borrow().live, 0);
        assert_eq!(Rc::strong_count(&z), 1);
    }
}
