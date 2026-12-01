// Checks what scripts/selected-tests.mjs selects, by running it with
// `--dry-run -- PATH...` and reading the commands it prints.
//
// Run with `node --test scripts/selected-tests.test.mjs`, or `just app staged
// test-selection`. Staged's Rust test job and the pre-push hook both run it.
//
// There are three sets of tests:
//
// - Cases against this repository. They name real modules, crates and files,
//   so one fails when the code it names moves. They assert that a few names
//   are selected or left out, not the whole selection, so adding a module or
//   a crate doesn't break them. A module under `not` is one that has no reason
//   to use the change; if it starts to, name another.
// - Cases against a small tree written to a temporary directory (FIXTURE),
//   which the script takes as the repository through `--root`. It holds one
//   of each shape the script looks for, including the ones this repository
//   must not have, such as a test in lib.rs. These assert whole selections.
// - Checks that the path lists which decide whether the hook and CI run at
//   all name every file a Rust source reads from outside its crate, and that
//   no Rust source builds a path the script can't follow.
//
// SELECTED_TESTS_SCRIPT runs the tests against another copy of the script,
// to check that they fail when a rule in it is broken.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { after, test } from 'node:test';
import { fileURLToPath } from 'node:url';

const REPO = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const SCRIPT =
  process.env.SELECTED_TESTS_SCRIPT ?? path.join(REPO, 'scripts', 'selected-tests.mjs');

const TAURI = 'apps/staged/src-tauri';
const SRC = `${TAURI}/src`;
const STAGEDCTL = `${TAURI}/crates/stagedctl`;
const FRONTEND = 'apps/staged/src/lib';
// Paths that don't exist, so nothing can quote them.
const UNQUOTED = 'zz-selected-tests-unquoted';

// What each mode runs when it selects nothing out.
const EVERYTHING = {
  crates: 'cargo test --workspace',
  'staged-rust': `(cd ${TAURI}) cargo test --workspace --lib --bins --tests`,
};
const STAGEDCTL_TESTS = `(cd ${TAURI}) cargo test -p stagedctl --lib --bins --tests`;

