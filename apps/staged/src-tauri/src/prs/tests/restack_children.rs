//! "Restack children": the plan, the rows it queues, and those rows run in
//! scratch repositories. Every branch is checked out in a clone of one
//! bare origin in a temp dir, and every push goes there.

use std::collections::HashMap;

use tauri::Manager;

use super::super::commit::{
    build_commit_pipeline_steps_in_stack, queue_restack_and_force_push_locked,
};
use super::super::restack_children::{
    plan_restack_of_children, queue_restack_of_children, QueuedRestackStep, RestackChildrenPlan,
    RestackChildrenResponse,
};
use super::*;
use crate::pipeline_dependency::{
    evaluate_dependency_gate, skip_dependent_session, DependencyGate,
};
use crate::session_queue::{BranchQueueKicker, KickSource};
use crate::stack::git_flag_inputs::branch_stack_flags_inputs;
use crate::store::SessionStatus;
use crate::test_utils::stack_chain::StackChain;
use crate::test_utils::stack_repos::{run_step, StepRun};

fn app_with_kicker() -> (tauri::App<tauri::test::MockRuntime>, Arc<BranchQueueKicker>) {
    let app = tauri::test::mock_builder()
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .expect("failed to build mock app");
    let kicker = Arc::new(BranchQueueKicker::recording());
    app.manage(Arc::clone(&kicker));
    (app, kicker)
}

/// `feat-a` on `main`; `feat-b` on `feat-a`; `feat-c` on `feat-b`; and
/// `feat-x`, a second branch on `feat-a`. All pushed.
struct Stacked {
    chain: StackChain,
    a: store::Branch,
    b: store::Branch,
    c: store::Branch,
    x: store::Branch,
}

fn stacked() -> Stacked {
    let chain = StackChain::new();
    let a = chain.branch("feat-a", "main");
    let b = chain.branch("feat-b", "feat-a");
    let c = chain.branch("feat-c", "feat-b");
    let x = chain.branch("feat-x", "feat-a");
    Stacked { chain, a, b, c, x }
}

impl Stacked {
    fn store(&self) -> &Arc<Store> {
        &self.chain.project.store
    }

    fn plan(&self, branch: &store::Branch) -> Result<RestackChildrenPlan, String> {
        plan_restack_of_children(self.store(), &branch.id)
    }

    fn restack(
        &self,
        app: &tauri::App<tauri::test::MockRuntime>,
        branch: &store::Branch,
    ) -> Result<RestackChildrenResponse, String> {
        queue_restack_of_children(self.store(), app.handle(), &branch.id, None)
    }

    fn sessions(&self) -> usize {
        [&self.a, &self.b, &self.c, &self.x]
            .iter()
            .map(|branch| {
                self.store()
                    .get_queued_sessions_for_branch(&branch.id)
                    .unwrap()
                    .len()
            })
            .sum()
    }
}

/// A queued force push on `branch`, as "Rebase and force push" leaves one
/// behind its rebase.
fn queued_force_push(store: &Store, branch: &store::Branch) -> store::Session {
    let mut session = store::Session::new_queued(FORCE_PUSH_PROMPT).with_branch(&branch.id);
    session.pipeline = Some(
        PipelineExecution::from_steps(&[])
            .with_kind(PipelineKind::Push)
            .with_push_force(true),
    );
    store.create_session(&session).unwrap();
    session
}

fn depends_on(store: &Store, session_id: &str) -> Option<String> {
    store
        .get_session(session_id)
        .unwrap()
        .unwrap()
        .pipeline
        .unwrap()
        .depends_on_session_id
}

fn step_names(plan: &RestackChildrenPlan) -> Vec<(&str, &str, u32)> {
    plan.steps
        .iter()
        .map(|step| (step.branch_name.as_str(), step.onto.as_str(), step.depth))
        .collect()
}

// ---------------------------------------------------------------------------
// The plan
// ---------------------------------------------------------------------------

/// Every branch stacked on the branch, at any depth, in the order the
/// restacks run: a branch after the one it is stacked on.
#[test]
fn the_plan_lists_every_branch_above_parent_first() {
    let stacked = stacked();

    let plan = stacked.plan(&stacked.a).unwrap();

    assert_eq!(plan.branch_name, "feat-a");
    assert!(!plan.waits_for_push);
    assert_eq!(
        step_names(&plan),
        [
            ("feat-b", "feat-a", 1),
            ("feat-c", "feat-b", 2),
            ("feat-x", "feat-a", 1),
        ]
    );
    assert_eq!(plan.steps[1].parent_branch_id, stacked.b.id);
    assert!(plan.left_out.is_empty());

    // From the middle of the stack only what is above is listed.
    let plan = stacked.plan(&stacked.b).unwrap();
    assert_eq!(step_names(&plan), [("feat-c", "feat-b", 1)]);

    // Reading the plan queues nothing.
    assert_eq!(stacked.sessions(), 0);
}

