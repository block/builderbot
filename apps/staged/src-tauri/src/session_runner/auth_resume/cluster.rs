//! What the agent's other sessions show of its credential, read for a
//! session whose turn the agent ended with `auth_required` and whose wait
//! is over ([`read`]).
//!
//! Each of the others (a peer) is in one of these standings, read off its
//! transcript (`Store::credential_signs`), whether it still runs, and how
//! its run ended if it does not:
//!
//! - Answered: its provider answered it at or after this session's turn
//!   failed, and has not refused it since. An answer followed by a refusal
//!   is no answer: it was to a request made while the credential still
//!   worked, and can arrive after another session has already been refused.
//! - Refused again: it was resumed, and its fresh agent was refused after
//!   this session's turn failed, with no answer first. Either at its
//!   prompt, which the transcript records, or before it (`session/load`,
//!   `session/new`, `authenticate`), which leaves the transcript ending at
//!   the resume prompt and the run failed with the driver's `auth_required`
//!   sentence on its row ([`PeerRun::FailedOnAuth`]). A fresh agent reads
//!   the credential anew, so this is the credential still not working.
//! - Resuming: it was refused and has been sent its resume prompt, and its
//!   fresh agent has not been answered or refused yet.
//! - Working: it runs and has recorded nothing either way since the
//!   failure. It may yet be answered, or refused.
//! - Waiting: it was refused and has started nothing since, and it still
//!   runs: it is sitting out the wait this session sat out.
//! - Resume failed: it was resumed after this session's turn failed, and
//!   its run then ended by itself some other way with no answer recorded:
//!   the agent could not be started, a setup step timed out, the agent
//!   died, its prompt failed on another error, or the run was paused for a
//!   rate limit or a network failure. None of that says anything of the
//!   credential.
//! - Refused: it was refused and will not be resumed: it failed, or its
//!   resume was stopped, or its resume was made before this session's turn
//!   failed and has ended since.
//! - Gone: it stopped running with nothing recorded either way.
//!
//! The reading, by the first of these that holds:
//!
//! 1. A peer answered, more recently than any was refused again: the
//!    credential works, and the session is resumed.
//! 2. A peer was refused again: the session fails with its agent's error.
//! 3. A peer is resuming, or working: unsettled. What that peer records
//!    next decides, and the session asks again.
//! 4. No peer was refused: there is nothing to wait for, and nothing that
//!    says the refusal was anything but the agent's own.
//! 5. More than [`HANDOVERS`] peers' resumes failed: the session fails with
//!    its agent's error. Rule 6 hands the probe on after a resume that
//!    failed with nothing shown, and without a limit an agent that cannot
//!    be started would be launched once per session.
//! 6. Every peer still running was refused and waits. When sessions are
//!    refused together none of them makes a request, so none can show the
//!    others anything, and one has to try: the probe. It is the one refused
//!    first, by the id of the row that records its refusal, which orders
//!    the refusals the same way for every session that reads them. The
//!    probe is resumed; the rest are unsettled and ask again, and get their
//!    answer from the probe's fresh agent by rule 1 or 2. A probe whose
//!    resume failed (or was stopped) is no longer waiting, so the session
//!    refused next is the probe in its place.
//!
//! What a cluster refused whole costs, then. A sign-out: one agent launch,
//! the probe's, whether its fresh agent is refused at the prompt or before
//! it. A refresh that failed for all of them at once: the probe finds the
//! credential working and every session is resumed. A probe that fails for
//! a reason of its own: the cluster is not failed on it, since it showed
//! nothing of the credential, and one more session tries. If that one
//! fails the same way the rest fail with their own errors: two launches at
//! the most that end with nothing shown, however many sessions wait.
//!
//! Rule 2 comes before rule 3: a refusal of a fresh agent is the answer the
//! cluster was waiting for, whoever else is still working. Rule 5 comes
//! after rules 1 and 3: a peer's answer is evidence whatever became of
//! another's resume, and a peer still working or resuming may yet give one.
//! Rule 3 comes before rule 6 so that the probe starts only once every peer
//! that still runs has been refused: its fresh agent's answer is then later
//! than each of their failures, and speaks for all of them.
//!
//! "After this session's turn failed", for a resume: the resume prompt's
//! row was stored at or after the failure, or after the row that records
//! this session's own refusal, which is stored a moment before the turn
//! ends. A resume from before that, of an earlier run say, whose session
//! has run again since and failed, says nothing about this failure: that
//! peer is one more that was refused.

