//! When the store's WAL is checkpointed, and by whom.
//!
//! All of it is decided from three counts of WAL frames (a frame is one
//! page a commit appended), which need no clock and no I/O to keep:
//!
//! - how many the WAL held at the last commit, which the commit reports;
//! - how many of them a checkpoint has copied into the database file, which
//!   each checkpoint reports;
//! - how many it held when the last checkpoint began.
//!
//! The rules ([`Schedule::due`], [`Schedule::commit_checkpoints`]):
//!
//! 1. **A WAL under the limit is left alone**, as it always was.
//! 2. **A pass at once** when the limit's worth of frames have been
//!    appended since the last pass began. This is the checkpoint SQLite
//!    made at the same point, moved to the checkpoint thread.
//! 3. **A follow-up pass** while the WAL is at the limit and holds a frame
//!    that is not in the database file yet, one `follow_up` after the last
//!    pass ended. Two things leave such frames. Commits made while a pass
//!    ran: the writer is not held up by a pass, so there usually are some,
//!    and the WAL cannot start again from its first frame until a pass
//!    finds none. And a reader: a passive checkpoint copies nothing a read
//!    still in progress has not seen, and has to come back for it.
//! 4. **The commit checkpoints** once the WAL is at the backstop, as every
//!    commit past the limit used to. That is the bound on the WAL's size:
//!    it does not depend on the thread running at all.
//!
//! Rule 2 counts from where the last pass began and not from what it
//! copied, so a pass that copied nothing (a reader, an error) is followed
//! by rule 3's wait and not by another pass at once.
//!
//! A count that goes down means the WAL started again from its first
//! frame, and everything known about the old one is dropped.
//!
//! A count that does not go down is taken for the same WAL, also after a
//! pass that copied all of it. The WAL can start again then, but it does so
//! only if no read that began before the pass ended is still open at the
//! next commit; otherwise the commit appends, and the counts read the same
//! either way (1,100 copied, then 1,300: 200 more frames, or a new WAL of
//! 1,300). Taking it for a new WAL would make every commit that appends
//! behind such a read a pass at once, which is what rule 3's wait is there
//! to prevent, and reads that overlap commits are the usual case on a busy
//! store. Taken for the same WAL, the one case that is counted wrongly is a
//! new WAL whose first commit alone is larger than all of the last: its
//! pass comes with the follow-up, a wait at most, and that pass reports the
//! real counts.

use std::time::{Duration, Instant};

use crate::store::diagnostics::checkpoint::Frames;

/// The sizes and the wait the rules above are stated in.
#[derive(Debug, Clone, Copy)]
pub(in crate::store) struct Limits {
    /// Frames appended since the last pass that ask for one at once, and
    /// the WAL size under which nothing is checkpointed.
    pub(in crate::store) pass_frames: u32,
    /// The WAL size at which a commit checkpoints it itself.
    pub(in crate::store) commit_frames: u32,
    /// How long after a pass the next one follows while frames are left.
    pub(in crate::store) follow_up: Duration,
}

/// When the checkpoint thread's next pass is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Due {
    /// Now.
    Now,
    /// Not before this, and then only if nothing changes meanwhile.
    At(Instant),
    /// Not until a commit changes things.
    Never,
}

#[derive(Debug)]
pub(super) struct Schedule {
    limits: Limits,
    /// Frames in the WAL at the last commit.
    wal: u32,
    /// How many of the WAL's frames are known to be in the database file.
    checkpointed: u32,
    /// Frames in the WAL when the last checkpoint began.
    examined: u32,
    /// When the last checkpoint ended, if there has been one.
    last_ended: Option<Instant>,
}

impl Schedule {
    pub(super) fn new(limits: Limits) -> Self {
        Self {
            limits,
            wal: 0,
            checkpointed: 0,
            examined: 0,
            last_ended: None,
        }
    }

    /// A commit left the WAL holding `wal_frames`.
    pub(super) fn committed(&mut self, wal_frames: u32) {
        if wal_frames < self.checkpointed.max(self.examined) {
            // Fewer than a checkpoint has already seen: this is a new WAL.
            self.checkpointed = 0;
            self.examined = 0;
        }
        self.wal = wal_frames;
    }

    /// Frames in the WAL at the last commit.
    #[cfg(test)]
    pub(super) fn wal_frames(&self) -> u32 {
        self.wal
    }

    /// Whether the WAL is large enough to checkpoint at all (rule 1).
    pub(super) fn at_limit(&self) -> bool {
        self.wal >= self.limits.pass_frames
    }