#[test]
fn the_plan_is_camel_case_on_the_wire() {
    let stacked = stacked();
    let plan = serde_json::to_value(stacked.plan(&stacked.b).unwrap()).unwrap();
    assert_eq!(
        plan,
        serde_json::json!({
            "branchId": stacked.b.id,
            "branchName": "feat-b",
            "waitsForPush": false,
            "steps": [{
                "branchId": stacked.c.id,
                "branchName": "feat-c",
                "parentBranchId": stacked.b.id,
                "onto": "feat-b",
                "depth": 1,
            }],
            "leftOut": [],
        })
    );
}

#[test]
fn a_branch_nothing_is_stacked_on_has_nothing_to_restack() {
    let stacked = stacked();
    let app = app_with_kicker().0;

    for refused in [
        stacked.plan(&stacked.c).map(|_| ()),
        stacked.restack(&app, &stacked.c).map(|_| ()),
    ] {
        assert_eq!(
            refused.unwrap_err(),
            "No branch of this project is stacked on 'feat-c', so there is nothing to restack."
        );
    }
    assert_eq!(stacked.sessions(), 0);
}

/// The branches are restacked onto the branch as origin has it, so one
/// with commits origin lacks is pushed first. Nothing is queued.
#[test]
fn a_branch_with_unpushed_commits_is_refused() {
    let stacked = stacked();
    let (app, kicker) = app_with_kicker();
    stacked.chain.commit_unpushed("feat-a");

    let refused = stacked.restack(&app, &stacked.a).unwrap_err();

    assert_eq!(
        refused,
        "Push 'feat-a' first: it has commits that are not on origin, and the branches stacked on \
         it are restacked onto it as origin has it. Nothing was queued."
    );
    assert_eq!(stacked.plan(&stacked.a).unwrap_err(), refused);
    assert_eq!(stacked.sessions(), 0);
    assert!(kicker.kicked().is_empty());

    // Pushed, to the bare origin, it is taken.
    stacked.chain.git("feat-a", &["push", "origin", "feat-a"]);
    assert_eq!(stacked.plan(&stacked.a).unwrap().steps.len(), 3);
}

/// A branch whose checkout is behind a rewrite of it on origin is refused
/// too, but not told to push: that would need force and would undo the
/// rewrite. The second end-to-end run was told "Push 'cart-api' first"
/// here. The remedy named is the one that works, and it is taken after it.
#[test]
fn a_branch_behind_a_rewrite_on_origin_is_not_told_to_push() {
    let stacked = stacked();
    let (app, kicker) = app_with_kicker();
    // The rewrite reaches origin and the clone's `origin/feat-a`, and the
    // checkout is put back on what it had, as when another clone pushed it
    // and this one fetched.
    let before = stacked.chain.git("feat-a", &["rev-parse", "HEAD"]);
    stacked.chain.amend_and_force_push("feat-a");
    stacked
        .chain
        .git("feat-a", &["reset", "--hard", before.trim()]);

    let refused = stacked.restack(&app, &stacked.a).unwrap_err();

    assert_eq!(
        refused,
        "'feat-a' has diverged from origin: origin/feat-a has commits its checkout lacks, so \
         pushing it would need force and would replace them. Reset its checkout to origin \
         first, or force push it if the checkout is the one to keep. The branches stacked on \
         it are restacked onto it as origin has it. Nothing was queued."
    );
    assert!(!refused.contains("Push 'feat-a' first"), "{refused}");
    assert_eq!(stacked.plan(&stacked.a).unwrap_err(), refused);
    assert_eq!(stacked.sessions(), 0);
    assert!(kicker.kicked().is_empty());

    stacked
        .chain
        .git("feat-a", &["reset", "--hard", "origin/feat-a"]);
    assert_eq!(stacked.plan(&stacked.a).unwrap().steps.len(), 3);
}

