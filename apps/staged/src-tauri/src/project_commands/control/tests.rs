//! Tests for the control request builders, against a fake GitHub and an
//! in-memory store.

use super::*;
use crate::control_server::{Access, Actor, Scope};
use crate::project_commands::add_branch::add_project_branch_with;
use crate::project_commands::add_repo::add_project_repo_impl;
use crate::project_commands::create::{create_project_impl, CreatedProject};
use crate::project_commands::repo_spec::tests::{pull_request, FakeHost};
use crate::store;

fn store() -> Arc<Store> {
    Arc::new(Store::in_memory().unwrap())
}

/// The grant a session holds, as a session start mints it: every project,
/// read-write.
fn session_grant(session_id: &str) -> ControlGrant {
    ControlGrant::for_session(session_id.to_string(), 1, None)
}

/// The grant a connected app approved for every project holds.
fn all_projects_app_grant(grant_id: &str) -> ControlGrant {
    ControlGrant {
        actor: Actor::App {
            grant_id: grant_id.to_string(),
            client: "test".to_string(),
        },
        scope: Scope::AllProjects,
        branch_id: None,
        access: Access::ReadWrite,
    }
}

fn session(session_id: &str) -> ProjectCreator {
    ProjectCreator::for_grant(&session_grant(session_id))
}

fn bare(name: &str) -> ControlCreateProject {
    ControlCreateProject {
        name: name.to_string(),
        ..Default::default()
    }
}

fn repo(github_repo: &str) -> RepoSpecRequest {
    RepoSpecRequest {
        github_repo: github_repo.to_string(),
        ..Default::default()
    }
}

fn with_repo(name: &str, repo: RepoSpecRequest) -> ControlCreateProject {
    ControlCreateProject {
        repo: Some(repo),
        ..bare(name)
    }
}

/// A control create from request to rows: what the `create_project` arm
/// does for a control caller, short of the background setup.
fn create(
    host: &FakeHost,
    store: &Arc<Store>,
    creator: ProjectCreator,
    ask: ControlCreateProject,
) -> Result<CreatedProject, String> {
    let request = create_project_request(host, store, creator, ask, true)?;
    write(store, request)
}

fn write(store: &Arc<Store>, request: CreateProjectRequest) -> Result<CreatedProject, String> {
    create_project_impl(Arc::clone(store), request, true)
}

fn created_by(store: &Store, project_id: &str) -> Option<String> {
    store.get_project(project_id).unwrap().unwrap().created_by
}

/// A local project the user made, holding `acme/widgets` on `branch`: the
/// repo row and its branch row, as an add writes them. The branch row is
/// what says a branch is in the project.
fn project_with_widgets(store: &Store, branch: &str, subpath: Option<&str>) -> String {
    let project = store::Project::named("alpha");
    store.create_project(&project).unwrap();
    let repo = store::ProjectRepo::new(&project.id, "acme/widgets", subpath.map(str::to_string));
    store.create_project_repo(&repo, branch).unwrap();
    store
        .create_branch(
            &store::Branch::new(&project.id, branch, "origin/main").with_project_repo(&repo.id),
        )
        .unwrap();
    project.id
}

fn add(repo: RepoSpecRequest) -> ControlAddRepo {
    ControlAddRepo { repo, reason: None }
}

// --- Who created it -----------------------------------------------

#[test]
fn a_session_creates_a_project_stamped_with_its_session_id() {
    let store = store();
    let host = FakeHost::with_widgets();
    let creator = session("s1");
    assert_eq!(creator.actor, "session:s1");

    let created = create(&host, &store, creator, bare("Fix login")).unwrap();

    assert_eq!(
        created_by(&store, &created.project.id).as_deref(),
        Some("session:s1")
    );
    assert_eq!(created.project.location, store::ProjectLocation::Local);
}

#[test]
fn an_all_projects_app_creates_a_project_stamped_with_its_grant_id() {
    let store = store();
    let host = FakeHost::with_widgets();
    let creator = ProjectCreator::for_grant(&all_projects_app_grant("g1"));
    assert_eq!(creator.actor, "app:g1");

    let created = create(&host, &store, creator, bare("Fix login")).unwrap();

    assert_eq!(
        created_by(&store, &created.project.id).as_deref(),
        Some("app:g1")
    );
}

/// A repo, a pull request and a note change nothing about the stamp.
#[test]
fn a_project_created_with_a_repo_is_stamped_too() {
    let store = store();
    let host = FakeHost::with_widgets();

    let created = create(
        &host,
        &store,
        session("s1"),
        with_repo("Fix login", repo("acme/widgets")),
    )
    .unwrap();

    assert_eq!(
        created_by(&store, &created.project.id).as_deref(),
        Some("session:s1")
    );
    assert!(created.initial_repo.is_some());
}

// --- How many it may create ---------------------------------------