// Each case gives the changed `paths` and one expectation:
//   everything  every test runs; `because` is a pattern for the reason printed
//   nothing     no test runs
//   select      names that are selected: crates in `crates` mode, staged_lib
//               modules in `staged-rust` mode
//   not         names that are not
//   exactly     the whole selection
//   stagedctl   whether stagedctl's tests run (staged-rust; default false)
// `files`, in a fixture case, are written over the fixture tree first.
const CASES = {
  crates: [
    {
      name: 'a crate change tests the crate and the crates that depend on it',
      paths: ['crates/blox-cli/src/lib.rs'],
      select: ['blox-cli', 'acp-client', 'builderbot-actions'],
      not: ['pm', 'git-diff', 'summarize'],
    },
    {
      name: 'a crate nothing depends on is tested alone',
      paths: ['crates/pm/src/main.rs'],
      select: ['pm'],
      not: ['acp-client', 'blox-cli', 'git-diff'],
    },
    {
      name: 'changes in two crates test both',
      paths: ['crates/pm/src/main.rs', 'crates/git-diff/src/lib.rs'],
      select: ['pm', 'git-diff'],
      not: ['acp-client'],
    },
    {
      name: 'a change outside crates/ that no crate reads tests no crate',
      paths: [`${SRC}/store/mod.rs`, 'apps/staged/src/App.svelte'],
      nothing: true,
    },
    {
      name: 'a file of the app that a crate compiles by #[path] tests the crate and its dependents',
      // acp-client's real_bridge tests compile the app's "Done" rules.
      paths: [`${SRC}/note_done/rules.rs`],
      select: ['acp-client', 'builderbot-actions'],
      not: ['pm', 'blox-cli', 'git-diff'],
    },
    {
      name: 'a file of the app that a crate reads at run time tests the crate',
      // The same tests start the app's MCP script from CARGO_MANIFEST_DIR.
      paths: [`${TAURI}/resources/remote/staged-mcp.cjs`],
      select: ['acp-client'],
      not: ['pm', 'blox-cli', 'git-diff'],
    },
    ...[
      'Cargo.toml',
      'Cargo.lock',
      'rust-toolchain.toml',
      'bin/cargo',
      'lefthook.yml',
      'scripts/unchanged',
      'scripts/selected-tests.mjs',
      '.github/workflows/crates-ci.yml',
      // Under crates/, but in no crate.
      `crates/${UNQUOTED}.md`,
    ].map((file) => ({
      name: `${file} tests every crate`,
      paths: [file],
      everything: true,
    })),
    {
      name: 'a change that tests every crate wins over a crate change',
      paths: ['crates/pm/src/main.rs', 'Cargo.lock'],
      everything: true,
    },
  ],

  'staged-rust': [
    {
      name: "a module change selects it, the modules that name it and lib.rs's tests",
      paths: [`${SRC}/store/mod.rs`],
      // branch_teardown names store only in a `use crate::{…}` group.
      select: ['store', 'session_commands', 'web_server', 'branch_teardown', 'lib_tests'],
      not: ['pikchr_validation'],
    },
    {
      name: "lib.rs's tests run with a module they don't name",
      // They reach `paths` only through lib.rs's own functions.
      paths: [`${SRC}/paths.rs`],
      select: ['paths', 'git', 'lib_tests'],
      not: ['pikchr_validation'],
    },
    {
      name: 'any change under src selects the modules whose tests scan every source file',
      // blox::tracked_exec_guard_tests and web_server::blocking_guard_tests
      // walk CARGO_MANIFEST_DIR/src. Neither module names terminal_output.
      paths: [`${SRC}/terminal_output.rs`],
      select: ['terminal_output', 'session_runner', 'blox', 'web_server', 'lib_tests'],
      not: ['store', 'pikchr_validation'],
    },
    {
      name: "a change to lib.rs's tests selects them and those scans",
      paths: [`${SRC}/lib_tests.rs`],
      select: ['lib_tests', 'blox', 'web_server'],
      not: ['store', 'pikchr_validation'],
    },
    {
      name: 'a crate change selects the modules that use the crate',
      paths: ['crates/git-diff/src/lib.rs'],
      select: ['git', 'diff_cache', 'lib_tests'],
      not: ['pikchr_validation'],
    },
    {
      name: 'a crate change also selects the modules that use a crate depending on it',
      // blox uses blox_cli. pikchr_subsession uses only acp_client, which
      // depends on it.
      paths: ['crates/blox-cli/src/lib.rs'],
      select: ['blox', 'pikchr_subsession'],
      not: ['pikchr_validation'],
    },
    {
      name: 'a crate the app does not use selects nothing',
      paths: ['crates/pm/src/main.rs'],
      nothing: true,
    },
    {
      name: 'a file outside src-tauri selects the module that quotes it',
      // note_done's tests include_str! this case table.
      paths: [`${FRONTEND}/features/sessions/testStubs/noteDone.cases.json`],
      select: ['note_done'],
      not: ['store', 'pikchr_validation'],
    },
    {
      name: 'a module file selects the modules that quote it, too',
      // workspace_setup's wiring tests include_str! branches.rs.
      paths: [`${SRC}/branches.rs`],
      select: ['branches', 'workspace_setup'],
      not: ['pikchr_validation'],
    },
    {
      name: 'a module file selects a module that quotes it without naming its module',
      // workspace_setup's wiring tests include_str! prs/context.rs, and
      // nothing in workspace_setup names `crate::prs`.
      paths: [`${SRC}/prs/context.rs`],
      select: ['prs', 'workspace_setup'],
      not: ['pikchr_validation'],
    },
    {
      name: 'a resource selects the module that quotes its name without naming a module',
      // remote_staged_mcp embeds the script and its tests run it.
      paths: [`${TAURI}/resources/remote/staged-mcp.cjs`],
      select: ['remote_staged_mcp', 'lib_tests'],
      not: ['store', 'blox', 'web_server'],
    },
    {
      name: 'a file outside src-tauri that nothing quotes selects nothing',
      paths: [`${FRONTEND}/${UNQUOTED}.ts`],
      nothing: true,
    },
    {
      name: "a stagedctl change runs stagedctl's tests",
      paths: [`${STAGEDCTL}/src/${UNQUOTED}.rs`],
      stagedctl: true,
      not: ['store', 'pikchr_validation'],
    },
    {
      name: 'a stagedctl change and a module change run both sets of tests',
      paths: [`${STAGEDCTL}/src/${UNQUOTED}.rs`, `${SRC}/pikchr_validation.rs`],
      stagedctl: true,
      select: ['pikchr_validation'],
    },
    {
      name: 'a stagedctl file selects the module that quotes it',
      // control_server's grant tests include_str! the CLI's client.
      paths: [`${STAGEDCTL}/src/client.rs`],
      stagedctl: true,
      select: ['control_server'],
      not: ['store', 'pikchr_validation'],
    },
    {
      name: 'a stagedctl file selects only the module that reads it, not the ones that quote its name',
      // control_server's enrol tests include_str! the CLI's commands. blox,
      // doctor, web_server and workspace_setup quote other files of that name.
      paths: [`${STAGEDCTL}/src/commands.rs`],
      stagedctl: true,
      select: ['control_server'],
      not: ['blox', 'doctor', 'web_server', 'workspace_setup'],
    },
    ...['main.rs', 'lib.rs'].map((file) => ({
      name: `stagedctl's ${file} selects no module whose test data quotes "${file}"`,
      // "src/main.rs" and "lib.rs" are file names in the test data of git,
      // store, session_runner and others. No module reads stagedctl's.
      paths: [`${STAGEDCTL}/src/${file}`],
      stagedctl: true,
      not: ['git', 'store', 'session_runner', 'project_transfer'],
    })),
    {
      name: "a module file that stagedctl embeds runs stagedctl's tests",
      // stagedctl pins its verbs to control_server.rs's table.
      paths: [`${SRC}/control_server.rs`],
      stagedctl: true,
      select: ['control_server', 'web_server'],
      not: ['pikchr_validation'],
    },
    {
      name: 'a resource that a module and stagedctl both read runs both sets of tests',
      paths: [`${TAURI}/resources/stagedctl/guide.md`],
      stagedctl: true,
      select: ['session_commands'],
      not: ['store', 'blox', 'web_server'],
    },
    {
      name: "a frontend file that only stagedctl embeds runs stagedctl's tests alone",
      paths: [`${FRONTEND}/features/tags/tagTemplates.ts`],
      stagedctl: true,
      exactly: [],
    },
    ...[
      `${TAURI}/tauri.conf.json`,
      `${TAURI}/Cargo.toml`,
      `${TAURI}/Cargo.lock`,
      `${TAURI}/build.rs`,
      `${TAURI}/capabilities/default.json`,
      `${SRC}/lib.rs`,
      `${SRC}/main.rs`,
      'Cargo.lock',
      'rust-toolchain.toml',
      'bin/cargo',
      'lefthook.yml',
      'scripts/unchanged',
      'scripts/selected-tests.mjs',
      'apps/staged/justfile',
      '.github/workflows/staged-ci.yml',
      // Under src-tauri, in no module, and quoted by none. The one in src/ is
      // under a directory the scans walk, which does not place it.
      `${TAURI}/icons/${UNQUOTED}.png`,
      `${SRC}/${UNQUOTED}.txt`,
    ].map((file) => ({
      name: `${file} runs every test`,
      paths: [file],
      everything: true,
    })),
    {
      name: 'a file nothing quotes wins over a module change',
      paths: [`${SRC}/store/mod.rs`, `${TAURI}/icons/${UNQUOTED}.png`],
      everything: true,
    },
    {
      name: 'a change that runs every test wins over a module change before it',
      paths: [`${SRC}/store/mod.rs`, `${TAURI}/tauri.conf.json`],
      everything: true,
      because: /tauri\.conf\.json changed/,
    },
  ],
};