use crate::store::{CredentialSigns, RowMark, SinceRefusal};

/// How many times rule 6 hands the probe on after a resume that failed
/// with nothing shown of the credential (see the module docs).
pub(super) const HANDOVERS: usize = 1;

/// Another session of the agent, as [`read`] is given it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Peer {
    pub(super) session_id: String,
    pub(super) signs: CredentialSigns,
    pub(super) run: PeerRun,
}

/// What has become of a peer's run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PeerRun {
    /// The session still runs: its row is `running` and this process has a
    /// run for it, or had one when the row was read.
    Running,
    /// Its run failed (the row's status is `error`) and the row's error is
    /// the driver's sentence for an agent that answered `auth_required`.
    /// A peer is a session that was working when this session's turn
    /// failed, or still is, so the run failed after that.
    FailedOnAuth,
    /// Its run failed with any other error, or was paused to be resumed
    /// automatically, which is how a run ends that failed on a rate limit
    /// or on the network.
    Failed,
    /// It ended any other way (completed, or stopped by its user), or how
    /// it ended was not read, which is so for a session that was not
    /// resumed, or its row is `running` with no run of this process behind
    /// it.
    Ended,
}

/// What the peers show (see the module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Reading {
    /// Session `by` was answered by its provider after the failure.
    SeenWorking { by: String },
    /// Session `by` was resumed after the failure and refused again.
    RefusedAgain { by: String },
    /// Sessions `by` were each resumed after the failure and each run
    /// failed with nothing shown of the credential: more than the probe is
    /// handed on for.
    ResumesFailed { by: Vec<String> },
    /// Every peer still running was refused, and this session first: it is
    /// the one to find out. `refused` is how many peers were, and `after`
    /// the session whose resume failed with nothing shown, when this
    /// session finds out in its place.
    Probe {
        refused: usize,
        after: Option<String>,
    },
    /// Nothing shows either way yet.
    Unsettled(Unsettled),
    /// Nothing shows either way, and no peer is left that could.
    NothingToWaitFor,
}

/// Why a reading is not settled: what the session is waiting for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Unsettled {
    /// A resumed peer's fresh agent has yet to be answered or refused.
    Resuming { session_id: String },
    /// `count` peers are still working with nothing recorded since.
    Working { count: usize },
    /// Every peer was refused, and `session_id`, refused before this
    /// session, is the one to find out.
    Following { session_id: String },
}

impl Unsettled {
    pub(super) fn describe(&self) -> String {
        match self {
            Self::Resuming { session_id } => format!(
                "session {session_id} of the agent is being resumed and has not been answered \
                 or refused yet"
            ),
            Self::Working { count } => format!(
                "{count} other session(s) of the agent are still working and have recorded \
                 nothing since"
            ),
            Self::Following { session_id } => format!(
                "every other session of the agent was refused too, and session {session_id}, \
                 refused first, is the one to be resumed to find out"
            ),
        }
    }
}

enum Standing {
    /// By the id of the answer's row.
    Answered(i64),
    /// By the id of the second refusal's row. For a fresh agent refused
    /// before its prompt, which has no such row, by the id of the resume
    /// prompt's: the refusal came after it, and how long after is not
    /// recorded, so an answer newer than the prompt outweighs it.
    RefusedAgain(i64),
    Resuming,
    ResumeFailed,
    Working,
    /// By the id of the refusal's row.
    Waiting(i64),
    Refused,
    Gone,
}