/// A session creates as many projects as it is asked to, and so does a
/// connected app. Each project is stamped with the actor that made it.
#[test]
fn a_session_and_an_app_may_create_any_number_of_projects() {
    let store = store();
    let host = FakeHost::with_widgets();
    let app = ProjectCreator::for_grant(&all_projects_app_grant("g1"));

    for (creator, stamp) in [(session("s1"), "session:s1"), (app, "app:g1")] {
        for n in 0..25 {
            let created = create(
                &host,
                &store,
                creator.clone(),
                bare(&format!("{stamp} project {n}")),
            )
            .unwrap_or_else(|e| panic!("{stamp} project {n}: {e}"));
            assert_eq!(
                created_by(&store, &created.project.id).as_deref(),
                Some(stamp)
            );
        }
    }

    assert_eq!(store.list_projects().unwrap().len(), 50);
}

// --- A name already in use ----------------------------------------

/// A taken name used to be refused only by the shared body, after the
/// resolver had asked GitHub about the repository.
#[test]
fn a_taken_name_is_refused_before_github_is_asked_anything() {
    let store = store();
    let host = FakeHost::with_widgets();
    create(&host, &store, session("s1"), bare("Fix login")).unwrap();

    let err = create_project_request(
        &host,
        &store,
        session("s2"),
        with_repo(" Fix login ", repo("acme/widgets")),
        true,
    )
    .unwrap_err();

    assert_eq!(err, "A project named \"Fix login\" already exists.");
    assert!(host.calls().is_empty(), "{:?}", host.calls());
}

/// With a subpath the stored name is not known until the repository is
/// (`Project::with_subpath` extends a project named after its repository),
/// so the early check lets a request through while a candidate is free, and
/// the shared body decides.
#[test]
fn a_name_that_may_be_extended_is_left_to_the_shared_body() {
    let store = store();
    let mut host = FakeHost::with_widgets();
    host.add_directory("acme/widgets", "services/auth");
    create(&host, &store, session("s1"), bare("widgets")).unwrap();
    let in_auth = |name: &str| {
        with_repo(
            name,
            RepoSpecRequest {
                subpath: Some("/services/auth/".to_string()),
                ..repo("Acme/Widgets")
            },
        )
    };

    // Named after the repository as GitHub spells it: stored extended.
    let extended = create(&host, &store, session("s1"), in_auth("widgets")).unwrap();
    assert_eq!(extended.project.name, "widgets (services/auth)");

    // Both candidates are taken now, so the same request is refused early.
    let calls_before = host.calls().len();
    let err =
        create_project_request(&host, &store, session("s1"), in_auth("widgets"), true).unwrap_err();
    assert_eq!(err, "A project named \"widgets\" already exists.");
    assert_eq!(host.calls().len(), calls_before, "nothing more was asked");

    // A name that is not the repository's is stored as given. `Fix login`
    // is taken, but `Fix login (services/auth)` is free and the repository
    // is not known yet, so the request passes the early check.
    create(&host, &store, session("s1"), bare("Fix login")).unwrap();
    let request =
        create_project_request(&host, &store, session("s1"), in_auth("Fix login"), true).unwrap();
    // The shared body knows the stored name and refuses it.
    let err = write(&store, request).unwrap_err();
    assert_eq!(err, "A project named \"Fix login\" already exists.");
}

// --- What is refused before GitHub is asked ------------------------

#[test]
fn a_blank_name_is_refused_before_anything_is_looked_up() {
    let store = store();
    let host = FakeHost::with_widgets();

    let err = create_project_request(
        &host,
        &store,
        session("s1"),
        with_repo("   ", repo("acme/widgets")),
        true,
    )
    .unwrap_err();

    assert_eq!(err, "Project name is required");
    assert!(host.calls().is_empty(), "{:?}", host.calls());
}

/// The forms never offer a remote project without `sq`, and the shared
/// body would create a local one instead. A control caller asked for a
/// remote project by name, so it is told.
#[test]
fn a_remote_project_without_sq_is_refused_and_nothing_is_written() {
    let store = store();
    let host = FakeHost::with_widgets();
    let ask = ControlCreateProject {
        remote: true,
        ..with_repo("Cloud", repo("acme/widgets"))
    };

    let err = create_project_request(&host, &store, session("s1"), ask.clone(), false).unwrap_err();

    assert!(err.contains("`sq`"), "{err}");
    assert!(host.calls().is_empty(), "{:?}", host.calls());
    assert!(store.list_projects().unwrap().is_empty());

    // With `sq` the same request is a remote project.
    let request = create_project_request(&host, &store, session("s1"), ask, true).unwrap();
    assert_eq!(request.location.as_deref(), Some("remote"));
    let created = write(&store, request).unwrap();
    assert_eq!(created.project.location, store::ProjectLocation::Remote);
}

#[test]
fn a_local_project_does_not_care_whether_sq_is_installed() {
    let store = store();
    let host = FakeHost::with_widgets();
    let request =
        create_project_request(&host, &store, session("s1"), bare("Local"), false).unwrap();
    assert_eq!(request.location.as_deref(), Some("local"));
}