// A repository in miniature. The root workspace has four crates: beta depends
// on alpha, gamma reads three files of the app, and delta walks a directory of
// alpha. The app has a module for each way a module is selected, and
// stagedctl reads files from the app, its resources and the frontend.
const FIXTURE = {
  'Cargo.toml': '[workspace]\nresolver = "2"\nmembers = ["crates/*"]\n',
  // The script runs `cargo metadata` in the tree. Without this file rustup
  // picks its default toolchain there, and fails where none is set, as on a
  // machine whose only Rust is the one bin/ installs.
  'rust-toolchain.toml': readFileSync(path.join(REPO, 'rust-toolchain.toml'), 'utf8'),
  ...crate('alpha', 'pub fn alpha() {}\n'),
  'crates/alpha/fixtures/data.txt': 'data\n',
  ...crate('beta', 'pub fn beta() {\n    alpha::alpha()\n}\n', ['alpha']),
  ...crate(
    'gamma',
    `#[cfg(test)]
#[path = "../../../${SRC}/rules/shared.rs"]
mod app_rules;
`
  ),
  'crates/gamma/tests/runs.rs': `use std::path::Path;

#[test]
fn runs_the_tool() {
    let tool = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../${TAURI}/resources/tool.cjs");
    assert!(tool.is_file());
    // From the directory cargo runs the test in.
    assert!(std::fs::read_to_string("../../${TAURI}/resources/cwd.txt").is_ok());
}
`,
  ...crate(
    'delta',
    `pub fn fixtures() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../alpha/fixtures")
}
`
  ),

  // The comments must not count as tests.
  [`${SRC}/lib.rs`]: `//! The app. Its tests are in lib_tests.rs, not in a #[test] here.
pub mod api;
pub mod embeds;
pub mod guard;
pub mod plain;
pub mod rules;
pub mod runtime;
pub mod scan;
pub mod store;
pub mod uses_alpha;
pub mod uses_beta;

/// Not \`#[tokio::test]\`, and not \`#[cfg(test)] mod tests {\` either.
#[cfg(test)]
mod lib_tests;
`,
  [`${SRC}/main.rs`]: 'fn main() {}\n',
  // Names store, and no other module.
  [`${SRC}/lib_tests.rs`]: '#[test]\nfn opens() {\n    crate::store::open();\n}\n',
  [`${SRC}/store.rs`]: 'pub fn open() {}\n',
  // Names store only in a group.
  [`${SRC}/api.rs`]: 'use crate::{\n    plain::{self as p},\n    store,\n};\n',
  // "../" is test data, not a directory this module reads, and the file names
  // are test data too, not stagedctl's files or a crate's.
  [`${SRC}/plain.rs`]: `pub fn plain() {}

pub const UP: &str = "../";
pub const CHANGED: [&str; 3] = ["src/main.rs", "lib.rs", "client.rs"];
`,
  // Walks every source file, too, with the directory spelled another way.
  [`${SRC}/scan.rs`]: 'pub const SOURCES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src");\n',
  [`${SRC}/uses_alpha.rs`]: 'pub fn run() {\n    alpha::alpha()\n}\n',
  [`${SRC}/uses_beta.rs`]: 'pub fn run() {\n    beta::beta()\n}\n',
  // Its tests walk every source file.
  [`${SRC}/guard.rs`]: '#[cfg(test)]\nmod walk_tests;\n',
  [`${SRC}/guard/walk_tests.rs`]: `#[test]
fn every_source_file_passes() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    assert!(src.is_dir());
}
`,
  [`${SRC}/rules/mod.rs`]: 'pub mod shared;\n',
  [`${SRC}/rules/shared.rs`]: 'pub fn is_done() -> bool {\n    true\n}\n',
  // Embeds a resource, a file of a module it doesn't name, a stagedctl file,
  // a frontend file and a file of a crate it doesn't use.
  [`${SRC}/embeds.rs`]: `pub const EMBEDDED: &str = include_str!("../resources/embedded.md");
pub const RULES: &str = include_str!("rules/shared.rs");
pub const CLIENT: &str = include_str!("../crates/stagedctl/src/client.rs");
pub const FRONT: &str = include_str!("../../src/lib/front.ts");
pub const DATA: &str = include_str!("../../../../crates/alpha/fixtures/data.txt");
`,
  // Names a resource that it joins to a directory at run time, and embeds a
  // module's directory.
  [`${SRC}/runtime.rs`]: `pub const GRAMMAR: &str = "resources/grammar.md";
pub static RULES: include_dir::Dir = include_dir::include_dir!("$CARGO_MANIFEST_DIR/src/rules");

pub fn grammar() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(GRAMMAR)
}
`,
  [`${TAURI}/resources/embedded.md`]: 'embedded\n',
  [`${TAURI}/resources/cli-only.md`]: 'cli only\n',
  [`${TAURI}/resources/grammar.md`]: 'grammar\n',
  [`${TAURI}/resources/unread.md`]: 'unread\n',
  [`${TAURI}/resources/tool.cjs`]: '// a tool\n',
  [`${TAURI}/resources/cwd.txt`]: 'read from the working directory\n',
  // gone.ts is not in the tree: a file the branch deletes.
  [`${STAGEDCTL}/src/client.rs`]: `pub const STORE: &str = include_str!("../../../src/store.rs");
pub const EMBEDDED: &str = include_str!("../../../resources/embedded.md");
pub const CLI_ONLY: &str = include_str!("../../../resources/cli-only.md");
pub const TAGS: &str = include_str!("../../../../src/lib/tags.ts");
pub const GONE: &str = include_str!("../../../../src/lib/gone.ts");
`,
  [`${STAGEDCTL}/src/main.rs`]: 'fn main() {}\n',
  [`${STAGEDCTL}/tests/pins.rs`]: `const PLAIN: &str = include_str!("../../../src/plain.rs");

fn walked() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../src/lib/walked")
}
`,
  [`${FRONTEND}/front.ts`]: 'export const front = 1;\n',
  [`${FRONTEND}/tags.ts`]: 'export const tags = 1;\n',
  [`${FRONTEND}/walked/a.ts`]: 'export const a = 1;\n',
};