    /// Whether the WAL is large enough for the commit to checkpoint it
    /// itself (rule 4).
    pub(super) fn commit_checkpoints(&self) -> bool {
        self.wal >= self.limits.commit_frames
    }

    /// The WAL size at which a commit checkpoints.
    pub(super) fn commit_frames(&self) -> u32 {
        self.limits.commit_frames
    }

    /// How many of the WAL's frames are known to be in the database file.
    pub(super) fn checkpointed(&self) -> u32 {
        self.checkpointed
    }

    /// When the checkpoint thread should next make a pass (rules 1 to 3).
    pub(super) fn due(&self) -> Due {
        if !self.at_limit() {
            return Due::Never;
        }
        let unexamined = self
            .wal
            .saturating_sub(self.checkpointed.max(self.examined));
        if unexamined >= self.limits.pass_frames {
            return Due::Now;
        }
        if self.wal <= self.checkpointed {
            return Due::Never;
        }
        match self.last_ended {
            Some(ended) => Due::At(ended + self.limits.follow_up),
            // The first pass there has been is still running, and is
            // followed up from when it ends.
            None => Due::Never,
        }
    }

    /// A checkpoint is about to run. The WAL's size at the last commit,
    /// which is what the checkpoint is for.
    pub(super) fn began(&mut self) -> u32 {
        self.examined = self.wal;
        self.wal
    }