#[test]
fn a_project_without_a_repo_asks_github_nothing() {
    let store = store();
    let host = FakeHost::with_widgets();

    let request =
        create_project_request(&host, &store, session("s1"), bare("Fix login"), true).unwrap();

    assert!(host.calls().is_empty(), "{:?}", host.calls());
    assert_eq!(request.name, "Fix login");
    assert!(request.github_repo.is_none());
    assert!(request.pr_note.is_none());
    assert_eq!(request.created_by, Some(session("s1")));
}

// --- The repository -----------------------------------------------

#[test]
fn the_repository_is_resolved_the_way_a_form_would_check_it() {
    let store = store();
    let mut host = FakeHost::with_widgets();
    host.add_directory("acme/widgets", "services/auth");

    let request = create_project_request(
        &host,
        &store,
        session("s1"),
        with_repo(
            "Fix login",
            RepoSpecRequest {
                subpath: Some("/services/auth/".to_string()),
                ..repo("Acme/Widgets")
            },
        ),
        true,
    )
    .unwrap();

    assert_eq!(request.github_repo.as_deref(), Some("acme/widgets"));
    assert_eq!(request.subpath.as_deref(), Some("services/auth"));
    assert_eq!(request.default_branch.as_deref(), Some("main"));
    assert_eq!(request.branch_name, None, "left for the body to infer");
    assert_eq!(request.pr_number, None);
    assert_eq!(request.head_repo, None);
    assert_eq!(request.pr_note, None);
}

#[test]
fn a_repo_github_does_not_know_is_refused_and_nothing_is_written() {
    let store = store();
    let host = FakeHost::with_widgets();

    let err = create(
        &host,
        &store,
        session("s1"),
        with_repo("Fix login", repo("acme/missing")),
    )
    .unwrap_err();

    assert!(err.contains("was not found on GitHub"), "{err}");
    assert!(store.list_projects().unwrap().is_empty());
}

#[test]
fn a_subpath_that_is_not_in_the_repo_is_refused() {
    let store = store();
    let host = FakeHost::with_widgets();

    let err = create(
        &host,
        &store,
        session("s1"),
        with_repo(
            "Fix login",
            RepoSpecRequest {
                subpath: Some("no/such/dir".to_string()),
                ..repo("acme/widgets")
            },
        ),
    )
    .unwrap_err();

    assert!(err.contains("Subpath 'no/such/dir'"), "{err}");
    assert!(store.list_projects().unwrap().is_empty());
}

#[test]
fn creating_at_a_monorepo_root_is_refused_unless_overridden() {
    let store = store();
    let mut host = FakeHost::with_widgets();
    host.module_counts.insert("acme/widgets".to_string(), 20);

    let err = create(
        &host,
        &store,
        session("s1"),
        with_repo("Fix login", repo("acme/widgets")),
    )
    .unwrap_err();
    assert!(err.contains("monorepo"), "{err}");
    assert!(
        err.contains("--allow-monorepo-root"),
        "the refusal names the way past it: {err}"
    );
    assert!(store.list_projects().unwrap().is_empty());

    let created = create(
        &host,
        &store,
        session("s1"),
        with_repo(
            "Fix login",
            RepoSpecRequest {
                allow_monorepo_root: true,
                ..repo("acme/widgets")
            },
        ),
    )
    .unwrap();
    let initial = created.initial_repo.expect("created with the repo");
    assert_eq!(initial.repo.subpath, None);
}

#[test]
fn adding_a_monorepo_root_is_refused_unless_overridden() {
    let store = store();
    let project_id = project_with_widgets(&store, "fix-login", None);
    let mut host = FakeHost::with_widgets();
    host.add_repo("acme/platform", "main");
    host.module_counts.insert("acme/platform".to_string(), 35);

    let err = add_repo_request(&host, &store, &project_id, add(repo("acme/platform"))).unwrap_err();
    assert!(err.contains("--allow-monorepo-root"), "{err}");

    let request = add_repo_request(
        &host,
        &store,
        &project_id,
        add(RepoSpecRequest {
            allow_monorepo_root: true,
            ..repo("acme/platform")
        }),
    )
    .unwrap();
    assert_eq!(request.github_repo, "acme/platform");
    assert_eq!(request.subpath, None);
}

// --- Pull requests ------------------------------------------------

#[test]
fn a_pull_request_brings_its_branch_base_number_and_note() {
    let store = store();
    let mut host = FakeHost::with_widgets();
    host.add_pull_request(
        "acme/widgets",
        pull_request(42, "fix-login", Some("fork/widgets")),
    );

    let created = create(
        &host,
        &store,
        session("s1"),
        with_repo(
            "Fix login",
            RepoSpecRequest {
                pr_number: Some(42),
                ..repo("acme/widgets")
            },
        ),
    )
    .unwrap();

    let initial = created.initial_repo.expect("created with the repo");
    assert_eq!(initial.branch.branch_name, "fix-login");
    assert_eq!(initial.branch.head_repo.as_deref(), Some("fork/widgets"));
    assert_eq!(initial.branch.pr_number, Some(42));
    assert_eq!(initial.branch.base_branch, "origin/develop");
    // The forms write this note with a second command. A control caller
    // makes one call, so the body writes it.
    let notes = store.list_project_notes(&created.project.id).unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].title, "PR #42: Change 42");
    assert_eq!(notes[0].content, "Why change 42 is needed.");
}

