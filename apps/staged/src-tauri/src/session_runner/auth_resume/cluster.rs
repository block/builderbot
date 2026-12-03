//! What the agent's other sessions show of its credential, read for a
//! session whose turn the agent ended with `auth_required` and whose wait
//! is over ([`read`]).
//!
//! Each of the others (a peer) is in one of these standings, read off its
//! transcript (`Store::credential_signs`) and whether it still runs:
//!
//! - Answered: its provider answered it at or after this session's turn
//!   failed, and has not refused it since. An answer followed by a refusal
//!   is no answer: it was to a request made while the credential still
//!   worked, and can arrive after another session has already been refused.
//! - Refused again: it was resumed, and the fresh agent's first answer from
//!   its provider, after this session's turn failed, was `auth_required`.
//!   A fresh agent reads the credential anew, so this is the credential
//!   still not working.
//! - Resuming: it was refused and has been sent its resume prompt, and its
//!   fresh agent has not been answered or refused yet.
//! - Working: it runs and has recorded nothing either way since the
//!   failure. It may yet be answered, or refused.
//! - Waiting: it was refused and has started nothing since, and it still
//!   runs: it is sitting out the wait this session sat out.
//! - Resume failed: it was resumed, and its run then failed with nothing
//!   from its provider recorded: its fresh agent was refused during setup
//!   (`session/load`, `session/new`, `authenticate`), which leaves no
//!   prompt error in the transcript, or never started.
//! - Refused: it was refused and will not be resumed: it failed, or its
//!   resume was stopped or finished with nothing shown.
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
//! 5. A peer's resume failed: the session fails with its agent's error.
//!    The launch that was to find out has been made and found nothing, and
//!    the session does not take that peer's place. Without this rule the
//!    failed peer would read as one more that was refused, the session
//!    refused next would be the probe by rule 6, and an agent that refuses
//!    a signed-out user during setup would be launched once per session.
//! 6. Every peer still running was refused and waits. When sessions are
//!    refused together none of them makes a request, so none can show the
//!    others anything, and one has to try: the probe. It is the one refused
//!    first, by the id of the row that records its refusal, which orders
//!    the refusals the same way for every session that reads them. The
//!    probe is resumed; the rest are unsettled and ask again, and get their
//!    answer from the probe's fresh agent by rule 1, 2 or 5.
//!
//! A sign-out therefore costs the sessions it refuses together one agent
//! launch between them, the probe's, whether its fresh agent is refused at
//! the prompt or before it. After a refresh that failed for all of them at
//! once, the probe finds the credential working and every one of them is
//! resumed.
//! Rule 5 comes after rules 1 and 3: a peer's answer is evidence whatever
//! became of another's resume, and a peer still working or resuming may
//! yet give one.
//! Rule 3 comes before rule 6 so that the probe starts only once every peer
//! that still runs has been refused: its fresh agent's answer is then later
//! than each of their failures, and speaks for all of them.

use crate::store::{CredentialSigns, SinceRefusal};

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
    /// run for it.
    Running,
    /// Its run failed: the row's status is `error`. A peer is a session
    /// that was working when this session's turn failed, or still is, so
    /// the run failed after that.
    Failed,
    /// It ended any other way (completed, stopped, paused), or its row is
    /// `running` with no run of this process behind it.
    Ended,
}

/// What the peers show (see the module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Reading {
    /// Session `by` was answered by its provider after the failure.
    SeenWorking { by: String },
    /// Session `by` was resumed after the failure and refused again.
    RefusedAgain { by: String },
    /// Session `by` was resumed and its run failed with nothing from its
    /// provider recorded: the launch that was to find out is spent.
    ResumeFailed { by: String },
    /// Every peer still running was refused, and this session first: it is
    /// the one to find out. `refused` is how many peers were.
    Probe { refused: usize },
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
    /// By the id of the second refusal's row.
    RefusedAgain(i64),
    Resuming,
    ResumeFailed,
    Working,
    /// By the id of the refusal's row.
    Waiting(i64),
    Refused,
    Gone,
}