    /// The checkpoint that [`Self::began`] ended at `now`. `frames` is what
    /// it reported, or `None` if it failed.
    pub(super) fn ended(&mut self, now: Instant, frames: Option<Frames>) {
        self.last_ended = Some(now);
        if let Some(frames) = frames {
            self.checkpointed = frames.checkpointed;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FOLLOW_UP: Duration = Duration::from_secs(1);

    fn schedule() -> Schedule {
        Schedule::new(Limits {
            pass_frames: 1000,
            commit_frames: 4000,
            follow_up: FOLLOW_UP,
        })
    }

    /// A pass over the WAL as it stood at the last commit, which copied
    /// `checkpointed` of its frames, ending at `now`.
    fn pass(schedule: &mut Schedule, now: Instant, checkpointed: u32) {
        let wal_frames = schedule.began();
        schedule.ended(
            now,
            Some(Frames {
                wal_frames,
                checkpointed,
            }),
        );
    }

    #[test]
    fn nothing_is_due_under_the_limit_and_a_pass_is_due_at_it() {
        let mut schedule = schedule();
        assert_eq!(schedule.due(), Due::Never);
        schedule.committed(999);
        assert_eq!(schedule.due(), Due::Never);
        assert!(!schedule.at_limit());
        schedule.committed(1000);
        assert_eq!(schedule.due(), Due::Now);
        assert!(schedule.at_limit());
        assert!(!schedule.commit_checkpoints());
    }

    /// A pass that copied everything, with no commit since, leaves nothing
    /// to do: the next commit starts the WAL again.
    #[test]
    fn a_pass_that_left_nothing_is_not_followed_up() {
        let mut schedule = schedule();
        schedule.committed(1003);
        pass(&mut schedule, Instant::now(), 1003);
        assert_eq!(schedule.due(), Due::Never);
        assert_eq!(schedule.checkpointed(), 1003);
    }

    /// Commits made while a pass ran are picked up by a follow-up, not at
    /// once: one pass per commit would sync the disk for every commit.
    #[test]
    fn frames_committed_during_a_pass_get_a_follow_up_after_the_wait() {
        let mut schedule = schedule();
        let ended = Instant::now();
        schedule.committed(1003);
        schedule.began();
        schedule.committed(1040);
        schedule.ended(
            ended,
            Some(Frames {
                wal_frames: 1003,
                checkpointed: 1003,
            }),
        );
        assert_eq!(schedule.due(), Due::At(ended + FOLLOW_UP));
        // More commits do not bring it forward...
        schedule.committed(1900);
        assert_eq!(schedule.due(), Due::At(ended + FOLLOW_UP));
        // ...until there is a limit's worth of them.
        schedule.committed(2003);
        assert_eq!(schedule.due(), Due::Now);
    }

    /// Commits during the very first pass have no earlier pass to count
    /// the wait from. They wait for that pass to end, and are not taken
    /// for a pass due at once.
    #[test]
    fn frames_committed_during_the_first_pass_wait_for_it_to_end() {
        let mut schedule = schedule();
        schedule.committed(1003);
        assert_eq!(schedule.began(), 1003);
        schedule.committed(1040);
        assert_eq!(schedule.due(), Due::Never);
        let ended = Instant::now();
        schedule.ended(
            ended,
            Some(Frames {
                wal_frames: 1003,
                checkpointed: 1003,
            }),
        );
        assert_eq!(schedule.due(), Due::At(ended + FOLLOW_UP));
    }

    /// A reader holds a passive checkpoint back. The thread comes back for
    /// the rest after the wait; a pass at once would be a loop of passes
    /// that copy nothing.
    #[test]
    fn a_pass_a_reader_held_back_is_retried_after_the_wait() {
        let mut schedule = schedule();
        let ended = Instant::now();
        schedule.committed(1200);
        pass(&mut schedule, ended, 300);
        assert_eq!(schedule.due(), Due::At(ended + FOLLOW_UP));
        // The retry copies nothing either: again after the wait.
        let again = ended + FOLLOW_UP;
        pass(&mut schedule, again, 300);
        assert_eq!(schedule.due(), Due::At(again + FOLLOW_UP));
        // The reader goes, and the retry leaves nothing.
        pass(&mut schedule, again + FOLLOW_UP, 1200);
        assert_eq!(schedule.due(), Due::Never);
    }

    #[test]
    fn a_pass_that_failed_is_retried_after_the_wait() {
        let mut schedule = schedule();
        let ended = Instant::now();
        schedule.committed(1200);
        schedule.began();
        schedule.ended(ended, None);
        assert_eq!(schedule.due(), Due::At(ended + FOLLOW_UP));
        assert_eq!(schedule.checkpointed(), 0);
    }

    /// The commit takes over at the backstop whatever the thread has done,
    /// and gives up again once the WAL has started over.
    #[test]
    fn the_commit_checkpoints_from_the_backstop_until_the_wal_starts_again() {
        let mut schedule = schedule();
        schedule.committed(3999);
        assert!(!schedule.commit_checkpoints());
        schedule.committed(4000);
        assert!(schedule.commit_checkpoints());
        assert_eq!(schedule.commit_frames(), 4000);
        pass(&mut schedule, Instant::now(), 4000);
        // Still that large until a commit says otherwise.
        assert!(schedule.commit_checkpoints());
        schedule.committed(3);
        assert!(!schedule.commit_checkpoints());
        assert!(!schedule.at_limit());
    }

    /// A smaller count is a new WAL: what was known of the old one would
    /// otherwise hide the new one's frames from rule 2.
    #[test]
    fn a_wal_that_started_again_is_counted_from_nothing() {
        let mut schedule = schedule();
        schedule.committed(1500);
        pass(&mut schedule, Instant::now(), 1500);
        schedule.committed(4);
        assert_eq!(schedule.checkpointed(), 0);
        assert_eq!(schedule.due(), Due::Never);
        schedule.committed(1000);
        assert_eq!(schedule.due(), Due::Now);
    }

    /// A pass that copied the whole WAL does not mean the next commit
    /// starts a new one: a read still open from before the pass ended makes
    /// SQLite append. The commit's frames are then a few more to follow up,
    /// not a WAL's worth to pass over at once, so what is known is kept.
    #[test]
    fn a_commit_appended_after_a_pass_that_left_nothing_is_followed_up() {
        let mut schedule = schedule();
        let ended = Instant::now();
        schedule.committed(1100);
        pass(&mut schedule, ended, 1100);
        // A read holds the WAL: this commit's 5 frames go on its end.
        schedule.committed(1105);
        assert_eq!(schedule.checkpointed(), 1100);
        assert_eq!(schedule.due(), Due::At(ended + FOLLOW_UP));
        // And so does each commit after it, until there is a limit's worth.
        schedule.committed(1110);
        assert_eq!(schedule.due(), Due::At(ended + FOLLOW_UP));
        schedule.committed(2100);
        assert_eq!(schedule.due(), Due::Now);
    }

    /// One commit can be larger than the whole of the last WAL, and then
    /// the count never went down: the same counts as the appended commits
    /// above. What is known is stale until a pass corrects it, and the
    /// follow-up makes that pass.
    #[test]
    fn a_new_wal_larger_than_the_last_is_put_right_by_the_follow_up() {
        let mut schedule = schedule();
        let ended = Instant::now();
        schedule.committed(1100);
        pass(&mut schedule, ended, 1100);
        // The WAL started again and this one commit wrote 1,300 frames.
        schedule.committed(1300);
        assert_eq!(schedule.due(), Due::At(ended + FOLLOW_UP));
        // The pass reports what is really in the database file.
        pass(&mut schedule, ended + FOLLOW_UP, 1300);
        assert_eq!(schedule.checkpointed(), 1300);
        assert_eq!(schedule.due(), Due::Never);
    }
}