/// The forms write the note for a branch whose open pull request the
/// picker found, not only for one picked by number.
#[test]
fn a_branch_with_an_open_pull_request_gets_the_note_too() {
    let store = store();
    let mut host = FakeHost::with_widgets();
    host.branch_pull_requests.insert(
        ("acme/widgets".to_string(), "fix-login".to_string()),
        vec![pull_request(7, "fix-login", Some("acme/widgets"))],
    );

    let request = create_project_request(
        &host,
        &store,
        session("s1"),
        with_repo(
            "Fix login",
            RepoSpecRequest {
                branch_name: Some("fix-login".to_string()),
                ..repo("acme/widgets")
            },
        ),
        true,
    )
    .unwrap();

    assert_eq!(request.pr_number, Some(7));
    assert_eq!(
        request.pr_note,
        Some(PrNote {
            title: "PR #7: Change 7".to_string(),
            content: "Why change 7 is needed.".to_string(),
        })
    );
}

#[test]
fn a_project_without_a_pull_request_gets_no_note() {
    let store = store();
    let host = FakeHost::with_widgets();

    let created = create(
        &host,
        &store,
        session("s1"),
        with_repo("Fix login", repo("acme/widgets")),
    )
    .unwrap();

    assert!(store
        .list_project_notes(&created.project.id)
        .unwrap()
        .is_empty());
}

// --- Adding a repo ------------------------------------------------

#[test]
fn adding_to_a_project_that_does_not_exist_is_refused_before_any_lookup() {
    let store = store();
    let host = FakeHost::with_widgets();

    let err = add_repo_request(&host, &store, "nope", add(repo("acme/widgets"))).unwrap_err();

    assert_eq!(err, "Project not found: nope");
    assert!(host.calls().is_empty(), "{:?}", host.calls());
}

#[test]
fn an_added_repo_is_resolved_and_its_reason_passed_through() {
    let store = store();
    let project_id = project_with_widgets(&store, "fix-login", None);
    let mut host = FakeHost::with_widgets();
    host.add_repo("acme/gadgets", "trunk");
    host.add_directory("acme/gadgets", "packages/ui");

    let request = add_repo_request(
        &host,
        &store,
        &project_id,
        ControlAddRepo {
            repo: RepoSpecRequest {
                subpath: Some("packages/ui/".to_string()),
                ..repo("ACME/Gadgets")
            },
            reason: Some("  The buttons live here.  ".to_string()),
        },
    )
    .unwrap();

    assert_eq!(request.github_repo, "acme/gadgets");
    assert_eq!(request.subpath.as_deref(), Some("packages/ui"));
    assert_eq!(request.default_branch.as_deref(), Some("trunk"));
    assert_eq!(request.branch_name, None);
    assert_eq!(request.reason.as_deref(), Some("The buttons live here."));
    assert_eq!(
        request.set_as_primary, None,
        "a control caller never chooses the primary repo"
    );
    assert_eq!(request.pr_note, None);
}

#[test]
fn a_blank_reason_is_no_reason() {
    let store = store();
    let project_id = project_with_widgets(&store, "fix-login", None);
    let mut host = FakeHost::with_widgets();
    host.add_repo("acme/gadgets", "main");

    let request = add_repo_request(
        &host,
        &store,
        &project_id,
        ControlAddRepo {
            repo: repo("acme/gadgets"),
            reason: Some("   ".to_string()),
        },
    )
    .unwrap();

    assert_eq!(request.reason, None);
}

#[test]
fn an_explicit_branch_the_repo_already_has_in_the_project_is_refused() {
    let store = store();
    let project_id = project_with_widgets(&store, "fix-login", None);
    let mut host = FakeHost::with_widgets();
    host.add_directory("acme/widgets", "services/auth");
    host.add_repo("acme/gadgets", "main");
    let in_auth = |github_repo: &str, branch: Option<&str>| {
        add(RepoSpecRequest {
            subpath: Some("services/auth".to_string()),
            branch_name: branch.map(str::to_string),
            ..repo(github_repo)
        })
    };

    // The name is compared as GitHub spells it, whatever was typed.
    let err = add_repo_request(
        &host,
        &store,
        &project_id,
        in_auth("Acme/Widgets", Some("fix-login")),
    )
    .unwrap_err();
    assert_eq!(
        err,
        "Branch 'fix-login' of 'acme/widgets' is already attached to this project at the \
         repository root. A branch can be checked out once per project, so give a different \
         branch name."
    );

    // Another branch of the same repo is fine.
    add_repo_request(
        &host,
        &store,
        &project_id,
        in_auth("acme/widgets", Some("fix-login-auth")),
    )
    .unwrap();
    // So is no branch at all: the body infers a name and keeps it apart
    // from the one already attached.
    let inferred =
        add_repo_request(&host, &store, &project_id, in_auth("acme/widgets", None)).unwrap();
    assert_eq!(inferred.branch_name, None);
    // And the same branch name in another repository, which has its own
    // clone.
    add_repo_request(
        &host,
        &store,
        &project_id,
        add(RepoSpecRequest {
            branch_name: Some("fix-login".to_string()),
            ..repo("acme/gadgets")
        }),
    )
    .unwrap();
}