/// A branch the clone has no `origin/` ref for is said to be not on
/// origin, which is the case whether or not it has a commit of its own.
#[test]
fn a_branch_that_is_not_on_origin_is_said_to_be() {
    let stacked = stacked();
    let (app, _kicker) = app_with_kicker();
    stacked.chain.git(
        "feat-a",
        &["update-ref", "-d", "refs/remotes/origin/feat-a"],
    );

    assert_eq!(
        stacked.restack(&app, &stacked.a).unwrap_err(),
        "Push 'feat-a' first: it is not on origin, and the branches stacked on it are \
         restacked onto it as origin has it. Nothing was queued."
    );
    assert_eq!(stacked.sessions(), 0);
}

/// A branch with a push queued or running is not asked whether it is
/// pushed: the branches directly on it wait for that push. This is what
/// "Rebase and force push" leaves behind.
#[test]
fn a_branch_with_a_push_on_the_way_is_waited_for() {
    let stacked = stacked();
    stacked.chain.commit_unpushed("feat-a");
    queued_force_push(stacked.store(), &stacked.a);

    let plan = stacked.plan(&stacked.a).unwrap();

    assert!(plan.waits_for_push);
    assert_eq!(plan.steps.len(), 3);
}

/// A merged branch is not restacked onto: what is stacked on it is
/// retargeted, which is "Retarget and Restack" on each card.
#[test]
fn a_merged_branch_is_refused() {
    let chain = StackChain::new();
    let a = chain.branch_with("feat-a", "main", |branch| {
        branch.pr_number = Some(101);
        branch.pr_state = Some("MERGED".to_string());
    });
    chain.branch("feat-b", "feat-a");

    let refused = plan_restack_of_children(&chain.project.store, &a.id).unwrap_err();

    assert_eq!(
        refused,
        "'feat-a' has been merged, so the branches stacked on it are not restacked onto it. \
         Retarget each of them to 'main' and restack it from its card. Nothing was queued."
    );
}

/// A branch that cannot be restacked and pushed is left out with the
/// reason, and so is everything stacked on it. The rest are still planned.
#[test]
fn branches_that_cannot_be_restacked_are_left_out_with_what_is_on_them() {
    let chain = StackChain::new();
    let store = &chain.project.store;
    let a = chain.branch("feat-a", "main");
    chain.branch_with("feat-b", "feat-a", |branch| {
        branch.pr_number = Some(102);
        branch.pr_state = Some("MERGED".to_string());
    });
    chain.branch("feat-c", "feat-b");
    chain.branch_with("feat-fork", "feat-a", |branch| {
        branch.pr_number = Some(103);
        branch.head_repo = Some("someone/widgets".to_string());
    });
    // A row with no worktree.
    chain.project.branch("feat-bare", "feat-a");
    chain.branch("feat-x", "feat-a");

    let plan = plan_restack_of_children(store, &a.id).unwrap();

    assert_eq!(step_names(&plan), [("feat-x", "feat-a", 1)]);
    let left: HashMap<&str, &str> = plan
        .left_out
        .iter()
        .map(|left| (left.branch_name.as_str(), left.reason.as_str()))
        .collect();
    assert_eq!(
        left,
        HashMap::from([
            (
                "feat-b",
                "Its pull request is merged, so it is not rebased or pushed again."
            ),
            ("feat-c", "It is stacked on 'feat-b', which is left out."),
            (
                "feat-fork",
                "Its pull request's branch is in a fork, which is not force-pushed from here."
            ),
            ("feat-bare", "It has no worktree to restack in."),
        ])
    );
}

#[test]
fn with_every_branch_left_out_nothing_is_queued() {
    let chain = StackChain::new();
    let a = chain.branch("feat-a", "main");
    chain.project.branch("feat-b", "feat-a");
    let (app, kicker) = app_with_kicker();

    let refused =
        queue_restack_of_children(&chain.project.store, app.handle(), &a.id, None).unwrap_err();

    assert_eq!(
        refused,
        "None of the branches stacked on 'feat-a' can be restacked. 'feat-b': It has no worktree \
         to restack in. Nothing was queued."
    );
    assert!(kicker.kicked().is_empty());
}

// ---------------------------------------------------------------------------
// The rows
// ---------------------------------------------------------------------------