function crate(name, lib, deps = []) {
  return {
    [`crates/${name}/Cargo.toml`]:
      `[package]\nname = "${name}"\nversion = "0.0.0"\nedition = "2021"\n\n[dependencies]\n` +
      deps.map((dep) => `${dep} = { path = "../${dep}" }\n`).join(''),
    [`crates/${name}/src/lib.rs`]: lib,
  };
}

const LIB = FIXTURE[`${SRC}/lib.rs`];
// A change that selects modules, to show that a guard overrides it.
const STORE_CHANGE = [`${SRC}/store.rs`];
const DEFINES_TESTS = /(lib|main)\.rs defines tests/;

const FIXTURE_CASES = {
  crates: [
    {
      name: 'a crate change tests it and its dependents, not a crate that reads other files of it',
      paths: ['crates/alpha/src/lib.rs'],
      exactly: ['alpha', 'beta'],
    },
    {
      name: "a crate's own files are not what it reads",
      paths: ['crates/gamma/src/lib.rs', 'crates/gamma/tests/runs.rs'],
      exactly: ['gamma'],
    },
    {
      name: 'a file in a directory another crate walks tests that crate too',
      paths: ['crates/alpha/fixtures/data.txt'],
      exactly: ['alpha', 'beta', 'delta'],
    },
    {
      name: 'a file of the app compiled by #[path] tests the crate',
      paths: [`${SRC}/rules/shared.rs`],
      exactly: ['gamma'],
    },
    {
      name: 'a file of the app joined to CARGO_MANIFEST_DIR tests the crate',
      paths: [`${TAURI}/resources/tool.cjs`],
      exactly: ['gamma'],
    },
    {
      name: "a file of the app read from the crate's directory tests the crate",
      paths: [`${TAURI}/resources/cwd.txt`],
      exactly: ['gamma'],
    },
    {
      name: 'a file of the app that no crate reads tests no crate',
      paths: [`${SRC}/store.rs`, `${TAURI}/resources/embedded.md`],
      nothing: true,
    },
  ],

  'staged-rust': [
    {
      name: 'a module change selects the modules naming it, in a group too, and the walkers',
      paths: STORE_CHANGE,
      exactly: ['store', 'api', 'lib_tests', 'guard', 'scan'],
      // stagedctl's client.rs embeds store.rs.
      stagedctl: true,
    },
    {
      name: "a module's file selects the modules that embed it or its directory, and lib.rs's tests",
      // Neither embeds nor runtime names `crate::rules`, and lib_tests names
      // only store.
      paths: [`${SRC}/rules/shared.rs`],
      exactly: ['rules', 'embeds', 'runtime', 'guard', 'scan', 'lib_tests'],
    },
    {
      name: "a file that stagedctl's tests/ directory embeds runs stagedctl's tests",
      paths: [`${SRC}/plain.rs`],
      exactly: ['plain', 'api', 'guard', 'scan', 'lib_tests'],
      stagedctl: true,
    },
    {
      name: 'a crate change selects the modules using it or a crate depending on it',
      paths: ['crates/alpha/src/lib.rs'],
      exactly: ['uses_alpha', 'uses_beta', 'lib_tests'],
    },
    {
      name: 'a crate change selects only the modules using that crate',
      // Not plain, whose test data quotes "lib.rs".
      paths: ['crates/beta/src/lib.rs'],
      exactly: ['uses_beta', 'lib_tests'],
    },
    {
      name: "a crate's file selects the module that embeds it, too",
      paths: ['crates/alpha/fixtures/data.txt'],
      exactly: ['uses_alpha', 'uses_beta', 'embeds', 'lib_tests'],
    },
    {
      name: 'a resource that a module and stagedctl embed runs both sets of tests',
      paths: [`${TAURI}/resources/embedded.md`],
      exactly: ['embeds', 'lib_tests'],
      stagedctl: true,
    },
    {
      name: "a resource that only stagedctl embeds runs stagedctl's tests alone",
      paths: [`${TAURI}/resources/cli-only.md`],
      exactly: [],
      stagedctl: true,
    },
    {
      name: 'a resource that a module names for a run-time join selects the module',
      paths: [`${TAURI}/resources/grammar.md`],
      exactly: ['runtime', 'lib_tests'],
    },
    {
      name: 'a resource that nothing reads runs every test',
      paths: [`${TAURI}/resources/unread.md`],
      everything: true,
      because: /unread\.md changed/,
    },
    {
      name: 'a resource that nothing reads wins over the changes around it',
      paths: [...STORE_CHANGE, `${TAURI}/resources/unread.md`, `${TAURI}/resources/embedded.md`],
      everything: true,
    },
    {
      name: 'a file directly in src that only the walker reaches runs every test',
      paths: [`${SRC}/notes.txt`],
      everything: true,
      because: /notes\.txt is in no module/,
    },
    {
      name: 'a frontend file that a module embeds selects the module',
      paths: [`${FRONTEND}/front.ts`],
      exactly: ['embeds', 'lib_tests'],
    },
    {
      name: "a frontend file that stagedctl embeds runs stagedctl's tests alone",
      paths: [`${FRONTEND}/tags.ts`],
      exactly: [],
      stagedctl: true,
    },
    {
      name: "a frontend file in a directory that stagedctl walks runs stagedctl's tests alone",
      paths: [`${FRONTEND}/walked/a.ts`],
      exactly: [],
      stagedctl: true,
    },
    {
      name: "a deleted file that stagedctl embeds runs stagedctl's tests",
      paths: [`${FRONTEND}/gone.ts`],
      exactly: [],
      stagedctl: true,
    },
    {
      name: 'a frontend file that nothing reads selects nothing',
      paths: [`${FRONTEND}/other.ts`],
      nothing: true,
    },
    {
      name: 'a stagedctl file selects the module that embeds it, not one that quotes its name',
      paths: [`${STAGEDCTL}/src/client.rs`],
      exactly: ['embeds', 'lib_tests'],
      stagedctl: true,
    },
    {
      name: "a stagedctl file whose name is in a module's test data runs stagedctl's tests alone",
      paths: [`${STAGEDCTL}/src/main.rs`],
      exactly: [],
      stagedctl: true,
    },
    {
      name: "a stagedctl file that no module embeds runs stagedctl's tests alone",
      paths: [`${STAGEDCTL}/tests/pins.rs`],
      exactly: [],
      stagedctl: true,
    },

    // Tests that no `<module>::` filter reaches run every test.
    ...[
      ['#[test]', '#[test]\nfn works() {}\n'],
      ['#[tokio::test]', '#[tokio::test]\nasync fn works() {}\n'],
      ['#[rstest]', '#[rstest]\n#[case(1)]\nfn works(#[case] n: u32) {}\n'],
      ['#[test_case(…)]', '#[test_case(1; "one")]\nfn works(n: u32) {}\n'],
      // The rest hold no test attribute: a macro writes the tests.
      ['an inline #[cfg(test)] module', '#[cfg(test)]\nmod tests {\n    cases!();\n}\n'],
      [
        'an inline #[cfg(all(test, unix))] module',
        '#[cfg(all(test, unix))]\nmod tests {\n    cases!();\n}\n',
      ],
      [
        'an inline test module behind another attribute',
        '#[cfg(test)]\n#[allow(dead_code)]\npub(crate) mod tests {\n    cases!();\n}\n',
      ],
    ].flatMap(([what, source]) => [
      {
        name: `lib.rs with ${what} runs every test`,
        files: { [`${SRC}/lib.rs`]: `${LIB}\n${source}` },
        paths: STORE_CHANGE,
        everything: true,
        because: DEFINES_TESTS,
      },
    ]),
    {
      name: 'main.rs with #[test] runs every test',
      files: { [`${SRC}/main.rs`]: 'fn main() {}\n\n#[test]\nfn works() {}\n' },
      paths: STORE_CHANGE,
      everything: true,
      because: DEFINES_TESTS,
    },
    // A module's tests are named as lib.rs declares it, not by where its file is.
    ...[
      ['lib.rs', 'a #[path] module', '#[path = "rules/shared.rs"]\nmod moved;\n'],
      [
        'lib.rs',
        'a #[cfg_attr(test, path = …)] module',
        '#[cfg_attr(test, path = "rules/shared.rs")]\nmod moved;\n',
      ],
      ['main.rs', 'a #[path] module', '#[path = "rules/shared.rs"]\nmod moved;\n'],
    ].map(([file, what, source]) => ({
      name: `${file} with ${what} runs every test`,
      files: { [`${SRC}/${file}`]: `${FIXTURE[`${SRC}/${file}`]}\n${source}` },
      paths: STORE_CHANGE,
      everything: true,
      because: new RegExp(`${file.replace('.', '\\.')} places a module by #\\[path\\]`),
    })),
    {
      name: 'lib.rs with #[path] in a comment is selected from as usual',
      files: { [`${SRC}/lib.rs`]: `${LIB}\n// No #[path = "x.rs"] here.\n` },
      paths: STORE_CHANGE,
      exactly: ['store', 'api', 'lib_tests', 'guard', 'scan'],
      stagedctl: true,
    },
    {
      name: 'an integration test directory runs every test',
      files: { [`${TAURI}/tests/smoke.rs`]: '#[test]\nfn works() {}\n' },
      paths: STORE_CHANGE,
      everything: true,
      because: /src-tauri\/tests holds integration tests/,
    },
    {
      name: 'a src/bin directory runs every test',
      files: { [`${SRC}/bin/tool.rs`]: 'fn main() {}\n' },
      paths: STORE_CHANGE,
      everything: true,
      because: /src\/bin holds binaries/,
    },
  ],
};