#[test]
fn a_pull_request_whose_branch_is_already_attached_is_refused() {
    let store = store();
    let project_id = project_with_widgets(&store, "fix-login", Some("services/auth"));
    let mut host = FakeHost::with_widgets();
    host.add_pull_request("acme/widgets", pull_request(42, "fix-login", None));

    let err = add_repo_request(
        &host,
        &store,
        &project_id,
        add(RepoSpecRequest {
            pr_number: Some(42),
            allow_monorepo_root: true,
            ..repo("acme/widgets")
        }),
    )
    .unwrap_err();

    assert!(
        err.contains("Branch 'fix-login' of 'acme/widgets' is already attached")
            && err.contains("at subpath 'services/auth'"),
        "{err}"
    );
}

/// A control caller's request asks the shared body to check the branch
/// again beside its write.
#[test]
fn a_control_add_has_its_branch_checked_again_at_the_write() {
    let store = store();
    let project_id = project_with_widgets(&store, "fix-login", None);
    let mut host = FakeHost::with_widgets();
    host.add_repo("acme/gadgets", "main");

    let request = add_repo_request(&host, &store, &project_id, add(repo("acme/gadgets"))).unwrap();

    assert!(request.refuse_branch_in_use);
}

/// The rows an add writes, for a request that passed the early checks.
fn write_add(
    store: &Arc<Store>,
    project_id: &str,
    request: AddProjectRepoRequest,
) -> Result<store::ProjectRepo, String> {
    tauri::async_runtime::block_on(add_project_repo_impl(
        Arc::clone(store),
        project_id.to_string(),
        request.github_repo,
        request.branch_name,
        request.subpath,
        request.set_as_primary,
        request.reason,
        request.pr_number,
        request.default_branch,
        request.head_repo,
        request.refuse_branch_in_use,
    ))
    .map(|added| added.repo)
}

/// `acme/widgets` with the directories the parallel adds below attach.
fn widgets_with_services() -> FakeHost {
    let mut host = FakeHost::with_widgets();
    host.add_directory("acme/widgets", "services/auth");
    host.add_directory("acme/widgets", "services/billing");
    host
}

fn branch_in(subpath: &str, branch: &str) -> ControlAddRepo {
    add(RepoSpecRequest {
        subpath: Some(subpath.to_string()),
        branch_name: Some(branch.to_string()),
        ..repo("acme/widgets")
    })
}

/// The gap the review found: the branch was checked before the shared
/// body's awaits and not again, so two adds of one branch that overlapped
/// both passed, and the second checkout failed in the background. Both
/// requests here passed the early check before either wrote.
#[test]
fn two_adds_of_one_branch_that_both_passed_the_early_check_cannot_both_be_written() {
    let store = store();
    let project_id = project_with_widgets(&store, "main-work", None);
    let host = widgets_with_services();
    let first = add_repo_request(
        &host,
        &store,
        &project_id,
        branch_in("services/auth", "fix-login"),
    )
    .unwrap();
    let second = add_repo_request(
        &host,
        &store,
        &project_id,
        branch_in("services/billing", "fix-login"),
    )
    .unwrap();

    write_add(&store, &project_id, first).unwrap();
    let err = write_add(&store, &project_id, second).unwrap_err();

    assert_eq!(
        err,
        "Branch 'fix-login' of 'acme/widgets' is already attached to this project at subpath \
         'services/auth'. A branch can be checked out once per project, so give a different \
         branch name."
    );
    let repos = store.list_project_repos(&project_id).unwrap();
    assert_eq!(repos.len(), 2, "the project's own repo and the first add");
    let branches: Vec<String> = store
        .list_branches_for_project(&project_id)
        .unwrap()
        .into_iter()
        .map(|branch| branch.branch_name)
        .collect();
    assert_eq!(
        branches,
        ["main-work", "fix-login"],
        "the project's own branch, and only the first add wrote one"
    );
}