/// Each branch gets a rebase and the force push behind it, both queued.
/// A rebase waits on the push of the branch under it; a branch directly on
/// one that needs no push waits on nothing. Every branch is kicked, after
/// the rows are in.
#[test]
fn each_branch_gets_a_restack_gated_on_the_push_under_it() {
    let stacked = stacked();
    let (app, kicker) = app_with_kicker();
    let store = stacked.store();

    let response = stacked.restack(&app, &stacked.a).unwrap();

    let queued: Vec<&str> = response
        .queued
        .iter()
        .map(|step| step.branch_name.as_str())
        .collect();
    assert_eq!(queued, ["feat-b", "feat-c", "feat-x"]);
    assert!(response.left_out.is_empty());
    let [b, c, x] = &response.queued[..] else {
        panic!("three branches are queued");
    };

    // `feat-a` is on origin with no push on the way.
    assert_eq!(depends_on(store, &b.rebase_session_id), None);
    assert_eq!(depends_on(store, &x.rebase_session_id), None);
    assert_eq!(
        depends_on(store, &c.rebase_session_id).as_deref(),
        Some(b.push_session_id.as_str())
    );
    for (branch, step) in [(&stacked.b, b), (&stacked.c, c), (&stacked.x, x)] {
        assert_eq!(step.branch_id, branch.id);
        // The push behind the rebase, on its own branch.
        assert_eq!(
            depends_on(store, &step.push_session_id).as_deref(),
            Some(step.rebase_session_id.as_str())
        );
        let rows = store.get_queued_sessions_for_branch(&branch.id).unwrap();
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, [&step.rebase_session_id, &step.push_session_id]);
        let [rebase, push] = &rows[..] else {
            unreachable!()
        };
        let rebase_pipeline = rebase.pipeline.as_ref().unwrap();
        assert_eq!(rebase_pipeline.kind, Some(PipelineKind::Rebase));
        // Onto the base, not "onto origin".
        assert_eq!(rebase_pipeline.rebase_target, None);
        let push_pipeline = push.pipeline.as_ref().unwrap();
        assert_eq!(push_pipeline.kind, Some(PipelineKind::Push));
        assert!(push_pipeline.push_force && !push_pipeline.push_no_verify);
        // The rebase has the pending commit a rebase has; the push none.
        let pending: Vec<_> = store
            .list_commits_for_branch(&branch.id)
            .unwrap()
            .into_iter()
            .filter(|commit| commit.sha.is_none())
            .collect();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].session_id.as_deref(),
            Some(step.rebase_session_id.as_str())
        );
    }
    // Nothing was started, and the branch that was asked about got no row.
    assert!(store
        .get_queued_sessions_for_branch(&stacked.a.id)
        .unwrap()
        .is_empty());
    for branch in [&stacked.a, &stacked.b, &stacked.c, &stacked.x] {
        assert!(!store.has_running_session_for_branch(&branch.id).unwrap());
    }

    assert_eq!(
        kicker.kicked(),
        [
            (stacked.b.id.clone(), KickSource::RestackQueued),
            (stacked.c.id.clone(), KickSource::RestackQueued),
            (stacked.x.id.clone(), KickSource::RestackQueued),
        ]
    );
}

/// With a push of the branch on the way, the branches directly on it wait
/// for that push, and the newest one when there are several.
#[test]
fn the_first_level_waits_on_the_branchs_own_push() {
    let stacked = stacked();
    let (app, _) = app_with_kicker();
    let store = stacked.store();
    stacked.chain.commit_unpushed("feat-a");
    // A push that is running, and a force push queued after it.
    let mut running =
        store::Session::new_running(PUSH_PROMPT, Path::new("/tmp")).with_branch(&stacked.a.id);
    running.pipeline = Some(PipelineExecution::from_steps(&[]).with_kind(PipelineKind::Push));
    store.create_session(&running).unwrap();
    let push = queued_force_push(store, &stacked.a);

    let response = stacked.restack(&app, &stacked.a).unwrap();

    let [b, c, x] = &response.queued[..] else {
        panic!("three branches are queued");
    };
    for step in [b, x] {
        assert_eq!(
            depends_on(store, &step.rebase_session_id).as_deref(),
            Some(push.id.as_str())
        );
    }
    assert_eq!(
        depends_on(store, &c.rebase_session_id).as_deref(),
        Some(b.push_session_id.as_str())
    );

    // Without the queued one, the running push is what is waited for.
    let again = self::stacked();
    let store = again.store();
    again.chain.commit_unpushed("feat-a");
    let mut running =
        store::Session::new_running(PUSH_PROMPT, Path::new("/tmp")).with_branch(&again.a.id);
    running.pipeline = Some(PipelineExecution::from_steps(&[]).with_kind(PipelineKind::Push));
    store.create_session(&running).unwrap();
    let response = again.restack(&app, &again.a).unwrap();
    assert_eq!(
        depends_on(store, &response.queued[0].rebase_session_id).as_deref(),
        Some(running.id.as_str())
    );
}