fn standing(peer: &Peer, failed_at: i64, own_refusal: Option<i64>) -> Standing {
    let Some(refusal) = peer.signs.refused else {
        return match peer.signs.answered {
            Some(answer) if answer.created_at >= failed_at => Standing::Answered(answer.id),
            _ if peer.run == PeerRun::Running => Standing::Working,
            _ => Standing::Gone,
        };
    };
    if refusal.of_prompt && refusal.at.created_at >= failed_at {
        return Standing::RefusedAgain(refusal.at.id);
    }
    // Whether a resume prompt was sent after this session's turn failed
    // (see the module docs).
    let since_failure = |sent: RowMark| {
        sent.created_at >= failed_at || own_refusal.is_some_and(|own| sent.id > own)
    };
    match (refusal.since, peer.run) {
        (SinceRefusal::PromptSent(_), PeerRun::Running) => Standing::Resuming,
        // The resume's run failed, and the transcript holds nothing of its
        // fresh agent: no answer (the refusal would not be reported) and
        // no refusal of the resume prompt (`of_prompt`, above). What the
        // run failed on is all there is to go by.
        (SinceRefusal::PromptSent(sent), PeerRun::FailedOnAuth) if since_failure(sent) => {
            Standing::RefusedAgain(sent.id)
        }
        (SinceRefusal::PromptSent(sent), PeerRun::Failed) if since_failure(sent) => {
            Standing::ResumeFailed
        }
        (SinceRefusal::OtherMessage, PeerRun::Running) => Standing::Working,
        // A message that was not the resume began a turn of the user's
        // own, which ended with nothing recorded.
        (SinceRefusal::OtherMessage, _) => Standing::Gone,
        // A session resumed once already has no second resume to wait for.
        (SinceRefusal::Nothing, PeerRun::Running) if !refusal.of_prompt => {
            Standing::Waiting(refusal.at.id)
        }
        // Refused, and not to be resumed: it ended while it waited, or its
        // resume was stopped, or its resume is from before this session's
        // turn failed and whatever ended since was not that resume.
        (SinceRefusal::Nothing | SinceRefusal::PromptSent(_), _) => Standing::Refused,
    }
}

fn keep_newest<'a>(held: &mut Option<(i64, &'a Peer)>, id: i64, peer: &'a Peer) {
    if held.map_or(true, |(newest, _)| id > newest) {
        *held = Some((id, peer));
    }
}