/// The same with the writes racing for real: of several adds of one branch
/// to different subpaths, exactly one is written.
#[test]
fn racing_adds_of_one_branch_write_exactly_one() {
    let store = store();
    let project_id = project_with_widgets(&store, "main-work", None);
    let subpaths: Vec<String> = (0..6).map(|n| format!("services/s{n}")).collect();
    let mut host = FakeHost::with_widgets();
    for subpath in &subpaths {
        host.add_directory("acme/widgets", subpath);
    }
    let requests: Vec<AddProjectRepoRequest> = subpaths
        .iter()
        .map(|subpath| {
            add_repo_request(&host, &store, &project_id, branch_in(subpath, "fix-login")).unwrap()
        })
        .collect();
    let start = std::sync::Barrier::new(requests.len());

    let written = std::thread::scope(|scope| {
        let adds: Vec<_> = requests
            .into_iter()
            .map(|request| {
                let (store, project_id, start) = (&store, &project_id, &start);
                scope.spawn(move || {
                    start.wait();
                    write_add(store, project_id, request).is_ok()
                })
            })
            .collect();
        adds.into_iter()
            .map(|add| add.join().unwrap())
            .filter(|written| *written)
            .count()
    });

    assert_eq!(written, 1);
    let attached = store
        .list_branches_for_project(&project_id)
        .unwrap()
        .iter()
        .filter(|branch| branch.branch_name == "fix-login")
        .count();
    assert_eq!(attached, 1);
    // The six adds were of six subpaths: only the winner's repo row is there,
    // beside the one the project began with.
    assert_eq!(store.list_project_repos(&project_id).unwrap().len(), 2);
}

/// A request from a form is not held to the check, as before: the body
/// writes the branch the user picked.
#[test]
fn an_add_from_a_form_is_not_refused_at_the_write() {
    let store = store();
    let project_id = project_with_widgets(&store, "fix-login", None);

    let repo = write_add(
        &store,
        &project_id,
        AddProjectRepoRequest {
            github_repo: "acme/widgets".to_string(),
            branch_name: Some("fix-login".to_string()),
            subpath: Some("services/auth".to_string()),
            default_branch: Some("main".to_string()),
            ..Default::default()
        },
    )
    .unwrap();

    let on_repo: Vec<String> = store
        .list_branches_for_project(&project_id)
        .unwrap()
        .into_iter()
        .filter(|branch| branch.project_repo_id.as_deref() == Some(repo.id.as_str()))
        .map(|branch| branch.branch_name)
        .collect();
    assert_eq!(on_repo, ["fix-login"]);
}

/// A pull request already attached is refused by its number, whatever the
/// worktree code renamed its local branch to.
#[test]
fn a_pull_request_whose_branch_was_renamed_is_refused_by_its_number() {
    let store = store();
    let project = store::Project::named("alpha");
    store.create_project(&project).unwrap();
    // As the worktree code leaves it when another project's worktree holds
    // `fix-login`: both rows renamed, the pull request number kept.
    let attached = store::ProjectRepo::new(&project.id, "acme/widgets", None);
    store.create_project_repo(&attached, "fix-login-2").unwrap();
    let branch = store::Branch::new(&project.id, "fix-login-2", "origin/main")
        .with_project_repo(&attached.id)
        .with_pr(42);
    store.create_branch(&branch).unwrap();
    let mut host = widgets_with_services();
    host.add_pull_request("acme/widgets", pull_request(42, "fix-login", None));
    let ask = || {
        add(RepoSpecRequest {
            pr_number: Some(42),
            subpath: Some("services/auth".to_string()),
            ..repo("acme/widgets")
        })
    };

    let err = add_repo_request(&host, &store, &project.id, ask()).unwrap_err();

    assert!(
        err.contains("Branch 'fix-login' of 'acme/widgets' is already attached")
            && err.contains("checked out as 'fix-login-2'"),
        "{err}"
    );
    // Another pull request of the repository is free.
    host.add_pull_request("acme/widgets", pull_request(43, "fix-logout", None));
    add_repo_request(
        &host,
        &store,
        &project.id,
        add(RepoSpecRequest {
            pr_number: Some(43),
            subpath: Some("services/auth".to_string()),
            ..repo("acme/widgets")
        }),
    )
    .unwrap();
}

#[test]
fn an_added_pull_request_carries_its_branch_base_and_note() {
    let store = store();
    let project_id = project_with_widgets(&store, "fix-login", None);
    let mut host = FakeHost::with_widgets();
    host.add_repo("acme/gadgets", "main");
    host.add_pull_request(
        "acme/gadgets",
        pull_request(9, "new-button", Some("fork/gadgets")),
    );

    let request = add_repo_request(
        &host,
        &store,
        &project_id,
        add(RepoSpecRequest {
            pr_number: Some(9),
            ..repo("acme/gadgets")
        }),
    )
    .unwrap();

    assert_eq!(request.branch_name.as_deref(), Some("new-button"));
    assert_eq!(request.default_branch.as_deref(), Some("develop"));
    assert_eq!(request.pr_number, Some(9));
    assert_eq!(request.head_repo.as_deref(), Some("fork/gadgets"));
    assert_eq!(
        request.pr_note,
        Some(PrNote {
            title: "PR #9: Change 9".to_string(),
            content: "Why change 9 is needed.".to_string(),
        })
    );
}

// --- Adding a branch to an attached repo --------------------------

/// The project's one repo row.
fn widgets_row(store: &Store, project_id: &str) -> String {
    let mut repos = store.list_project_repos(project_id).unwrap();
    assert_eq!(repos.len(), 1);
    repos.remove(0).id
}

