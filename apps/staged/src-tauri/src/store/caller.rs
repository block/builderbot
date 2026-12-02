//! Who store work is being done for, so a slow report can say.
//!
//! A slow report names the store method that was slow (its `lock()` call
//! site), which says what ran and not who asked. Most methods are reached
//! from many places: a transcript read may be a window opening a session,
//! a remote browser, `stagedctl`, an MCP tool or the scheduler. So the
//! caller is named where a request comes in, and carried on the thread to
//! where a report is made:
//!
//! - [`named`] marks the calling thread for the length of a closure, and
//!   [`naming`] marks whichever thread is polling a future, for each poll.
//! - [`carrying`] takes the mark across a hop to another thread: it reads
//!   the caller where it is called and marks the thread the closure runs
//!   on. [`super::blocking::store_blocking`] and the web server's blocking
//!   helpers hop through it.
//! - [`current`] is what a slow report reads
//!   ([`super::diagnostics::slow_context`]).
//!
//! The mark is on the thread, like the read lane ([`super::read_lane`]),
//! so nothing has to be passed through the store's methods. It covers what
//! runs on the marked thread and what hops through [`carrying`]. A task or
//! thread spawned any other way starts with no caller, and its reports
//! name none: a report with no caller was not necessarily made for nobody.
//!
//! Naming costs an `Arc` clone per scope or poll and nothing per store
//! call. It decides nothing: no lane, lock or queue looks at it.

use std::any::type_name;
use std::cell::RefCell;
use std::fmt;
use std::future::Future;
use std::sync::Arc;

/// Who a piece of store work is for, as a slow report prints it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Caller(Arc<str>);

/// A command name longer than this is cut: it is on its way into a log
/// line, and the longest real one is under half of it.
const MAX_NAME_CHARS: usize = 80;

/// A command name as it may be printed. A real one is an identifier. One
/// from a request is whatever the client sent, and is named before the
/// dispatcher has looked at it, so anything that is not part of a name
/// becomes `?`: a client cannot write its own log lines.
fn printable(name: &str) -> String {
    name.chars()
        .take(MAX_NAME_CHARS)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':') {
                c
            } else {
                '?'
            }
        })
        .collect()
}

impl Caller {
    /// A command invoked from a window over Tauri's IPC.
    pub(crate) fn command(name: &str) -> Self {
        Self(format!("command {}", printable(name)).into())
    }

    /// A command asked for over the web server's `/api/invoke/{command}`
    /// route.
    pub(crate) fn web_route(command: &str) -> Self {
        Self(format!("web route /api/invoke/{}", printable(command)).into())
    }

    /// A command sent by `stagedctl` through the control server.
    pub(crate) fn stagedctl(command: &str) -> Self {
        Self(format!("stagedctl {}", printable(command)).into())
    }

    /// The function that handed a closure of type `F` to the blocking
    /// pool, for work that came in with no caller named: a sweep or poll
    /// on a timer, or a command whose own name was not carried this far.
    ///
    /// A closure's type name is the path of the function it was written
    /// in, which is the name wanted. `type_name` promises no format, and
    /// this is a diagnostic: a name it cannot shorten is printed whole.
    pub(crate) fn of_closure<F>() -> Self {
        Self(format!("task {}", closure_owner(type_name::<F>())).into())
    }
}

impl fmt::Display for Caller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// `staged_lib::timeline::get_branch_timeline::{{closure}}::{{closure}}`
/// as `timeline::get_branch_timeline`: without the crate, which every name
/// here shares, without the closures, which only say that it was one, and
/// without a generic function's parameters.
fn closure_owner(type_name: &str) -> &str {
    let mut name = type_name;
    while let Some(outer) = name.strip_suffix("::{{closure}}") {
        name = outer;
    }
    // Not a plain path (`<A as B>::c`, `fn() -> u8`, `&T`): left whole.
    if name.starts_with(['<', '&']) || name.contains(' ') && !name.contains('<') {
        return name;
    }
    if let Some((path, _parameters)) = name.split_once('<') {
        name = path;
    }
    match name.split_once("::") {
        Some((_crate, rest)) => rest,
        None => name,
    }
}

thread_local! {
    /// Who the work on this thread is for right now.
    static CURRENT: RefCell<Option<Caller>> = const { RefCell::new(None) };
}

/// Puts the thread's caller back as it was, also if the work panics.
struct Restore(Option<Caller>);

impl Drop for Restore {
    fn drop(&mut self) {
        CURRENT.with(|current| *current.borrow_mut() = self.0.take());
    }
}

/// Mark this thread as working for `caller` until the guard is dropped.
fn enter(caller: Caller) -> Restore {
    Restore(CURRENT.with(|current| current.borrow_mut().replace(caller)))
}

/// Who the work on this thread is for, if anyone was named.
pub(crate) fn current() -> Option<Caller> {
    CURRENT.with(|current| current.borrow().clone())
}

/// Run `work` with this thread's store work named as `caller`'s.
///
/// It marks the thread, so it covers what `work` runs here and what it
/// sends through [`carrying`], and nothing else it spawns.
pub(crate) fn named<T>(caller: Caller, work: impl FnOnce() -> T) -> T {
    let _restore = enter(caller);
    work()
}

/// `future`, with the store work it does named as `caller`'s.
///
/// A task can resume on another thread, so the thread is marked for each
/// poll and put back after it. That covers store calls the future makes
/// inline and hops it makes through [`carrying`]. A task it spawns, and a
/// closure it gives to `spawn_blocking` directly, start with no caller.
pub(crate) async fn naming<F: Future>(caller: Caller, future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    std::future::poll_fn(move |cx| {
        let _restore = enter(caller.clone());
        future.as_mut().poll(cx)
    })
    .await
}