/// What `peers` show of the agent's credential to a session whose turn
/// failed at `failed_at` (`store::now_timestamp`). `own_refusal` is the id
/// of the row that records this session's refusal; a session with none is
/// never ahead of a waiting peer.
pub(super) fn read(failed_at: i64, own_refusal: Option<i64>, peers: &[Peer]) -> Reading {
    let mut answered: Option<(i64, &Peer)> = None;
    let mut refused_again: Option<(i64, &Peer)> = None;
    let mut resuming: Option<&Peer> = None;
    let mut resumes_failed: Vec<&Peer> = Vec::new();
    let mut working = 0;
    let mut first_waiting: Option<(i64, &Peer)> = None;
    let mut refused = 0;
    for peer in peers {
        match standing(peer, failed_at, own_refusal) {
            Standing::Answered(id) => keep_newest(&mut answered, id, peer),
            Standing::RefusedAgain(id) => keep_newest(&mut refused_again, id, peer),
            Standing::Resuming => resuming = resuming.or(Some(peer)),
            Standing::ResumeFailed => {
                refused += 1;
                resumes_failed.push(peer);
            }
            Standing::Working => working += 1,
            Standing::Waiting(id) => {
                refused += 1;
                if first_waiting.map_or(true, |(first, _)| id < first) {
                    first_waiting = Some((id, peer));
                }
            }
            Standing::Refused => refused += 1,
            Standing::Gone => {}
        }
    }

    match (answered, refused_again) {
        (Some((answer, peer)), again) if again.map_or(true, |(refusal, _)| answer > refusal) => {
            return Reading::SeenWorking {
                by: peer.session_id.clone(),
            };
        }
        (_, Some((_, peer))) => {
            return Reading::RefusedAgain {
                by: peer.session_id.clone(),
            };
        }
        _ => {}
    }
    if let Some(peer) = resuming {
        return Reading::Unsettled(Unsettled::Resuming {
            session_id: peer.session_id.clone(),
        });
    }
    if working > 0 {
        return Reading::Unsettled(Unsettled::Working { count: working });
    }
    if refused == 0 {
        return Reading::NothingToWaitFor;
    }
    if resumes_failed.len() > HANDOVERS {
        return Reading::ResumesFailed {
            by: resumes_failed
                .iter()
                .map(|peer| peer.session_id.clone())
                .collect(),
        };
    }
    match first_waiting {
        Some((first, peer)) if first < own_refusal.unwrap_or(i64::MAX) => {
            Reading::Unsettled(Unsettled::Following {
                session_id: peer.session_id.clone(),
            })
        }
        _ => Reading::Probe {
            refused,
            after: resumes_failed.last().map(|peer| peer.session_id.clone()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{CredentialRefusal, RowMark};

    /// When the session's turn failed. Rows marked later came after it.
    const FAILED_AT: i64 = 1_000;
    /// The row that records the session's own refusal.
    const OWN_REFUSAL: i64 = 50;

    fn mark(id: i64) -> RowMark {
        RowMark {
            id,
            created_at: FAILED_AT - OWN_REFUSAL + id,
        }
    }

    fn peer(name: &str, running: bool, signs: CredentialSigns) -> Peer {
        Peer {
            session_id: name.to_string(),
            signs,
            run: if running {
                PeerRun::Running
            } else {
                PeerRun::Ended
            },
        }
    }

    /// The resume prompt, stored in row `id`.
    fn sent(id: i64) -> SinceRefusal {
        SinceRefusal::PromptSent(mark(id))
    }

    /// A peer that was refused at row `id`, was sent its resume prompt
    /// after this session's turn failed, and whose run then failed, on an
    /// error that was not `auth_required`, with nothing more in its
    /// transcript.
    fn resume_failed(name: &str, id: i64) -> Peer {
        Peer {
            run: PeerRun::Failed,
            ..peer(name, false, refused(id, false, sent(id + 30)))
        }
    }

    /// This session is the one to find out, with `refused` peers refused
    /// and none of their resumes failed.
    fn probe(refused: usize) -> Reading {
        Reading::Probe {
            refused,
            after: None,
        }
    }

    /// This session finds out in place of `after`, whose resume failed.
    fn probe_after(refused: usize, after: &str) -> Reading {
        Reading::Probe {
            refused,
            after: Some(after.to_string()),
        }
    }

    fn answered(id: i64) -> CredentialSigns {
        CredentialSigns {
            answered: Some(mark(id)),
            refused: None,
        }
    }

    fn refused(id: i64, of_prompt: bool, since: SinceRefusal) -> CredentialSigns {
        CredentialSigns {
            answered: Some(mark(1)),
            refused: Some(CredentialRefusal {
                at: mark(id),
                of_prompt,
                since,
            }),
        }
    }

    /// Refused and sitting out its wait.
    fn waiting(name: &str, id: i64) -> Peer {
        peer(name, true, refused(id, false, SinceRefusal::Nothing))
    }

    fn reading(peers: &[Peer]) -> Reading {
        read(FAILED_AT, Some(OWN_REFUSAL), peers)
    }

    fn unsettled(peers: &[Peer]) -> Unsettled {
        match reading(peers) {
            Reading::Unsettled(why) => why,
            other => panic!("unsettled: {other:?}"),
        }
    }

    #[test]
    fn a_peer_answered_after_the_failure_shows_the_credential_working() {
        let peers = [waiting("b", 40), peer("c", true, answered(60))];

        assert_eq!(
            reading(&peers),
            Reading::SeenWorking {
                by: "c".to_string()
            }
        );
        // Whether it still runs or not: what it recorded stands.
        assert_eq!(
            reading(&[peer("c", false, answered(60))]),
            Reading::SeenWorking {
                by: "c".to_string()
            }
        );
    }

    #[test]
    fn an_answer_from_before_the_failure_shows_nothing() {
        assert_eq!(
            unsettled(&[peer("c", true, answered(49))]),
            Unsettled::Working { count: 1 }
        );
        assert_eq!(
            reading(&[peer("c", false, answered(49))]),
            Reading::NothingToWaitFor
        );
    }

    /// The store reports a refusal only when it came after the session's
    /// last answer, so a peer answered and then refused is a refused peer.
    #[test]
    fn a_peer_refused_after_its_answer_does_not_show_the_credential_working() {
        let stale = CredentialSigns {
            answered: Some(mark(60)),
            refused: Some(CredentialRefusal {
                at: mark(70),
                of_prompt: false,
                since: SinceRefusal::Nothing,
            }),
        };

        // Still running, it waits as this session did, and this session
        // was refused first.
        assert_eq!(reading(&[peer("b", true, stale)]), probe(1));
    }

    #[test]
    fn a_resumed_peer_refused_again_after_the_failure_fails_the_session() {
        let again = peer("a", true, refused(70, true, SinceRefusal::Nothing));

        assert_eq!(
            reading(&[again.clone(), waiting("b", 60)]),
            Reading::RefusedAgain {
                by: "a".to_string()
            }
        );
        // An answer older than that refusal does not outweigh it; a newer
        // one does.
        assert_eq!(
            reading(&[again.clone(), peer("c", true, answered(65))]),
            Reading::RefusedAgain {
                by: "a".to_string()
            }
        );
        assert_eq!(
            reading(&[again, peer("c", true, answered(75))]),
            Reading::SeenWorking {
                by: "c".to_string()
            }
        );
    }

    /// A fresh agent refused before this session's turn failed says nothing
    /// of the credential since: that peer is one more that was refused.
    #[test]
    fn a_resumed_peer_refused_before_the_failure_is_only_a_refused_peer() {
        let earlier = peer("a", false, refused(45, true, SinceRefusal::Nothing));

        assert_eq!(reading(std::slice::from_ref(&earlier)), probe(1));
        // Still running, it has spent its resume and is not waited for.
        assert_eq!(
            reading(&[Peer {
                run: PeerRun::Running,
                ..earlier.clone()
            }]),
            probe(1)
        );
        // Nor does its run having failed since make it a resume that
        // found nothing: the refusal is what it found, and when.
        assert_eq!(
            reading(&[Peer {
                run: PeerRun::Failed,
                ..earlier
            }]),
            probe(1)
        );
    }

    #[test]
    fn a_peer_being_resumed_is_waited_for() {
        let resuming = peer("a", true, refused(40, false, sent(60)));

        assert_eq!(
            unsettled(&[resuming.clone(), waiting("b", 60)]),
            Unsettled::Resuming {
                session_id: "a".to_string()
            }
        );
        // One whose resume was stopped, or finished with nothing shown, is
        // not: the next session in line finds out.
        assert_eq!(
            reading(&[Peer {
                run: PeerRun::Ended,
                ..resuming
            }]),
            probe(1)
        );
    }

    /// The probe's fresh agent was refused before it was sent a prompt
    /// (`session/load`, say): its run failed with the driver's
    /// `auth_required` sentence, and its transcript holds the resume prompt
    /// and nothing after it. That is the credential refused again, as much
    /// as a refused prompt is, and the session fails on it.
    #[test]
    fn a_peer_whose_resume_was_refused_before_its_prompt_was_refused_again() {
        let refused_at_setup = Peer {
            run: PeerRun::FailedOnAuth,
            ..resume_failed("a", 40)
        };
        let again = Reading::RefusedAgain {
            by: "a".to_string(),
        };

        assert_eq!(reading(std::slice::from_ref(&refused_at_setup)), again);
        // Whoever else waits, and whoever is still working: a fresh
        // agent's refusal is what the cluster was waiting for.
        assert_eq!(
            reading(&[refused_at_setup.clone(), waiting("b", 45)]),
            again
        );
        assert_eq!(
            reading(&[refused_at_setup.clone(), peer("c", true, answered(49))]),
            again
        );
        // The refusal came after the resume prompt (row 70 here), and how
        // long after is not recorded: an answer older than the prompt does
        // not outweigh it, and a newer one does.
        assert_eq!(
            reading(&[refused_at_setup.clone(), peer("c", true, answered(65))]),
            again
        );
        assert_eq!(
            reading(&[refused_at_setup, peer("c", true, answered(75))]),
            Reading::SeenWorking {
                by: "c".to_string()
            }
        );
    }

    /// The probe's run failed on something else: its agent could not be
    /// started, a setup step timed out, its prompt failed on another
    /// error. That shows nothing of the credential, so the cluster is not
    /// failed on it: the session refused next finds out in its place.
    #[test]
    fn a_peer_whose_resume_failed_another_way_hands_the_probe_on() {
        let failed = resume_failed("a", 40);

        // Alone with it, or refused before every peer that waits.
        assert_eq!(reading(std::slice::from_ref(&failed)), probe_after(1, "a"));
        assert_eq!(
            reading(&[failed.clone(), waiting("b", 60)]),
            probe_after(2, "a")
        );
        // A peer refused before this session is next in line, not this
        // one.
        assert_eq!(
            unsettled(&[failed.clone(), waiting("b", 45)]),
            Unsettled::Following {
                session_id: "b".to_string()
            }
        );
        assert_eq!(
            read(FAILED_AT, None, &[failed, waiting("b", 45)]),
            Reading::Unsettled(Unsettled::Following {
                session_id: "b".to_string()
            })
        );
    }

    /// The probe is handed on once. A second resume that fails with
    /// nothing shown ends it: the rest fail with their own errors, and a
    /// run of failing probes costs two launches, not one per session.
    #[test]
    fn the_probe_is_handed_on_once_after_a_failed_resume_and_no_further() {
        let two = [resume_failed("a", 40), resume_failed("b", 45)];
        let failed = Reading::ResumesFailed {
            by: vec!["a".to_string(), "b".to_string()],
        };

        assert_eq!(reading(&two), failed);
        // Whoever was refused first among those that wait: none of them
        // is the next probe, and nor is this session.
        let [a, b] = two;
        assert_eq!(reading(&[a.clone(), b.clone(), waiting("c", 60)]), failed);
        assert_eq!(reading(&[a.clone(), b.clone(), waiting("c", 48)]), failed);
        assert_eq!(
            read(FAILED_AT, None, &[a.clone(), b.clone(), waiting("c", 48)]),
            failed
        );
        // A resume its user stopped is not one that failed: it does not
        // count towards the limit, and the next in line still finds out.
        let stopped = Peer {
            run: PeerRun::Ended,
            ..b.clone()
        };
        assert_eq!(reading(&[a.clone(), stopped]), probe_after(2, "a"));
        // A third failure changes nothing.
        assert_eq!(
            reading(&[a, b, resume_failed("c", 48)]),
            Reading::ResumesFailed {
                by: vec!["a".to_string(), "b".to_string(), "c".to_string()],
            }
        );
    }

    #[test]
    fn failed_resumes_do_not_outweigh_an_answer_or_end_the_wait_for_one() {
        let failed = [resume_failed("a", 40), resume_failed("b", 45)];
        let with = |peer: Peer| {
            let mut peers = failed.to_vec();
            peers.push(peer);
            peers
        };

        // A peer's answer after the failure is evidence whatever became
        // of the others' resumes.
        assert_eq!(
            reading(&with(peer("c", true, answered(60)))),
            Reading::SeenWorking {
                by: "c".to_string()
            }
        );
        // A peer still working, or one being resumed, may yet give one.
        assert_eq!(
            unsettled(&with(peer("c", true, answered(49)))),
            Unsettled::Working { count: 1 }
        );
        assert_eq!(
            unsettled(&with(peer("d", true, refused(48, false, sent(65))))),
            Unsettled::Resuming {
                session_id: "d".to_string()
            }
        );
        // A refusal says more than launches that found nothing.
        assert_eq!(
            reading(&with(peer(
                "d",
                false,
                refused(70, true, SinceRefusal::Nothing)
            ))),
            Reading::RefusedAgain {
                by: "d".to_string()
            }
        );
    }

    /// A resume from before this session's turn failed says nothing about
    /// this failure, however the session's run has ended since: a peer
    /// resumed in an earlier run, messaged by its user since, and failed
    /// again (the store reports the resume prompt whatever was sent after
    /// it) is one more peer that was refused. It is not a probe that
    /// failed, and not a fresh agent refused again.
    #[test]
    fn a_resume_from_before_the_failure_is_only_a_refused_peer() {
        // The resume prompt in row 45, before this session's refusal (row
        // 50) and its turn's end.
        let earlier = |run| Peer {
            run,
            ..peer("a", false, refused(40, false, sent(45)))
        };

        assert_eq!(reading(&[earlier(PeerRun::Failed)]), probe(1));
        assert_eq!(reading(&[earlier(PeerRun::FailedOnAuth)]), probe(1));
        assert_eq!(reading(&[earlier(PeerRun::Ended)]), probe(1));
        // It does not count towards the limit on handing the probe on.
        assert_eq!(
            reading(&[earlier(PeerRun::Failed), resume_failed("b", 45)]),
            probe_after(2, "b")
        );
        // Still running, its agent may yet be answered.
        assert_eq!(
            unsettled(&[earlier(PeerRun::Running)]),
            Unsettled::Resuming {
                session_id: "a".to_string()
            }
        );
        // The same resume after the failure is one that failed.
        assert_eq!(
            reading(&[
                Peer {
                    run: PeerRun::Failed,
                    ..peer("a", false, refused(40, false, sent(55)))
                },
                resume_failed("b", 45)
            ]),
            Reading::ResumesFailed {
                by: vec!["a".to_string(), "b".to_string()],
            }
        );
    }

    /// A probe stores its resume prompt once it has read every peer's
    /// refusal, which can be a moment before the last of those peers'
    /// turns has ended: the prompt's row is then later than that peer's
    /// refusal row and earlier than its `failed_at`. It is still a resume
    /// made after that peer was refused.
    #[test]
    fn a_resume_sent_between_the_sessions_refusal_and_its_turns_end_is_after_the_failure() {
        // Row 55 follows this session's refusal (row 50); its time is
        // before the turn's end.
        let between = SinceRefusal::PromptSent(RowMark {
            id: 55,
            created_at: FAILED_AT - 1,
        });
        let failed = |run| Peer {
            run,
            ..peer("a", false, refused(40, false, between))
        };

        assert_eq!(reading(&[failed(PeerRun::Failed)]), probe_after(1, "a"));
        assert_eq!(
            reading(&[failed(PeerRun::FailedOnAuth)]),
            Reading::RefusedAgain {
                by: "a".to_string()
            }
        );
        // With no refusal row of its own to go by, the session has the
        // times alone, and by those the resume came first.
        assert_eq!(
            read(FAILED_AT, None, &[failed(PeerRun::FailedOnAuth)]),
            probe(1)
        );
    }

    #[test]
    fn a_peer_still_working_holds_the_probe_back() {
        let silent = peer("c", true, answered(49));
        let new_turn = peer("d", true, refused(30, false, SinceRefusal::OtherMessage));

        assert_eq!(
            unsettled(&[waiting("b", 60), silent, new_turn.clone()]),
            Unsettled::Working { count: 2 }
        );
        // The same peer no longer running is gone, and held nothing back.
        assert_eq!(
            reading(&[
                waiting("b", 60),
                Peer {
                    run: PeerRun::Ended,
                    ..new_turn.clone()
                }
            ]),
            probe(1)
        );
        // Failed, the same: the turn that failed was the user's own, not
        // a resume.
        assert_eq!(
            reading(&[
                waiting("b", 60),
                Peer {
                    run: PeerRun::Failed,
                    ..new_turn
                }
            ]),
            probe(1)
        );
    }

    #[test]
    fn the_session_refused_first_is_the_probe_and_the_rest_follow_it() {
        // Refused before both waiting peers.
        assert_eq!(reading(&[waiting("b", 60), waiting("c", 70)]), probe(2));
        // Refused after one of them: that one is the probe.
        assert_eq!(
            unsettled(&[waiting("b", 60), waiting("a", 40), waiting("c", 45)]),
            Unsettled::Following {
                session_id: "a".to_string()
            }
        );
        // A peer that failed outright cannot be the probe, whenever it was
        // refused.
        let failed = peer("a", false, refused(40, false, SinceRefusal::Nothing));
        assert_eq!(reading(&[failed, waiting("b", 60)]), probe(2));
    }

    #[test]
    fn a_session_with_no_refusal_row_of_its_own_follows_any_waiting_peer() {
        assert_eq!(
            read(FAILED_AT, None, &[waiting("b", 60)]),
            Reading::Unsettled(Unsettled::Following {
                session_id: "b".to_string()
            })
        );
    }

    #[test]
    fn with_no_peer_refused_there_is_nothing_to_wait_for() {
        assert_eq!(reading(&[]), Reading::NothingToWaitFor);
        assert_eq!(
            reading(&[peer("c", false, CredentialSigns::default())]),
            Reading::NothingToWaitFor
        );
    }
}