for (const [mode, cases] of Object.entries(CASES)) {
  for (const { name, paths, ...expected } of cases) {
    test(`${mode}: ${name}`, () => check(mode, plan(mode, paths), expected));
  }

  // With no paths the script reads the branch's changes, which this variable
  // overrides.
  test(`${mode}: PRE_PUSH_ALL_TESTS=1 runs every test`, () => {
    const selected = plan(mode, null, { env: { PRE_PUSH_ALL_TESTS: '1' } });
    check(mode, selected, { everything: true });
  });
}

for (const [mode, cases] of Object.entries(FIXTURE_CASES)) {
  for (const { name, paths, files, ...expected } of cases) {
    test(`${mode}, fixture: ${name}`, () => {
      check(mode, plan(mode, paths, { root: fixture(files) }), expected);
    });
  }
}

test('a mode other than crates or staged-rust is a usage error', () => {
  const result = spawnSync(process.execPath, [SCRIPT, 'frontend', '--dry-run'], {
    cwd: REPO,
    encoding: 'utf8',
  });
  assert.equal(result.status, 2);
  assert.match(result.stderr, /^usage: /);
});

// What follows `--` is a path as git prints it. Anything else would be
// selected for by its name alone, or not at all. A path that doesn't exist is
// still one, as the cases with UNQUOTED show, and so is one that starts with
// a dot, like .github/workflows/staged-ci.yml. Each case here also has
// `--dry-run` before the `--`, so that a script which lets one through
// starts no tests.
for (const [what, stray] of [
  ['an option', '--dry-run'],
  ['a short option', '-n'],
  ['an absolute path', path.join(REPO, SRC, 'store/mod.rs')],
  ['a path that starts with ./', `./${SRC}/store/mod.rs`],
  ['a path that starts with ../', `../${SRC}/store/mod.rs`],
  ['the current directory', '.'],
]) {
  test(`${what} after -- is a usage error`, () => {
    const args = [SCRIPT, 'staged-rust', '--dry-run', '--', `${SRC}/store/mod.rs`, stray];
    const result = spawnSync(process.execPath, args, { cwd: REPO, encoding: 'utf8' });
    assert.equal(result.status, 2, `the script printed:\n${result.stderr}`);
    assert.ok(result.stderr.includes(`${stray}: not a repo-relative path`), result.stderr);
    assert.match(result.stderr, /^usage: /m);
    assert.doesNotMatch(result.stderr, /cargo test/);
  });
}