fn standing(peer: &Peer, failed_at: i64) -> Standing {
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
    match (refusal.since, peer.run) {
        (SinceRefusal::PromptSent, PeerRun::Running) => Standing::Resuming,
        // The resume's run failed, and the transcript holds nothing of its
        // fresh agent: no answer (the refusal would not be reported) and
        // no refusal of the resume prompt (`of_prompt`, above, when it
        // came after this session's failure, which a peer's run failing
        // does). A resume that was stopped, or finished without a row that
        // counts as an answer, found nothing out either, but by no fault
        // of the credential or the launch: the next session in line may
        // still find out.
        (SinceRefusal::PromptSent, PeerRun::Failed) => Standing::ResumeFailed,
        (SinceRefusal::OtherMessage, PeerRun::Running) => Standing::Working,
        // A message that was not the resume began a turn of the user's
        // own, which ended with nothing recorded.
        (SinceRefusal::OtherMessage, PeerRun::Failed | PeerRun::Ended) => Standing::Gone,
        // A session resumed once already has no second resume to wait for.
        (SinceRefusal::Nothing, PeerRun::Running) if !refusal.of_prompt => {
            Standing::Waiting(refusal.at.id)
        }
        (SinceRefusal::Nothing | SinceRefusal::PromptSent, _) => Standing::Refused,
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
    let mut resume_failed: Option<&Peer> = None;
    let mut working = 0;
    let mut first_waiting: Option<(i64, &Peer)> = None;
    let mut refused = 0;
    for peer in peers {
        match standing(peer, failed_at) {
            Standing::Answered(id) => keep_newest(&mut answered, id, peer),
            Standing::RefusedAgain(id) => keep_newest(&mut refused_again, id, peer),
            Standing::Resuming => resuming = resuming.or(Some(peer)),
            Standing::ResumeFailed => {
                refused += 1;
                resume_failed = resume_failed.or(Some(peer));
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
    if let Some(peer) = resume_failed {
        return Reading::ResumeFailed {
            by: peer.session_id.clone(),
        };
    }
    match first_waiting {
        Some((first, peer)) if first < own_refusal.unwrap_or(i64::MAX) => {
            Reading::Unsettled(Unsettled::Following {
                session_id: peer.session_id.clone(),
            })
        }
        _ => Reading::Probe { refused },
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

    /// A peer that was refused at row `id`, was sent its resume prompt, and
    /// whose run then failed with nothing more in its transcript.
    fn resume_failed(name: &str, id: i64) -> Peer {
        Peer {
            run: PeerRun::Failed,
            ..peer(name, false, refused(id, false, SinceRefusal::PromptSent))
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
        assert_eq!(
            reading(&[peer("b", true, stale)]),
            Reading::Probe { refused: 1 }
        );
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

        assert_eq!(reading(&[earlier.clone()]), Reading::Probe { refused: 1 });
        // Still running, it has spent its resume and is not waited for.
        assert_eq!(
            reading(&[Peer {
                run: PeerRun::Running,
                ..earlier.clone()
            }]),
            Reading::Probe { refused: 1 }
        );
        // Nor does its run having failed since make it a resume that
        // found nothing: the refusal is what it found, and when.
        assert_eq!(
            reading(&[Peer {
                run: PeerRun::Failed,
                ..earlier
            }]),
            Reading::Probe { refused: 1 }
        );
    }

    #[test]
    fn a_peer_being_resumed_is_waited_for() {
        let resuming = peer("a", true, refused(40, false, SinceRefusal::PromptSent));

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
            Reading::Probe { refused: 1 }
        );
    }

    /// The probe's fresh agent was refused during setup, or never started:
    /// its run failed and its transcript holds the resume prompt and
    /// nothing after it. The session refused next does not become the
    /// probe.
    #[test]
    fn a_peer_whose_resume_failed_with_nothing_shown_does_not_hand_the_probe_on() {
        let failed = Reading::ResumeFailed {
            by: "a".to_string(),
        };

        assert_eq!(reading(&[resume_failed("a", 40)]), failed);
        // With others still waiting, whichever was refused first: none of
        // them is the next probe, and nor is this session.
        assert_eq!(reading(&[resume_failed("a", 40), waiting("b", 60)]), failed);
        assert_eq!(reading(&[resume_failed("a", 40), waiting("b", 45)]), failed);
        assert_eq!(
            read(FAILED_AT, None, &[resume_failed("a", 40), waiting("b", 45)]),
            failed
        );
    }

    #[test]
    fn a_failed_resume_does_not_outweigh_an_answer_or_end_the_wait_for_one() {
        let failed = resume_failed("a", 40);

        // A peer's answer after the failure is evidence whatever became
        // of another's resume.
        assert_eq!(
            reading(&[failed.clone(), peer("c", true, answered(60))]),
            Reading::SeenWorking {
                by: "c".to_string()
            }
        );
        // A peer still working, or one being resumed, may yet give one.
        assert_eq!(
            unsettled(&[failed.clone(), peer("c", true, answered(49))]),
            Unsettled::Working { count: 1 }
        );
        assert_eq!(
            unsettled(&[
                failed.clone(),
                peer("d", true, refused(45, false, SinceRefusal::PromptSent))
            ]),
            Unsettled::Resuming {
                session_id: "d".to_string()
            }
        );
        // A second refusal says more than a launch that found nothing.
        assert_eq!(
            reading(&[
                failed,
                peer("d", false, refused(70, true, SinceRefusal::Nothing))
            ]),
            Reading::RefusedAgain {
                by: "d".to_string()
            }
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
            Reading::Probe { refused: 1 }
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
            Reading::Probe { refused: 1 }
        );
    }

    #[test]
    fn the_session_refused_first_is_the_probe_and_the_rest_follow_it() {
        // Refused before both waiting peers.
        assert_eq!(
            reading(&[waiting("b", 60), waiting("c", 70)]),
            Reading::Probe { refused: 2 }
        );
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
        assert_eq!(
            reading(&[failed, waiting("b", 60)]),
            Reading::Probe { refused: 2 }
        );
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