fn branch_on(project_repo_id: &str, branch: &str) -> ControlAddBranch {
    ControlAddBranch {
        project_repo_id: project_repo_id.to_string(),
        branch_name: Some(branch.to_string()),
        ..Default::default()
    }
}

fn pull_request_on(project_repo_id: &str, number: u64) -> ControlAddBranch {
    ControlAddBranch {
        project_repo_id: project_repo_id.to_string(),
        pr_number: Some(number),
        ..Default::default()
    }
}

/// The repo row names the repository. Its subpath and a monorepo's root
/// were settled when it was attached, so neither is asked about again.
#[test]
fn a_branch_for_an_attached_repo_is_resolved_against_that_repo() {
    let store = store();
    let project_id = project_with_widgets(&store, "fix-login", Some("services/auth"));
    let row = widgets_row(&store, &project_id);
    // A monorepo, and a GitHub that was never told of the subpath.
    let mut host = FakeHost::with_widgets();
    host.module_counts.insert("acme/widgets".to_string(), 500);

    let request =
        add_branch_request(&host, &store, &project_id, branch_on(&row, " fix-docs ")).unwrap();

    assert_eq!(request.project_repo_id, row);
    assert_eq!(request.branch_name, "fix-docs");
    assert_eq!(request.default_branch.as_deref(), Some("main"));
    assert_eq!(request.pr_number, None);
    assert_eq!(request.head_repo, None);
    assert_eq!(request.pr_note, None);
    assert_eq!(
        host.calls(),
        [
            "branch-pr acme/widgets@fix-docs",
            "default-branch acme/widgets",
            "repo acme/widgets",
        ]
    );
}