// The hook and CI ask a path list whether to run the Rust checks at all, before
// the script sees a change. A file that a Rust test reads from outside its
// crate has to be on those lists, or changing it alone runs nothing.

test('fixture: --outside-reads lists what each crate and module reads outside its crate', () => {
  // A directory ends in a slash.
  assert.deepEqual(outsideReads('crates', fixture()), [
    ['delta', 'crates/alpha/fixtures/'],
    ['gamma', `${TAURI}/resources/cwd.txt`],
    ['gamma', `${TAURI}/resources/tool.cjs`],
    ['gamma', `${SRC}/rules/shared.rs`],
  ]);
  // Not what is under src-tauri, and not gone.ts, which doesn't exist.
  assert.deepEqual(outsideReads('staged-rust', fixture()), [
    ['embeds', `${FRONTEND}/front.ts`],
    ['embeds', 'crates/alpha/fixtures/data.txt'],
    ['stagedctl', `${FRONTEND}/tags.ts`],
    ['stagedctl', `${FRONTEND}/walked/`],
  ]);
});

test('crates: the hook and Crates CI watch every file a crate reads outside crates/', () => {
  const read = outsideReads('crates')
    .map(([, file]) => file)
    .filter((file) => !file.startsWith('crates/'));
  assert.ok(read.includes(`${SRC}/note_done/rules.rs`), `found only: ${read.join(', ')}`);

  const workflow = readFileSync(path.join(REPO, '.github/workflows/crates-ci.yml'), 'utf8');
  const events = workflowPathLists(workflow);
  assert.equal(events.length, 2, 'crates-ci.yml has on.pull_request.paths and on.push.paths');
  const area = /\n {12}crates\)\n[\s\S]*?paths=\(\n([\s\S]*?)\n {16}\)\n/.exec(
    readFileSync(path.join(REPO, 'scripts/unchanged'), 'utf8')
  );
  assert.ok(area, 'scripts/unchanged has a `crates` area with a `paths=(…)` list');
  const patterns = [...area[1].replace(/^\s*#.*$/gm, '').matchAll(/'([^']+)'/g)];
  const hook = new RegExp(`^(${patterns.map((m) => m[1]).join('|')})`);

  for (const globs of events) {
    const missing = uncovered(read, (file) => matchesGlob(globs, file));
    assert.deepEqual(missing, [], 'crates-ci.yml: on.paths should list these');
  }
  const missing = uncovered(read, (file) => hook.test(file));
  assert.deepEqual(missing, [], 'scripts/unchanged: the crates area should list these');
});

test("staged-rust: the hook and Staged CI run the Rust checks for every file the app's Rust reads", () => {
  const read = outsideReads('staged-rust').map(([, file]) => file);
  assert.ok(
    read.includes(`${FRONTEND}/features/tags/tagTemplates.ts`),
    `found only: ${read.join(', ')}`
  );

  const workflow = readFileSync(path.join(REPO, '.github/workflows/staged-ci.yml'), 'utf8');
  const filter = /\n( +)rust:\n((?:\1 .*\n)+)/.exec(workflow);
  assert.ok(filter, 'staged-ci.yml has a `rust` paths filter');
  const globs = quotedItems(filter[2]);
  const justfile = readFileSync(path.join(REPO, 'apps/staged/justfile'), 'utf8');
  const parts = [...justfile.matchAll(/^ +rust_paths\+?='([^']*)'$/gm)].map((m) => m[1]);
  assert.ok(parts.length > 0, 'the ci-local recipe sets rust_paths');
  const hook = new RegExp(parts.join(''));

  const unfiltered = uncovered(read, (file) => matchesGlob(globs, file));
  assert.deepEqual(unfiltered, [], 'staged-ci.yml: the rust filter should list these');
  const unhooked = uncovered(read, (file) => hook.test(file));
  assert.deepEqual(unhooked, [], 'apps/staged/justfile: rust_paths should list these');
});

// No crate or module reads a directory outside its crate today, so the two
// tests above never meet one. This holds their check to the fixture's.
test('a directory read is covered by a list entry for everything under it, and by no less', () => {
  const walked = `${FRONTEND}/walked/`;
  const read = outsideReads('staged-rust', fixture()).map(([, file]) => file);
  assert.ok(read.includes(walked), `found only: ${read.join(', ')}`);
  const files = read.filter((file) => file !== walked);
  // A workflow's globs, and a hook's patterns, which match from the start of
  // the path.
  const globs = (...more) => uncovered(read, (file) => matchesGlob([...files, ...more], file));
  const patterns = (...more) =>
    uncovered(read, (file) => new RegExp(`^(${[...files, ...more].join('|')})`).test(file));

  assert.deepEqual(globs(`${walked}**`), []);
  assert.deepEqual(patterns(walked), []);
  // Not listed, listed as if a file, and listed one level deep.
  assert.deepEqual(globs(), [walked]);
  assert.deepEqual(globs(walked.slice(0, -1)), [walked]);
  assert.deepEqual(globs(`${walked}*`), [walked]);
  assert.deepEqual(patterns(), [walked]);
  assert.deepEqual(patterns(`${walked.slice(0, -1)}$`), [walked]);
  assert.deepEqual(patterns(`${walked}[^/]*$`), [walked]);
});

// A path the script can't follow selects nothing when the file it reads
// changes, and nothing else would notice.

const UNRESOLVED_HELP = `
scripts/selected-tests.mjs can't tell which path the lines above read, so a
change to that file or directory would not select these tests on pre-push.

For a new line, build the path in one expression, which the script resolves:
    Path::new(env!("CARGO_MANIFEST_DIR")).join("literal/path")
    concat!(env!("CARGO_MANIFEST_DIR"), "/literal/path")
    include_str!("../literal/path")
and not through a variable, a constant, \`.parent()\` or a \`read_dir("src")\`
that counts on the working directory. Check it with
    node scripts/selected-tests.mjs crates|staged-rust --dry-run -- PATH/OF/THE/FILE/READ

If the tests are selected for that file anyway, as a module of the app is for
a file whose name it quotes at the end of a string, add the line's module and
file to KNOWN_UNRESOLVED in scripts/selected-tests.test.mjs. If a line is gone,
take it off that list.`;

// session_commands joins CARGO_MANIFEST_DIR to two constants, for the Pikchr
// grammar and the stagedctl guide. It quotes both file names, which selects it.
const KNOWN_UNRESOLVED = {
  crates: [],
  'staged-rust': [
    ['session_commands', `${SRC}/session_commands.rs`],
    ['session_commands', `${SRC}/session_commands.rs`],
  ],
};

for (const [mode, known] of Object.entries(KNOWN_UNRESOLVED)) {
  test(`${mode}: no Rust source builds a path the script can't follow, but the known ones`, () => {
    const found = unresolvedReads(mode);
    assert.deepEqual(
      found.map(([name, where]) => [name, where.replace(/:\d+$/, '')]),
      known,
      `${found.map((pair) => pair.join('  ')).join('\n') || '(none)'}\n${UNRESOLVED_HELP}`
    );
  });
}

test("fixture: --unresolved-reads lists the paths the script can't follow", () => {
  const root = fixture({
    [`${SRC}/shapes.rs`]: `use std::path::{Path, PathBuf};

// CARGO_MANIFEST_DIR in a comment builds no path, and neither does read_dir("src").
fn followed() {
    let _ = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let _ = concat!(env!("CARGO_MANIFEST_DIR"), "/resources/grammar.md");
    let _ = std::fs::read_dir("../resources");
    let _ = std::fs::read_dir("/proc");
    let _ = std::fs::read_dir(Path::new("src"));
}

fn not_followed() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let _ = root.join("src");
    let _ = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("src/lib");
    let _ = std::fs::read_dir("src");
    let _ = std::fs::read_dir(&"resources");
}
`,
    // Each reads a directory of its own from where cargo runs its tests,
    // which is no gap, and then builds a path in two steps.
    'crates/delta/tests/own.rs': `fn own() {
    let _ = std::fs::read_dir("src");
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let _ = root.join("src");
}
`,
    [`${STAGEDCTL}/tests/own.rs`]: `fn own() {
    let _ = std::fs::read_dir("tests/fixtures");
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let _ = root.join("src");
}
`,
  });
  assert.deepEqual(unresolvedReads('staged-rust', root), [
    // .join(GRAMMAR), a constant.
    ['runtime', `${SRC}/runtime.rs:5`],
    ['shapes', `${SRC}/shapes.rs:13`],
    ['shapes', `${SRC}/shapes.rs:15`],
    ['shapes', `${SRC}/shapes.rs:19`],
    ['shapes', `${SRC}/shapes.rs:20`],
    ['stagedctl', `${STAGEDCTL}/tests/own.rs:3`],
  ]);
  assert.deepEqual(unresolvedReads('crates', root), [['delta', 'crates/delta/tests/own.rs:3']]);
});

// Runs the script and returns the commands it would run: each as printed, and
// the names they select.
function plan(mode, paths, { env = {}, root = null } = {}) {
  const args = [
    SCRIPT,
    mode,
    '--dry-run',
    ...(root ? ['--root', root] : []),
    ...(paths ? ['--', ...paths] : []),
  ];
  const result = spawnSync(process.execPath, args, {
    cwd: REPO,
    encoding: 'utf8',
    env: { ...process.env, ...env },
  });
  assert.equal(result.status, 0, `the script failed:\n${result.stderr}${result.stdout}`);
  assert.equal(result.stdout, '', 'a dry run prints only to stderr');

  const prefix = `${mode}: `;
  const commands = result.stderr
    .split('\n')
    .filter((line) => line.startsWith(prefix))
    .map((line) => line.slice(prefix.length))
    .filter((line) => /^(\(cd [^)]+\) )?cargo test( |$)/.test(line));
  const names = new Set();
  for (const command of commands) {
    const words = command.split(' ');
    const filters = words.includes('--') ? words.slice(words.indexOf('--') + 1) : [];
    if (mode === 'crates') {
      // `-p NAME` for each crate.
      words.forEach((word, i) => word === '-p' && names.add(words[i + 1]));
    } else if (command !== STAGEDCTL_TESTS) {
      // A `MODULE::` test-name filter for each module.
      for (const filter of filters) {
        assert.match(filter, /^\w+::$/, `${filter} is not a module filter, in: ${command}`);
        names.add(filter.slice(0, -2));
      }
    }
  }
  return { commands, names, output: result.stderr };
}