/// Who work handed over as a closure of type `F` is for: whoever this
/// thread is working for now, or with nobody named, the function the
/// closure was written in (see [`Caller::of_closure`]).
pub(crate) fn current_or_of_closure<F>() -> Caller {
    current().unwrap_or_else(Caller::of_closure::<F>)
}

/// `work`, to be run on another thread for whoever this thread is working
/// for now (see [`current_or_of_closure`]).
pub(crate) fn carrying<T, F>(work: F) -> impl FnOnce() -> T
where
    F: FnOnce() -> T,
{
    let caller = current_or_of_closure::<F>();
    move || named(caller, work)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn here() -> Option<String> {
        current().map(|caller| caller.to_string())
    }

    #[test]
    fn a_caller_reads_as_where_the_request_came_in() {
        assert_eq!(
            Caller::command("get_session_messages").to_string(),
            "command get_session_messages"
        );
        assert_eq!(
            Caller::web_route("get_session_messages").to_string(),
            "web route /api/invoke/get_session_messages"
        );
        assert_eq!(
            Caller::stagedctl("list_projects").to_string(),
            "stagedctl list_projects"
        );
    }

    /// A route's command is whatever was in the URL. It cannot break out of
    /// its place in a log line, or fill the log.
    #[test]
    fn a_command_name_from_a_request_cannot_write_log_lines() {
        assert_eq!(
            Caller::web_route("x\n2026-12-01 [ERROR] forged, y").to_string(),
            "web route /api/invoke/x?2026-12-01??ERROR??forged??y"
        );
        let long = Caller::web_route(&"a".repeat(10_000)).to_string();
        assert_eq!(long, format!("web route /api/invoke/{}", "a".repeat(80)));
    }

    #[test]
    fn a_thread_is_named_for_the_length_of_the_work_and_put_back() {
        assert_eq!(here(), None);
        let inside = named(Caller::command("outer"), || {
            let nested = named(Caller::command("inner"), here);
            (here(), nested)
        });
        assert_eq!(
            inside,
            (
                Some("command outer".to_string()),
                Some("command inner".to_string())
            )
        );
        assert_eq!(here(), None);

        // Also when the work panics.
        let panicked = std::panic::catch_unwind(|| {
            named(Caller::command("panics"), || panic!("the work failed"));
        });
        assert!(panicked.is_err());
        assert_eq!(here(), None);
    }

    /// The hop a command makes to the blocking pool: the name is read on
    /// the thread that hands the work over and is the caller on the thread
    /// that runs it, which had none and has none afterwards.
    #[test]
    fn carried_work_runs_for_the_caller_that_handed_it_over() {
        let work = named(Caller::web_route("get_note"), || carrying(here));
        assert_eq!(here(), None, "handing work over does not name this thread");
        let ran = std::thread::spawn(move || (work(), here())).join().unwrap();
        assert_eq!(
            ran,
            (Some("web route /api/invoke/get_note".to_string()), None)
        );
    }

    /// Work handed over by nobody in particular is named after the
    /// function its closure was written in.
    #[test]
    fn carried_work_with_no_caller_is_named_after_its_function() {
        #[allow(clippy::redundant_closure)]
        let work = carrying(|| here());
        assert_eq!(
            std::thread::spawn(work).join().unwrap().as_deref(),
            Some(
                "task store::caller::tests::carried_work_with_no_caller_is_named_after_its_function"
            )
        );
    }

    #[test]
    fn a_closures_type_name_is_cut_down_to_its_function() {
        assert_eq!(
            closure_owner("staged_lib::timeline::get_branch_timeline::{{closure}}::{{closure}}"),
            "timeline::get_branch_timeline"
        );
        assert_eq!(
            closure_owner("staged_lib::rate_limit_scheduler::run_tick::{{closure}}"),
            "rate_limit_scheduler::run_tick"
        );
        // A closure in a generic function: its parameters are not part of
        // the name.
        assert_eq!(
            closure_owner(
                "staged_lib::web_server::blocking_json<u8, a::B, c::d::{{closure}}>::{{closure}}"
            ),
            "web_server::blocking_json"
        );
        // Not a closure in a function of this crate: left as it is.
        assert_eq!(closure_owner("fn() -> u8"), "fn() -> u8");
        assert_eq!(
            closure_owner("<a::B as c::D>::e::{{closure}}"),
            "<a::B as c::D>::e"
        );
    }

    /// A future is named on whichever thread polls it, for the poll only:
    /// here it is polled on two runtime workers in turn and the test's own
    /// thread, between polls, is never named.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_future_is_named_on_each_thread_that_polls_it() {
        let named_future = naming(Caller::stagedctl("list_projects"), async {
            let mut seen = Vec::new();
            for _ in 0..8 {
                seen.push(here());
                tokio::task::yield_now().await;
            }
            // A hop through `carrying` keeps the name; a bare one loses it.
            let carried = tokio::task::spawn_blocking(carrying(here)).await.unwrap();
            let bare = tokio::task::spawn_blocking(here).await.unwrap();
            (seen, carried, bare)
        });
        let (seen, carried, bare) = tokio::spawn(named_future).await.unwrap();
        assert!(
            seen.iter()
                .all(|caller| caller.as_deref() == Some("stagedctl list_projects")),
            "{seen:?}"
        );
        assert_eq!(carried.as_deref(), Some("stagedctl list_projects"));
        assert_eq!(bare, None);
        // The workers are left unnamed for the next task.
        for _ in 0..8 {
            assert_eq!(tokio::spawn(async { here() }).await.unwrap(), None);
        }
    }
}
