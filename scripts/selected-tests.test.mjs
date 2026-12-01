// Checks what scripts/selected-tests.mjs selects, by running it with
// `--dry-run -- PATH...` against this repository and reading the commands it
// prints.
//
// Run with `node --test scripts/selected-tests.test.mjs`, or `just app staged
// test-selection`. Staged's Rust test job and the pre-push hook both run it.
//
// The cases name real modules, crates and files, so one fails when the code it
// names moves. They assert that a few names are selected or left out, not the
// whole selection, so adding a module or a crate doesn't break them. A module
// under `not` is one that has no reason to use the change; if it starts to,
// name another.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

const REPO = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const SCRIPT = path.join(REPO, 'scripts', 'selected-tests.mjs');

const TAURI = 'apps/staged/src-tauri';
const SRC = `${TAURI}/src`;
const STAGEDCTL = `${TAURI}/crates/stagedctl`;
// Paths that don't exist, so nothing can quote them.
const UNQUOTED = 'zz-selected-tests-unquoted';

// What each mode runs when it selects nothing out.
const EVERYTHING = {
  crates: 'cargo test --workspace',
  'staged-rust': `(cd ${TAURI}) cargo test --workspace --lib --bins --tests`,
};
const STAGEDCTL_TESTS = `(cd ${TAURI}) cargo test -p stagedctl --lib --bins --tests`;

// Each case gives the changed `paths` and one expectation:
//   everything  every test runs
//   nothing     no test runs
//   select      names that are selected: crates in `crates` mode, staged_lib
//               modules in `staged-rust` mode
//   not         names that are not
//   stagedctl   whether stagedctl's tests run (staged-rust; default false)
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
      name: 'a change outside crates/ tests no crate',
      paths: [`${SRC}/store/mod.rs`, 'apps/staged/src/App.svelte'],
      nothing: true,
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
      select: ['store', 'session_commands', 'web_server', 'lib_tests'],
      not: ['pikchr_validation'],
    },
    {
      name: "a change to lib.rs's tests selects them alone",
      paths: [`${SRC}/lib_tests.rs`],
      select: ['lib_tests'],
      not: ['store', 'web_server'],
    },
    {
      name: 'a crate change selects the modules that use the crate',
      paths: ['crates/git-diff/src/lib.rs'],
      select: ['git', 'diff_cache'],
      not: ['pikchr_validation'],
    },
    {
      name: 'a crate change also selects the modules that use a crate depending on it',
      paths: ['crates/blox-cli/src/lib.rs'],
      // blox uses blox_cli. session_runner uses acp_client, which depends on it.
      select: ['blox', 'session_runner'],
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
      paths: ['apps/staged/src/lib/features/sessions/testStubs/noteDone.cases.json'],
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
      name: 'a file outside src-tauri that nothing quotes selects nothing',
      paths: [`apps/staged/src/lib/${UNQUOTED}.ts`],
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
      // Under src-tauri, in no module, and quoted by none.
      `${TAURI}/icons/${UNQUOTED}.png`,
      `${SRC}/${UNQUOTED}.txt`,
    ].map((file) => ({
      name: `${file} runs every test`,
      paths: [file],
      everything: true,
    })),
    {
      name: 'a change that runs every test wins over a module change',
      paths: [`${SRC}/store/mod.rs`, `${TAURI}/icons/${UNQUOTED}.png`],
      everything: true,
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
    const selected = plan(mode, null, { PRE_PUSH_ALL_TESTS: '1' });
    check(mode, selected, { everything: true });
  });
}

test('a mode other than crates or staged-rust is a usage error', () => {
  const result = spawnSync(process.execPath, [SCRIPT, 'frontend', '--dry-run'], {
    cwd: REPO,
    encoding: 'utf8',
  });
  assert.equal(result.status, 2);
  assert.match(result.stderr, /^usage: /);
});

// Runs the script and returns the commands it would run: each as printed, and
// the names they select.
function plan(mode, paths, env = {}) {
  const args = [SCRIPT, mode, '--dry-run', ...(paths ? ['--', ...paths] : [])];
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
  const { everything, nothing, select = [], not = [], stagedctl = false } = expected;
  const printed = `\nThe script printed:\n${output}`;
  if (everything) {
    assert.deepEqual(commands, [EVERYTHING[mode]], `every test should run.${printed}`);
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