/// A second request while the first is still queued finds its rows.
#[test]
fn a_repeat_request_queues_nothing_more() {
    let stacked = stacked();
    let (app, _) = app_with_kicker();

    let first = stacked.restack(&app, &stacked.a).unwrap();
    let rows = stacked.sessions();
    let second = stacked.restack(&app, &stacked.a).unwrap();

    assert_eq!(first, second);
    assert_eq!(stacked.sessions(), rows);
    assert_eq!(rows, 6);
}

/// A restack that waits on another branch's push and a rebase the user
/// asks for from the card are different requests, in both directions: the
/// user's rebase must not wait on a push they did not ask about, and the
/// restack must not run before the push it is for.
#[test]
fn a_gated_restack_and_a_plain_rebase_do_not_fold_into_each_other() {
    let stacked = stacked();
    let (app, _) = app_with_kicker();
    let store = stacked.store();
    let response = stacked.restack(&app, &stacked.a).unwrap();
    let c: &QueuedRestackStep = &response.queued[1];
    assert!(depends_on(store, &c.rebase_session_id).is_some());

    // "Rebase Branch" on `feat-c`, whose queue holds the gated restack.
    let plain = queue_pipeline(store, &stacked.c.id, PipelineKind::Rebase, None).unwrap();
    assert_ne!(plain, c.rebase_session_id);
    assert_eq!(depends_on(store, &plain), None);

    // And a restack gated on a push does not fold into the plain one.
    let launch_lock = crate::session_commands::branch_session_launch_lock_for(&stacked.c.id);
    let _guard = launch_lock.lock().unwrap();
    let gated =
        queue_restack_and_force_push_locked(store, &stacked.c.id, None, Some("another-push"))
            .unwrap();
    assert_ne!(gated.rebase_session_id, plain);
    assert_ne!(gated.rebase_session_id, c.rebase_session_id);
    // One with no dependency does: it is the same request as the plain one.
    let ungated = queue_restack_and_force_push_locked(store, &stacked.c.id, None, None).unwrap();
    assert_eq!(ungated.rebase_session_id, plain);
}

/// The dependency is kept when the queued row is rebuilt to run, as it is
/// for a queued push.
#[test]
fn a_dequeued_restack_keeps_what_it_waited_on() {
    let source = include_str!("../commit.rs");
    let start = source
        .find("pub(crate) async fn start_queued_commit_pipeline_for_branch(")
        .unwrap();
    let body = &source[start..];
    let rebuilt = body
        .find("PipelineExecution::from_steps(&steps)")
        .expect("the row's pipeline is rebuilt from the steps");
    let written = body.find(".update_session_pipeline(").unwrap();
    assert!(
        body[rebuilt..written].contains(".with_depends_on_session_id(depends_on)"),
        "a dequeued rebase must carry its dependency over"
    );
}

/// Both transports hand the one body to the blocking pool, and neither
/// starts a session.
#[test]
fn both_transports_share_the_blocking_bodies() {
    let commands = include_str!("../commands.rs");
    let web = include_str!("../../web_server.rs");
    for (name, body) in [
        ("plan_restack_children", "plan_restack_of_children("),
        ("restack_children", "queue_restack_of_children("),
    ] {
        let command = &commands[commands
            .find(&format!("pub async fn {name}("))
            .unwrap_or_else(|| panic!("{name} is a command"))..];
        let command = &command[..command[1..].find("\n}\n").unwrap()];
        assert!(command.contains("store_blocking(move ||"), "{name}");
        assert!(command.contains(body), "{name}");
        let arm = &web[web
            .find(&format!("\"{name}\" => {{"))
            .unwrap_or_else(|| panic!("{name} has a web arm"))..];
        let arm = &arm[..arm.find("\n        }\n").unwrap()];
        assert!(arm.contains("blocking_json(move ||"), "{name}");
        assert!(arm.contains(&format!("crate::prs::{body}")), "{name}");
    }
    // Nothing in the module starts or runs a session: it queues and kicks.
    let module = include_str!("../restack_children.rs");
    for starts in [
        "new_running(",
        "start_pipeline_session(",
        "launch_running_pipeline_session(",
    ] {
        assert!(!module.contains(starts), "{starts}");
    }
}

// ---------------------------------------------------------------------------
// The rows, run
// ---------------------------------------------------------------------------

fn gate(store: &Arc<Store>, session: &store::Session) -> DependencyGate {
    tauri::async_runtime::block_on(evaluate_dependency_gate(
        store,
        session.branch_id.as_deref().unwrap(),
        session,
    ))
    .unwrap()
}