function check(mode, { commands, names, output }, expected) {
  const {
    everything,
    because,
    nothing,
    select = [],
    not = [],
    exactly,
    stagedctl = false,
  } = expected;
  const printed = `\nThe script printed:\n${output}`;
  if (everything) {
    assert.deepEqual(commands, [EVERYTHING[mode]], `every test should run.${printed}`);
    if (because) assert.match(output, because, 'every test should run for this reason');
    return;
  }
  if (nothing) {
    assert.deepEqual(commands, [], `no test should run.${printed}`);
    return;
  }
  assert.ok(
    !commands.includes(EVERYTHING[mode]),
    `a selection should run, not every test.${printed}`
  );
  for (const name of select) {
    assert.ok(names.has(name), `${name} should be selected.${printed}`);
  }
  for (const name of not) {
    assert.ok(!names.has(name), `${name} should not be selected.${printed}`);
  }
  if (exactly) {
    assert.deepEqual([...names].sort(), [...exactly].sort(), `the selection differs.${printed}`);
  }
  if (mode === 'staged-rust') {
    assert.equal(
      commands.includes(STAGEDCTL_TESTS),
      stagedctl,
      `stagedctl's tests should ${stagedctl ? '' : 'not '}run.${printed}`
    );
    // The app's tests are filtered in the build every test runs in, so the
    // hook reuses that build (see the script).
    for (const command of commands) {
      if (command === STAGEDCTL_TESTS) continue;
      assert.ok(
        command.startsWith(`${EVERYTHING[mode]} -- `),
        `the app's tests should run as the full command plus filters.${printed}`
      );
    }
  }
}