/// A later branch cannot take the name inferred from the project's, which
/// the first branch has.
#[test]
fn an_added_branch_needs_a_name_or_a_pull_request() {
    let store = store();
    let project_id = project_with_widgets(&store, "fix-login", None);
    let row = widgets_row(&store, &project_id);
    let host = FakeHost::with_widgets();

    for blank in [None, Some("  ".to_string())] {
        let err = add_branch_request(
            &host,
            &store,
            &project_id,
            ControlAddBranch {
                project_repo_id: row.clone(),
                branch_name: blank,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(
            err,
            "Give a branch name or a pull request: 'acme/widgets' already has a branch in \
             this project, so a new one cannot take the project's name."
        );
    }
    assert!(host.calls().is_empty(), "{:?}", host.calls());
}

#[test]
fn an_added_branch_the_repo_already_has_is_refused_before_github_is_asked() {
    let store = store();
    let project_id = project_with_widgets(&store, "fix-login", None);
    let row = widgets_row(&store, &project_id);
    let host = FakeHost::with_widgets();

    let err =
        add_branch_request(&host, &store, &project_id, branch_on(&row, "fix-login")).unwrap_err();

    assert_eq!(
        err,
        "Branch 'fix-login' of 'acme/widgets' is already attached to this project at the \
         repository root. A branch can be checked out once per project, so give a different \
         branch name."
    );
    assert!(host.calls().is_empty(), "{:?}", host.calls());
}

/// The refusals that need nothing of GitHub: a remote project, and a repo
/// row that is not the project's.
#[test]
fn a_branch_for_a_remote_project_or_another_projects_repo_is_refused_before_any_lookup() {
    let store = store();
    let project_id = project_with_widgets(&store, "fix-login", None);
    let row = widgets_row(&store, &project_id);
    let other = store::Project::named("beta");
    store.create_project(&other).unwrap();
    let host = FakeHost::with_widgets();

    let err =
        add_branch_request(&host, &store, &other.id, branch_on(&row, "fix-docs")).unwrap_err();
    assert_eq!(err, format!("Repository not found in this project: {row}"));

    let mut remote = store::Project::named("cloud");
    remote.location = store::ProjectLocation::Remote;
    store.create_project(&remote).unwrap();
    let remote_repo = store::ProjectRepo::new(&remote.id, "acme/widgets", None);
    store
        .create_project_repo(&remote_repo, "fix-login")
        .unwrap();
    let err = add_branch_request(
        &host,
        &store,
        &remote.id,
        branch_on(&remote_repo.id, "fix-docs"),
    )
    .unwrap_err();
    assert_eq!(
        err,
        "Cannot add another branch of 'acme/widgets' to 'cloud': it is a remote project, \
         and a workspace has one checkout per repository."
    );

    assert!(host.calls().is_empty(), "{:?}", host.calls());
}

#[test]
fn an_added_branchs_pull_request_brings_its_branch_base_fork_and_note() {
    let store = store();
    let project_id = project_with_widgets(&store, "fix-login", None);
    let row = widgets_row(&store, &project_id);
    let mut host = FakeHost::with_widgets();
    host.add_pull_request(
        "acme/widgets",
        pull_request(9, "new-button", Some("fork/widgets")),
    );

    let request = add_branch_request(&host, &store, &project_id, pull_request_on(&row, 9)).unwrap();

    assert_eq!(request.project_repo_id, row);
    assert_eq!(request.branch_name, "new-button");
    assert_eq!(request.default_branch.as_deref(), Some("develop"));
    assert_eq!(request.pr_number, Some(9));
    assert_eq!(request.head_repo.as_deref(), Some("fork/widgets"));
    assert_eq!(
        request.pr_note,
        Some(PrNote {
            title: "PR #9: Change 9".to_string(),
            content: "Why change 9 is needed.".to_string(),
        })
    );

    // A name given with the pull request must be its head branch.
    let err = add_branch_request(
        &host,
        &store,
        &project_id,
        ControlAddBranch {
            branch_name: Some("other".to_string()),
            ..pull_request_on(&row, 9)
        },
    )
    .unwrap_err();
    assert!(
        err.contains("Pull request #9's branch is 'new-button', not 'other'"),
        "{err}"
    );
}

/// The base a caller chooses is where the branch starts, so it must be a
/// branch of the repo row's repository.
#[test]
fn an_added_branchs_chosen_base_must_exist_in_the_repository() {
    let store = store();
    let project_id = project_with_widgets(&store, "fix-login", None);
    let row = widgets_row(&store, &project_id);
    let mut host = FakeHost::with_widgets();
    host.add_branch("acme/widgets", "release/2.x");
    let based_on = |base: &str| ControlAddBranch {
        base: Some(base.to_string()),
        ..branch_on(&row, "backport")
    };

    let err = add_branch_request(&host, &store, &project_id, based_on("nope")).unwrap_err();
    assert_eq!(err, "Base branch 'nope' was not found in 'acme/widgets'.");

    let request = add_branch_request(&host, &store, &project_id, based_on("release/2.x")).unwrap();
    assert_eq!(request.default_branch.as_deref(), Some("release/2.x"));
    assert!(!host.asked("default-branch acme/widgets"));
}

/// The resolver follows a pull request to the repository a fork was forked
/// from. For a new attachment that repository is the one attached. Here
/// the repo row is the fork, where that pull request's branch cannot be
/// fetched.
#[test]
fn a_pull_request_found_only_in_the_forks_parent_is_refused() {
    let store = store();
    let project = store::Project::named("alpha");
    store.create_project(&project).unwrap();
    let fork = store::ProjectRepo::new(&project.id, "forker/widgets", None);
    store.create_project_repo(&fork, "fix-login").unwrap();
    let mut host = FakeHost::with_widgets();
    host.add_repo("forker/widgets", "main");
    host.parents
        .insert("forker/widgets".to_string(), "acme/widgets".to_string());
    host.add_pull_request(
        "acme/widgets",
        pull_request(9, "new-button", Some("forker/widgets")),
    );

    let err =
        add_branch_request(&host, &store, &project.id, pull_request_on(&fork.id, 9)).unwrap_err();

    assert_eq!(
        err,
        "Pull request #9 is in 'acme/widgets', not in 'forker/widgets', the repository the \
         branch would be added to. Add 'acme/widgets' to the project to check it out."
    );
}

/// The rows a control caller's add-branch request becomes, short of the
/// background setup. A base is always resolved by then, so GitHub is not
/// asked again.
fn write_branch(
    store: &Store,
    project_id: &str,
    request: AddProjectBranchRequest,
) -> Result<store::Branch, String> {
    add_project_branch_with(
        store,
        project_id,
        request,
        &|base, _| format!("origin/{}", base.expect("the request names its base")),
        |_| {},
    )
}

/// A pull request given by number alone has no branch name to check before
/// GitHub is asked. Its request is refused at the write, where the pull
/// request the project already has is seen, as every add-branch request is
/// judged again.
#[test]
fn a_pull_request_the_project_already_has_is_refused_at_the_write() {
    let store = store();
    let project_id = project_with_widgets(&store, "fix-login", None);
    let row = widgets_row(&store, &project_id);
    let mut host = FakeHost::with_widgets();
    host.add_pull_request("acme/widgets", pull_request(9, "new-button", None));

    let first = add_branch_request(&host, &store, &project_id, pull_request_on(&row, 9)).unwrap();
    let second = add_branch_request(&host, &store, &project_id, pull_request_on(&row, 9)).unwrap();
    let written = write_branch(&store, &project_id, first).unwrap();
    let err = write_branch(&store, &project_id, second).unwrap_err();

    assert_eq!(written.branch_name, "new-button");
    assert_eq!(written.base_branch, "origin/develop");
    assert_eq!(written.pr_number, Some(9));
    assert_eq!(written.project_repo_id.as_deref(), Some(row.as_str()));
    assert!(
        err.contains("Branch 'new-button' of 'acme/widgets' is already attached"),
        "{err}"
    );
    let branches = store.list_branches_for_project(&project_id).unwrap();
    assert_eq!(
        branches.len(),
        2,
        "the project's own branch and the first add"
    );
    // The note is the first add's alone.
    assert_eq!(store.list_project_notes(&project_id).unwrap().len(), 1);
}
