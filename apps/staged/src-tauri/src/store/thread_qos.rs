//! The QoS class of the store's own threads.
//!
//! macOS schedules a thread, for the CPU and for the disk, by its QoS
//! class. A thread that never names one runs in the default class: the
//! same as every agent process on the machine, and those are what the
//! store competes with for the disk when the machine is busy.
//!
//! - The writer thread runs [`Qos::UserInitiated`]: every write a session
//!   makes is waiting on it, and so is anything a person does that needs
//!   the write connection it holds.
//! - The checkpoint thread runs [`Qos::Utility`]: nobody waits on a
//!   checkpoint (see [`super::checkpointer`]).
//!
//! The class is the thread's standing within the process's band. It does
//! not hold against App Nap, which throttles the whole process whatever
//! its threads ask for (see `crate::process_activity`).
//!
//! Elsewhere there is no such class and setting one does nothing.

/// A QoS class a store thread runs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Qos {
    /// Work someone is waiting on.
    UserInitiated,
    /// Work nobody is waiting on, that still has to get done.
    Utility,
}

impl Qos {
    /// The class as the scheduling snapshot in a slow report names it
    /// (`acp_client::SchedState::thread_qos`).
    #[cfg(any(target_os = "macos", test))]
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::UserInitiated => "user-initiated",
            Self::Utility => "utility",
        }
    }
}

/// Put the calling thread in `qos` for the rest of its life. A thread the
/// OS refuses stays in the class it had, which is logged: the thread does
/// the same work, with less of a claim on the machine.
pub(super) fn set_current(qos: Qos) {
    #[cfg(target_os = "macos")]
    {
        let class = match qos {
            Qos::UserInitiated => libc::qos_class_t::QOS_CLASS_USER_INITIATED,
            Qos::Utility => libc::qos_class_t::QOS_CLASS_UTILITY,
        };
        // SAFETY: sets a property of the calling thread, from two values
        // the header defines.
        let rc = unsafe { libc::pthread_set_qos_class_self_np(class, 0) };
        if rc != 0 {
            log::warn!(
                "Couldn't run thread {} at QoS {}: {}",
                std::thread::current().name().unwrap_or("(unnamed)"),
                qos.name(),
                std::io::Error::from_raw_os_error(rc)
            );
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = qos;
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// The class a thread sets is the one the scheduling snapshot reads
    /// back, so a slow report shows it.
    #[test]
    fn a_thread_runs_in_the_class_it_sets() {
        for qos in [Qos::UserInitiated, Qos::Utility] {
            let read = std::thread::spawn(move || {
                let before = acp_client::current_sched_state().thread_qos;
                set_current(qos);
                (before, acp_client::current_sched_state().thread_qos)
            })
            .join()
            .unwrap();
            assert_ne!(read.0, Some(qos.name()), "the class is not inherited");
            assert_eq!(read.1, Some(qos.name()));
        }
    }
}