// The fixture tree in a new temporary directory, with `files` written over it.
// Without `files`, one tree is shared.
const fixtures = [];
let plainFixture = null;
function fixture(files = null) {
  if (!files && plainFixture) return plainFixture;
  const root = mkdtempSync(path.join(tmpdir(), 'selected-tests-'));
  fixtures.push(root);
  for (const [file, text] of Object.entries({ ...FIXTURE, ...files })) {
    mkdirSync(path.join(root, path.dirname(file)), { recursive: true });
    writeFileSync(path.join(root, file), text);
  }
  if (!files) plainFixture = root;
  return root;
}
after(() => fixtures.forEach((root) => rmSync(root, { recursive: true, force: true })));

// The `[NAME, PATH]` pairs that `--outside-reads` prints.
function outsideReads(mode, root = null) {
  return report('--outside-reads', mode, root);
}

// The `[NAME, FILE:LINE]` pairs that `--unresolved-reads` prints.
function unresolvedReads(mode, root = null) {
  return report('--unresolved-reads', mode, root);
}

function report(option, mode, root) {
  const args = [SCRIPT, mode, option, ...(root ? ['--root', root] : [])];
  const result = spawnSync(process.execPath, args, { cwd: REPO, encoding: 'utf8' });
  assert.equal(result.status, 0, `the script failed:\n${result.stderr}`);
  return result.stdout
    .split('\n')
    .filter(Boolean)
    .map((line) => line.split('\t'));
}

// The reads that a path list doesn't cover, given what tells whether the list
// matches a path. A directory is covered when the list matches files at any
// depth under it.
function uncovered(reads, matches) {
  return reads.filter((read) => !matches(read.endsWith('/') ? `${read}a/b` : read));
}

// Each `paths:` list of a workflow's triggers, as its globs.
function workflowPathLists(workflow) {
  return [...workflow.matchAll(/\n( +)paths:\n((?:\1 .*\n)+)/g)].map((m) => quotedItems(m[2]));
}

// The `- "…"` items of a YAML list, comments left out.
function quotedItems(yaml) {
  return [...yaml.matchAll(/^\s*- "([^"]+)"\s*$/gm)].map((m) => m[1]);
}

// Whether a path-filter glob matches the file: `**` crosses directories and
// `*` does not.
function matchesGlob(globs, file) {
  return globs.some((glob) =>
    new RegExp(
      `^${glob
        .split('**')
        .map((part) =>
          part
            .split('*')
            .map((text) => text.replace(/[.+?^${}()|[\]\\]/g, '\\$&'))
            .join('[^/]*')
        )
        .join('.*')}$`
    ).test(file)
  );
}