/// Run a queued row's steps in its branch's clone the way the session
/// runner does, with the steps the dequeue builds for it: the restack for
/// the branch's place in the stack as it is now, or the force push.
/// `true` when every step succeeded.
fn run_row(stacked: &Stacked, branch: &store::Branch, session: &store::Session) -> bool {
    let store = stacked.store();
    let pipeline = session.pipeline.as_ref().unwrap();
    let steps = match pipeline.kind {
        Some(PipelineKind::Rebase) => {
            let base = crate::stack::bare(&branch.base_branch);
            let stack = branch_stack_flags_inputs(store, branch);
            build_commit_pipeline_steps_in_stack(&PipelineKind::Rebase, base, base, stack.query())
                .unwrap()
        }
        Some(PipelineKind::Push) => build_push_pipeline_steps(
            &branch.branch_name,
            &branch.branch_name,
            PushVariant::of(pipeline),
        ),
        ref other => panic!("unexpected row {other:?}"),
    };
    let clone = stacked.chain.path(&branch.branch_name);
    for step in &steps {
        let PipelineStep::Command {
            command,
            on_failure,
            ..
        } = step
        else {
            // The agent step that follows the commands; none is run here.
            break;
        };
        let StepRun { success, output } = run_step("sh", &clone, command);
        if !success && !matches!(on_failure, FailureStrategy::Continue) {
            eprintln!("{}: {output}", branch.branch_name);
            return false;
        }
    }
    true
}

/// What happened to a row, in the order it happened.
#[derive(Debug, PartialEq, Eq)]
enum Ran {
    Rebased(&'static str),
    Pushed(&'static str),
    Skipped(&'static str, String),
}

/// Move the queues along the way the branch drains do, until nothing can
/// move: for each branch, the oldest queued row is started when its gate
/// is ready, skipped when it is unmet, and left when it waits. One row at
/// a time, so the order rows run in is the order the gates allow.
///
/// The branches are visited top of the stack first, so an order with a
/// parent before its child comes from the gates and not from the visit.
/// `fails` makes one branch's rebase end in error.
fn drain(
    stacked: &Stacked,
    app: &tauri::App<tauri::test::MockRuntime>,
    fails: Option<&str>,
) -> Vec<Ran> {
    let store = stacked.store();
    let mut ran = Vec::new();
    let branches: [(&'static str, &store::Branch); 4] = [
        ("feat-c", &stacked.c),
        ("feat-x", &stacked.x),
        ("feat-b", &stacked.b),
        ("feat-a", &stacked.a),
    ];
    loop {
        let mut moved = false;
        for (name, branch) in branches {
            let Some(session) = store
                .get_queued_sessions_for_branch(&branch.id)
                .unwrap()
                .into_iter()
                .next()
            else {
                continue;
            };
            match gate(store, &session) {
                DependencyGate::Waiting(_) => continue,
                DependencyGate::Unmet(reason) => {
                    assert!(skip_dependent_session(
                        store,
                        app.handle(),
                        &session,
                        &branch.id,
                        &reason
                    )
                    .unwrap());
                    ran.push(Ran::Skipped(name, reason));
                }
                DependencyGate::Ready => {
                    assert!(store.transition_queued_to_running(&session.id).unwrap());
                    let is_rebase =
                        session.pipeline.as_ref().unwrap().kind == Some(PipelineKind::Rebase);
                    let succeeded =
                        !(is_rebase && fails == Some(name)) && run_row(stacked, branch, &session);
                    let status = if succeeded {
                        SessionStatus::Completed
                    } else {
                        SessionStatus::Error
                    };
                    store
                        .update_session_status(&session.id, status, Some("failed"), None)
                        .unwrap();
                    if succeeded {
                        ran.push(if is_rebase {
                            Ran::Rebased(name)
                        } else {
                            Ran::Pushed(name)
                        });
                    }
                }
            }
            moved = true;
            break;
        }
        if !moved {
            return ran;
        }
    }
}

/// The first `prs` test the plan lists: a three-branch chain runs in
/// order.
///
/// `feat-a` is amended and force-pushed, so `feat-b` and `feat-c` carry
/// the commit it replaced. One request restacks and pushes `feat-b`, and
/// then `feat-c` onto `feat-b` as it was pushed. Each restack leaves the
/// replaced commits behind, so origin ends with one commit per branch on
/// top of the branch under it.
#[test]
fn a_three_branch_chain_is_restacked_and_pushed_in_order() {
    let stacked = stacked();
    let (app, _) = app_with_kicker();
    let store = stacked.store();
    let old_a = stacked.chain.git("feat-a", &["rev-parse", "HEAD"]);
    let old_b = stacked.chain.git("feat-b", &["rev-parse", "HEAD"]);
    let new_a = stacked.chain.amend_and_force_push("feat-a");

    let response = stacked.restack(&app, &stacked.a).unwrap();

    // Before anything runs, `feat-c` waits on `feat-b`'s push.
    let c_rebase = store
        .get_session(&response.queued[1].rebase_session_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        gate(store, &c_rebase),
        DependencyGate::Waiting("This waits for the push of 'feat-b' to finish first.".to_string())
    );

    let ran = drain(&stacked, &app, None);

    let position = |entry: Ran| {
        ran.iter()
            .position(|ran| *ran == entry)
            .unwrap_or_else(|| panic!("{entry:?} did not happen: {ran:?}"))
    };
    assert!(position(Ran::Rebased("feat-b")) < position(Ran::Pushed("feat-b")));
    assert!(position(Ran::Pushed("feat-b")) < position(Ran::Rebased("feat-c")));
    assert!(position(Ran::Rebased("feat-c")) < position(Ran::Pushed("feat-c")));
    assert!(position(Ran::Rebased("feat-x")) < position(Ran::Pushed("feat-x")));
    assert_eq!(ran.len(), 6, "{ran:?}");
    assert_eq!(stacked.sessions(), 0);

    // On origin: each branch is its one commit on the branch under it.
    let chain = &stacked.chain;
    assert_eq!(chain.origin_git(&["rev-parse", "feat-a"]), new_a);
    assert_eq!(chain.origin_subjects("feat-a", "feat-b"), ["feat-b 1"]);
    assert_eq!(chain.origin_subjects("feat-b", "feat-c"), ["feat-c 1"]);
    assert_eq!(chain.origin_subjects("feat-a", "feat-x"), ["feat-x 1"]);
    assert_eq!(
        chain.origin_subjects("main", "feat-c"),
        ["feat-c 1", "feat-b 1", "feat-a 1, amended"]
    );
    // The commits that were replaced are in no branch.
    let history = chain.origin_git(&["rev-list", "feat-b", "feat-c", "feat-x"]);
    for replaced in [&old_a, &old_b] {
        assert!(!history.lines().any(|sha| sha == replaced), "{replaced}");
    }
    // And each checkout is what it pushed.
    for name in ["feat-b", "feat-c", "feat-x"] {
        assert_eq!(
            chain.git(name, &["rev-parse", "HEAD"]),
            chain.origin_git(&["rev-parse", name]),
            "{name}"
        );
    }
}

/// A restack that fails stops the branches above it and leaves the other
/// branch on the parent alone: `feat-x` is restacked and pushed, and
/// nothing of `feat-b` or `feat-c` reaches origin.
#[test]
fn a_failed_restack_stops_the_branches_above_it_only() {
    let stacked = stacked();
    let (app, _) = app_with_kicker();
    let chain = &stacked.chain;
    let before: Vec<String> = ["feat-b", "feat-c"]
        .iter()
        .map(|name| chain.origin_git(&["rev-parse", name]))
        .collect();
    chain.amend_and_force_push("feat-a");
    stacked.restack(&app, &stacked.a).unwrap();

    let ran = drain(&stacked, &app, Some("feat-b"));

    assert!(ran.contains(&Ran::Rebased("feat-x")), "{ran:?}");
    assert!(ran.contains(&Ran::Pushed("feat-x")), "{ran:?}");
    assert!(
        ran.contains(&Ran::Skipped(
            "feat-b",
            "Skipped because the rebase failed.".to_string()
        )),
        "{ran:?}"
    );
    for name in ["feat-b", "feat-c"] {
        assert!(!ran.contains(&Ran::Rebased(name)), "{ran:?}");
        assert!(!ran.contains(&Ran::Pushed(name)), "{ran:?}");
    }
    // `feat-c`'s rows went with `feat-b`'s push, with the reason on them.
    assert_eq!(stacked.sessions(), 0);
    let skipped: Vec<_> = stacked
        .store()
        .list_commits_for_branch(&stacked.c.id)
        .unwrap()
        .into_iter()
        .filter_map(|commit| commit.session_id)
        .filter_map(|id| stacked.store().get_session(&id).unwrap())
        .map(|session| (session.status, session.error_message))
        .collect();
    assert_eq!(
        skipped,
        [(
            SessionStatus::Cancelled,
            Some("Skipped because the push of 'feat-b' was skipped.".to_string())
        )]
    );
    let after: Vec<String> = ["feat-b", "feat-c"]
        .iter()
        .map(|name| chain.origin_git(&["rev-parse", name]))
        .collect();
    assert_eq!(before, after);
    assert_eq!(chain.origin_subjects("feat-a", "feat-x"), ["feat-x 1"]);
}

// ---------------------------------------------------------------------------
// One workspace clone
// ---------------------------------------------------------------------------

/// The second `prs` test the plan lists: two branches of one remote clone
/// never run together.
///
/// A workspace has one checkout per repository, so the only branches that
/// share a clone are those of two subpaths of one repository. Their
/// restacks need the clone's checkout. Nothing new serialises them: a
/// restack row is a rebase like any other, and the drain holds a branch's
/// queue while another branch of the clone has a session
/// (`sibling_session_in_clone`). Stacked on each other, the dependency
/// orders them as well.
#[test]
fn two_branches_of_one_remote_clone_never_run_together() {
    use crate::test_utils::stack_project::{StackProject, REPO};
    use crate::workspace_setup::clone::sibling_session_in_clone;

    let project = StackProject::new();
    let store = &project.store;
    let remote = |branch: &mut store::Branch| {
        branch.branch_type = store::BranchType::Remote;
        branch.workspace_name = Some("ws-widgets".to_string());
        branch.workspace_status = Some(store::WorkspaceStatus::Running);
    };
    let a = project.branch_on(&project.repo, "feat-a", "main", remote);
    let docs = project.attach(REPO, Some("docs"));
    let api = project.attach(REPO, Some("api"));
    let b = project.branch_on(&docs, "feat-b", "feat-a", remote);
    let x = project.branch_on(&api, "feat-x", "feat-a", remote);
    // `feat-a`'s push is running, so its workspace is not asked whether it
    // is pushed.
    let mut a_push =
        store::Session::new_running(FORCE_PUSH_PROMPT, Path::new("/tmp")).with_branch(&a.id);
    a_push.pipeline = Some(
        PipelineExecution::from_steps(&[])
            .with_kind(PipelineKind::Push)
            .with_push_force(true),
    );
    store.create_session(&a_push).unwrap();
    let (app, _) = app_with_kicker();

    let response = queue_restack_of_children(store, app.handle(), &a.id, None).unwrap();

    let [b_rows, x_rows] = &response.queued[..] else {
        panic!("both subpaths' branches are queued: {response:?}");
    };
    assert_eq!(
        (b_rows.branch_id.as_str(), x_rows.branch_id.as_str()),
        (b.id.as_str(), x.id.as_str())
    );
    let row = |id: &str| store.get_session(id).unwrap().unwrap();
    let live = |branch: &store::Branch| {
        sibling_session_in_clone(store, branch)
            .unwrap()
            .map(|live| live.session_id)
    };

    // While `feat-a` pushes, both wait on it, and both are held behind its
    // session in the clone.
    for rows in [b_rows, x_rows] {
        assert!(matches!(
            gate(store, &row(&rows.rebase_session_id)),
            DependencyGate::Waiting(_)
        ));
    }
    assert_eq!(live(&b).as_deref(), Some(a_push.id.as_str()));

    // The push ends. Nothing then holds either branch, and the drain
    // starts one: `feat-b`'s restack.
    store
        .update_session_status(&a_push.id, SessionStatus::Completed, None, None)
        .unwrap();
    assert_eq!(live(&b), None);
    assert_eq!(live(&x), None);
    assert!(store
        .transition_queued_to_running(&b_rows.rebase_session_id)
        .unwrap());

    // `feat-x`'s queue is held for as long as a session of `feat-b` has
    // the clone: through its restack, and then through its push.
    assert_eq!(live(&x).as_deref(), Some(b_rows.rebase_session_id.as_str()));
    store
        .update_session_status(
            &b_rows.rebase_session_id,
            SessionStatus::Completed,
            None,
            None,
        )
        .unwrap();
    assert!(store
        .transition_queued_to_running(&b_rows.push_session_id)
        .unwrap());
    assert_eq!(live(&x).as_deref(), Some(b_rows.push_session_id.as_str()));
    store
        .update_session_status(
            &b_rows.push_session_id,
            SessionStatus::Completed,
            None,
            None,
        )
        .unwrap();

    // Then `feat-x` has the clone, and `feat-b` is held behind it.
    assert_eq!(live(&x), None);
    assert!(store
        .transition_queued_to_running(&x_rows.rebase_session_id)
        .unwrap());
    assert_eq!(live(&b).as_deref(), Some(x_rows.rebase_session_id.as_str()));
}
