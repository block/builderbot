#!/usr/bin/env node
// Runs the Rust tests a branch's changes can reach, for the pre-push hook
// (lefthook.yml and the `ci-local` recipe in apps/staged/justfile). CI, `just
// ci` and `just check` still run every test.
//
// Usage: node scripts/selected-tests.mjs crates|staged-rust [--dry-run]
//            [--outside-reads] [--unresolved-reads] [--root DIR] [-- PATH...]
//
//   crates       `cargo test` for the workspace crates the branch changes, the
//                crates that read a changed file, and the crates that depend
//                on either.
//   staged-rust  `cargo test` for the Staged app (apps/staged/src-tauri),
//                filtered to the top-level modules of `staged_lib` that the
//                branch changes, the modules that name them (`crate::module`
//                or a changed crate), and the modules that read a changed
//                file. lib.rs's tests (`lib_tests`) run with any of them.
//                stagedctl's tests run when stagedctl changes or reads a
//                changed file.
//
//   --dry-run        print the selection and the commands without running them
//   --outside-reads  print the files and directories that each crate, or
//                    module of the app, reads outside its own crate, as
//                    `NAME<tab>PATH` lines, and run nothing. A directory ends
//                    in a slash. The script's tests check that the path lists
//                    which decide whether the hook and CI run at all cover
//                    them.
//   --unresolved-reads
//                    print the places where a crate, or module of the app,
//                    builds a path the script can't follow (see below), as
//                    `NAME<tab>FILE:LINE` lines, and run nothing. The script's
//                    tests hold them to a known list.
//   --root DIR       treat DIR as the repository, for the script's tests
//   -- PATH...       select for these paths instead of the branch's changes.
//                    Everything after `--` is a path, so the options go before
//                    it. Each is relative to the repository's root, as git
//                    prints it: no leading `-`, `/`, `./` or `../`.
//
// A crate or module "reads" a file when its Rust source names it in a way the
// script can resolve: a string with `../` in it, taken from the source file's
// directory (`include_str!`, `include_bytes!`, `#[path = "…"]`) or the crate's,
// or a string joined to `CARGO_MANIFEST_DIR`. A name that resolves to a
// directory, such as `CARGO_MANIFEST_DIR/src`, reads every file under it:
// that selects the reader, but does not count as placing the file (see
// below). A module of the app also reads a file when it quotes the file's name
// as the end of a string, whatever directory that is in, which covers paths
// put together at run time.
//
// What the script can't follow is a path built in more than one expression: a
// `CARGO_MANIFEST_DIR` that is not joined to a string literal on the spot
// (kept in a variable, or followed by `.parent()`), and a `read_dir("src")`
// that counts on the directory cargo runs the tests in. Such a read selects
// nothing, so `--unresolved-reads` lists them and the script's tests fail on a
// new one.
//
// "Changes" are the same as in scripts/unchanged: the working tree, including
// uncommitted and untracked files, against the point where HEAD forked from
// origin's default branch.
//
// The selection is a heuristic. It follows direct references only, so a test
// that reaches a change through a module that doesn't itself name it is left to
// CI. It falls back to every test when it can't place a change: no
// merge-base, a manifest, lockfile, build script, toolchain or hook change,
// lib.rs or main.rs, or a file under src-tauri that nothing names. Set
// PRE_PUSH_ALL_TESTS=1 to run every test.
//
// staged-rust picks tests by name, so every test of the app has to be named
// from a top-level module. lib.rs's own tests are in src/lib_tests.rs for that
// reason. If lib.rs or main.rs defines a test again, or the app gains
// integration tests (src-tauri/tests/) or another binary (src-tauri/src/bin/),
// every test runs until this script learns to select them.
//
// scripts/selected-tests.test.mjs checks the selection (`just app staged
// test-selection`).
import { spawnSync } from 'node:child_process';
import { existsSync, readdirSync, readFileSync, realpathSync, statSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const USAGE =
  'usage: node scripts/selected-tests.mjs crates|staged-rust [--dry-run] [--outside-reads] [--unresolved-reads] [--root DIR] [-- PATH...]';

// Changes that can affect any test, in either mode.
const ALWAYS_ALL = [
  /^Cargo\.(toml|lock)$/,
  /^rust-toolchain\.toml$/,
  /^bin\//,
  /^lefthook\.yml$/,
  /^scripts\/(unchanged|selected-tests\.mjs)$/,
];

const STAGED_DIR = 'apps/staged/src-tauri';
const STAGED_SRC = `${STAGED_DIR}/src`;
const STAGEDCTL_DIR = `${STAGED_DIR}/crates/stagedctl`;

// Changes that can affect any of Staged's tests.
const STAGED_ALL = [
  ...ALWAYS_ALL,
  /^apps\/staged\/justfile$/,
  /^\.github\/workflows\/staged-ci\.yml$/,
  // Read by the build (tauri-build and generate_context!), not by a module.
  new RegExp(
    `^${STAGED_DIR}/(Cargo\\.(toml|lock)|build\\.rs|tauri\\.conf\\.json)$|^${STAGED_DIR}/capabilities/`
  ),
  // The crate root declares every module, and any module can call what it
  // defines.
  new RegExp(`^${STAGED_SRC}/(lib|main)\\.rs$`),
];

// Changes that can affect any crate's tests.
const CRATES_ALL = [...ALWAYS_ALL, /^\.github\/workflows\/crates-ci\.yml$/];

function main(argv) {
  const args = argv.slice(2);
  const mode = args.shift();
  if (mode !== 'crates' && mode !== 'staged-rust') fail(USAGE);
  let dryRun = false;
  let outsideReads = false;
  let unresolvedReads = false;
  let root = null;
  let explicitPaths = null;
  while (args.length) {
    const arg = args.shift();
    if (arg === '--dry-run') {
      dryRun = true;
    } else if (arg === '--outside-reads') {
      outsideReads = true;
    } else if (arg === '--unresolved-reads') {
      unresolvedReads = true;
    } else if (arg === '--root' && args.length) {
      root = args.shift();
    } else if (arg === '--') {
      explicitPaths = args.splice(0);
      // An option here would be taken for a path, and `--dry-run` as one
      // starts the tests. A path in another form matches nothing by its
      // directory, and is then placed by its name alone. One that doesn't
      // exist is fine: the branch may delete it.
      const stray = explicitPaths.find(
        (p) => p.startsWith('-') || path.isAbsolute(p) || /^\.\.?(\/|$)/.test(p)
      );
      if (stray !== undefined) {
        fail(`${stray}: not a repo-relative path. Options go before \`--\`.\n${USAGE}`);
      }
    } else {
      fail(USAGE);
    }
  }

  // Resolved, because cargo reports manifest paths that way. The repository
  // is the one this script is in, not the one git reports: a hook runs with
  // GIT_DIR set, and `git rev-parse --show-toplevel` then answers with the
  // current directory, which for `just app staged …` is apps/staged.
  const top = realpathSync(
    root ?? path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
  );
  if (outsideReads || unresolvedReads) {
    const reads = unresolvedReads
      ? unresolvedIn(top, mode)
      : mode === 'crates'
        ? cratesOutsideReads(top)
        : stagedOutsideReads(top);
    for (const line of reads.map(([name, file]) => `${name}\t${file}`).sort()) console.log(line);
    return;
  }
  const changes = explicitPaths ? { paths: explicitPaths } : branchChanges(top);
  const plan = mode === 'crates' ? planCrates(top, changes) : planStagedRust(top, changes);

  console.error(`${mode}: ${plan.summary}`);
  if (plan.commands.length > 0 && !plan.all) {
    console.error(`${mode}: \`just ci\` or PRE_PUSH_ALL_TESTS=1 runs every test.`);
  }
  for (const command of plan.commands) {
    console.error(
      `${mode}: ${command.cwd === top ? '' : `(cd ${path.relative(top, command.cwd)}) `}${command.argv.join(' ')}`
    );
    if (dryRun) continue;
    const result = spawnSync(command.argv[0], command.argv.slice(1), {
      cwd: command.cwd,
      stdio: 'inherit',
    });
    if (result.error) fail(`${mode}: ${result.error.message}`);
    if (result.status !== 0) process.exit(result.status ?? 1);
  }
}

// The branch's changed paths, or `{ reason }` when they can't be listed.
function branchChanges(top) {
  if (process.env.PRE_PUSH_ALL_TESTS && process.env.PRE_PUSH_ALL_TESTS !== '0') {
    return { reason: 'PRE_PUSH_ALL_TESTS is set' };
  }
  const symbolic = spawnSync(
    'git',
    ['symbolic-ref', '--quiet', '--short', 'refs/remotes/origin/HEAD'],
    {
      cwd: top,
      encoding: 'utf8',
    }
  );
  const defaultRef = symbolic.status === 0 ? symbolic.stdout.trim() : 'origin/main';
  const mergeBase = spawnSync('git', ['merge-base', 'HEAD', defaultRef], {
    cwd: top,
    encoding: 'utf8',
  });
  if (mergeBase.status !== 0) return { reason: `no merge-base with ${defaultRef}` };
  const base = mergeBase.stdout.trim();
  // -z keeps paths unquoted, whatever characters they hold.
  const diffed = run('git', ['diff', '--name-only', '-z', '--no-renames', base, '--'], top);
  const untracked = run('git', ['ls-files', '-z', '--others', '--exclude-standard'], top);
  return { paths: `${diffed}${untracked}`.split('\0').filter(Boolean) };
}

function planCrates(top, changes) {
  const all = {
    all: true,
    commands: [{ cwd: top, argv: ['cargo', 'test', '--workspace'] }],
  };
  if (changes.reason) return { ...all, summary: `${changes.reason}; testing every crate.` };
  const trigger = changes.paths.find((p) => CRATES_ALL.some((re) => re.test(p)));
  if (trigger) return { ...all, summary: `${trigger} changed; testing every crate.` };

  const crates = workspaceCrates(top).map((crate) => ({
    ...crate,
    unit: readUnit(top, crate.dir, [crate.dir]),
  }));
  const changed = new Set();
  // Crates whose source reads a changed file outside them: real_bridge.rs in
  // acp-client compiles a file of the Staged app by `#[path]`.
  const reading = new Set();
  for (const p of changes.paths) {
    const owner = crates.find((c) => p.startsWith(`${c.dir}/`));
    if (owner) {
      changed.add(owner.name);
    } else if (p.startsWith('crates/')) {
      return { ...all, summary: `${p} is in no crate; testing every crate.` };
    }
    for (const crate of crates) {
      if (names(crate.unit, p) || walks(crate.unit, p)) reading.add(crate.name);
    }
  }
  // A crate names its own files, too.
  for (const name of changed) reading.delete(name);
  if (changed.size + reading.size === 0) {
    return {
      all: false,
      commands: [],
      summary: 'no crate changed or reads a changed file; no crate tests to run.',
    };
  }
  const selected = withDependents(crates, [...changed, ...reading]);
  const dependents = [...selected].filter((name) => !changed.has(name) && !reading.has(name));
  // `-p` enables only the dependency features the selected crates ask for, so
  // the first run of a selection compiles some dependencies again, beside the
  // copies `cargo test --workspace` built. Measured with `--no-run -v` after a
  // full build (181 s) in an empty target directory: 19 packages in 4 s for
  // pm, 37 in 31 s for acp-client and builderbot-actions, 65 in 10 s for
  // summarize, the selected crates included. Each selection is cached after
  // that, and a full build afterwards compiled nothing. `--workspace
  // --exclude` is no way around it: it compiled the same packages as `-p`.
  return {
    all: false,
    commands: [
      {
        cwd: top,
        argv: ['cargo', 'test', ...[...selected].sort().flatMap((name) => ['-p', name])],
      },
    ],
    summary:
      `testing ${selected.size} of ${crates.length} crates.` +
      (changed.size ? ` Changed: ${list(changed)}.` : '') +
      (reading.size ? ` Reading a changed file: ${list(reading)}.` : '') +
      (dependents.length ? ` Depending on them: ${list(dependents)}.` : ''),
  };
}

function planStagedRust(top, changes) {
  const cwd = path.join(top, STAGED_DIR);
  const testArgs = ['cargo', 'test', '--workspace', '--lib', '--bins', '--tests'];
  const all = { all: true, commands: [{ cwd, argv: testArgs }] };
  if (changes.reason) return { ...all, summary: `${changes.reason}; running every test.` };
  const trigger = changes.paths.find((p) => STAGED_ALL.some((re) => re.test(p)));
  if (trigger) return { ...all, summary: `${trigger} changed; running every test.` };
  const unnamed = testsOutsideModules(top);
  if (unnamed) return { ...all, summary: `${unnamed}; running every test.` };

  const modules = stagedModules(top);
  const stagedctl = stagedctlUnit(top);
  const crates = workspaceCrates(top);
  // Why each module is selected, for the summary.
  const changedModules = new Set();
  const changedCrates = new Set();
  const reading = new Set();
  let stagedctlChanged = false;
  let stagedctlReads = false;

  for (const p of changes.paths) {
    // Whether something names this very file. A file that is only under a
    // directory some test walks is not placed by that: the walk may well skip
    // it, and whatever else reads it is unknown.
    let named = false;
    for (const [name, unit] of modules) {
      // By name, which covers every path `names` would find and the ones put
      // together at run time. A file of a crate or of stagedctl by its path
      // only: the modules' test data is full of "src/main.rs" and "lib.rs".
      const byPath = p.startsWith('crates/') || p.startsWith(`${STAGEDCTL_DIR}/`);
      const namesIt = byPath ? names(unit, p) : quotes(unit.source, p);
      if (namesIt || walks(unit, p)) reading.add(name);
      named ||= namesIt;
    }
    if (p.startsWith(`${STAGEDCTL_DIR}/`)) {
      stagedctlChanged = true;
      continue;
    }
    // stagedctl's tests embed the app's sources, its guide and a frontend
    // file, to pin the CLI to what the app serves.
    if (names(stagedctl, p)) {
      stagedctlReads = true;
      named = true;
    } else if (walks(stagedctl, p)) {
      stagedctlReads = true;
    }
    if (p.startsWith(`${STAGED_SRC}/`)) {
      const name = p
        .slice(STAGED_SRC.length + 1)
        .split('/')[0]
        .replace(/\.rs$/, '');
      if (modules.has(name)) {
        changedModules.add(name);
      } else if (!named) {
        // A new top-level module also changes lib.rs, so this is a file
        // directly in src/ that nothing names.
        return { ...all, summary: `${p} is in no module; running every test.` };
      }
      continue;
    }
    if (p.startsWith('crates/')) {
      const crate = crates.find((c) => p.startsWith(`${c.dir}/`));
      if (crate) changedCrates.add(crate.name);
      continue;
    }
    if (!named && p.startsWith(`${STAGED_DIR}/`)) {
      // Resources, icons, capabilities, tauri.conf.json and the like reach
      // the build in ways no source shows.
      return { ...all, summary: `${p} changed; running every test.` };
    }
    // Anything else outside src-tauri that nothing names, such as the
    // frontend, can't reach a Rust test.
  }

  const users = new Set();
  for (const [name, { source }] of modules) {
    if (changedModules.has(name)) continue;
    if ([...changedModules].some((m) => namesModule(source, m))) users.add(name);
  }
  const reachedCrates = withDependents(crates, changedCrates);
  const crateUsers = new Set();
  for (const crate of reachedCrates) {
    const ident = new RegExp(`\\b${crate.replaceAll('-', '_')}::`);
    for (const [name, { source }] of modules) {
      if (!changedModules.has(name) && !users.has(name) && ident.test(source)) crateUsers.add(name);
    }
  }
  for (const name of [...reading]) {
    if (changedModules.has(name) || users.has(name) || crateUsers.has(name)) reading.delete(name);
  }

  const selected = new Set([...changedModules, ...users, ...crateUsers, ...reading]);
  // lib.rs's tests reach other modules through lib.rs's own functions, which
  // the references above don't follow, so they run with any selection.
  const withLibTests = selected.size > 0 && !selected.has(LIB_TESTS) && modules.has(LIB_TESTS);
  if (withLibTests) selected.add(LIB_TESTS);
  const commands = [];
  if (selected.size > 0) {
    // --workspace, like `just test`, so the build unifies features the same
    // way and reuses its artifacts. The filters also apply to stagedctl's
    // tests, which rarely match.
    commands.push({
      cwd,
      argv: [...testArgs, '--', ...[...selected].sort().map((name) => `${name}::`)],
    });
  }
  if (stagedctlChanged || stagedctlReads) {
    // The filters above are staged_lib's module names, so stagedctl's tests
    // get a command of their own. Like `-p` in planCrates, it compiles some
    // dependencies again with only the features stagedctl asks for: 50
    // packages in 25 s, stagedctl included, after a full build (352 s) in an
    // empty target directory, and nothing on later runs. `--workspace
    // --exclude Staged` compiled the same 50.
    commands.push({
      cwd,
      argv: ['cargo', 'test', '-p', 'stagedctl', '--lib', '--bins', '--tests'],
    });
  }

  const reasons = [];
  if (changedModules.size) reasons.push(`Changed: ${list(changedModules)}.`);
  if (users.size) reasons.push(`Naming them: ${list(users)}.`);
  if (crateUsers.size) reasons.push(`Using ${list(reachedCrates)}: ${list(crateUsers)}.`);
  if (reading.size) reasons.push(`Reading a changed file: ${list(reading)}.`);
  if (withLibTests) reasons.push(`With any of them: ${LIB_TESTS}.`);
  let summary =
    selected.size > 0
      ? `testing ${selected.size} of ${modules.size} modules. ${reasons.join(' ')}`
      : 'no module is reached; no staged_lib tests to run.';
  if (stagedctlChanged) summary += ' stagedctl changed; testing it.';
  else if (stagedctlReads) summary += ' stagedctl reads a changed file; testing it.';
  return { all: false, commands, summary };
}

// lib.rs's tests, as a module of their own.
const LIB_TESTS = 'lib_tests';

// An attribute whose name has "test" in it: #[test], #[tokio::test],
// #[rstest], #[test_case(…)]. `#[cfg(test)]` is not one.
const TEST_ATTRIBUTE = /#\[\s*(\w+::)*\w*test\w*\b/;
// `#[cfg(test)] mod tests {`, with any condition that mentions `test` and any
// attributes before `mod`. `#[cfg(test)] mod name;` is not one: that module
// has a file, and a name, of its own.
const INLINE_TEST_MODULE =
  /#\[cfg\([^\]]*\btest\b[^\]]*\]\s*(#\[[^\]]*\]\s*)*(pub(\([^)]*\))?\s+)?mod\s+\w+\s*\{/;
// `#[path = "…"]`, or `#[cfg_attr(test, path = "…")]`.
const PATH_ATTRIBUTE = /#\[[^\]]*\bpath\s*=/;

// Why the module filters can't reach every test of the app, or null when they
// can. A test defined in lib.rs or main.rs is named from the crate root
// (`tests::…`), and an integration test or a test of another binary from its
// own file, so no `<module>::` filter matches any of them. A module that
// lib.rs or main.rs places by `#[path]` is named as declared, while the
// script takes a module's name from where its file is.
function testsOutsideModules(top) {
  for (const file of ['lib.rs', 'main.rs']) {
    let source;
    try {
      source = readFileSync(path.join(top, STAGED_SRC, file), 'utf8');
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
      continue;
    }
    // Without line comments, so prose about `#[test]` doesn't count.
    source = source.replace(/\/\/.*$/gm, '');
    if (TEST_ATTRIBUTE.test(source) || INLINE_TEST_MODULE.test(source)) {
      return (
        `${STAGED_SRC}/${file} defines tests, which no module filter selects ` +
        `(move them to ${STAGED_SRC}/lib_tests.rs)`
      );
    }
    if (PATH_ATTRIBUTE.test(source)) {
      return `${STAGED_SRC}/${file} places a module by #[path], so its file does not tell its tests' names`;
    }
  }
  if (existsSync(path.join(top, STAGED_DIR, 'tests'))) {
    return `${STAGED_DIR}/tests holds integration tests, which no module filter selects`;
  }
  // Cargo builds each file here as a binary, with tests named from its root.
  if (existsSync(path.join(top, STAGED_SRC, 'bin'))) {
    return `${STAGED_SRC}/bin holds binaries, whose tests no module filter selects`;
  }
  return null;
}

// Top-level modules of staged_lib, each as a unit (see readUnit). lib.rs and
// main.rs are left out: a change to them runs every test. Their tests are a
// module like any other, lib_tests.
function stagedModules(top) {
  const roots = new Map();
  for (const entry of readdirSync(path.join(top, STAGED_SRC), { withFileTypes: true })) {
    let name;
    if (entry.isDirectory()) {
      name = entry.name;
    } else if (entry.name.endsWith('.rs') && entry.name !== 'lib.rs' && entry.name !== 'main.rs') {
      name = entry.name.slice(0, -3);
    } else {
      continue;
    }
    roots.set(name, [...(roots.get(name) ?? []), `${STAGED_SRC}/${entry.name}`]);
  }
  return new Map([...roots].map(([name, files]) => [name, readUnit(top, STAGED_DIR, files)]));
}

function stagedctlUnit(top) {
  return readUnit(top, STAGEDCTL_DIR, [`${STAGEDCTL_DIR}/src`, `${STAGEDCTL_DIR}/tests`]);
}

// The Rust sources under `roots` (repo-relative files or directories) of the
// crate in `crateDir`, as one unit:
//   source  their text
//   files   the repo-relative paths they read (see the top of this file).
//           Most are files, and some don't exist: nothing checks, so that a
//           deleted file still counts as read.
//   dirs    the directories among those paths, each with a trailing slash
//   unresolved  `FILE:LINE` for each path they build that the script can't
//           follow (see unresolvedReads)
function readUnit(top, crateDir, roots) {
  const crate = path.join(top, crateDir);
  const repoRelative = (target) => path.relative(top, target).split(path.sep).join('/');
  const texts = [];
  const files = new Set();
  const dirs = new Set();
  const unresolved = [];
  for (const { file, text } of roots.flatMap((root) => rustSources(path.join(top, root)))) {
    texts.push(text);
    for (const target of pathsReadBy(file, text, crate)) {
      const relative = repoRelative(target);
      if (relative.startsWith('..')) continue; // outside the repository
      if (isDirectory(target)) dirs.add(relative === '' ? '' : `${relative}/`);
      else files.add(relative);
    }
    for (const { index, cwdDir } of unresolvedReads(text)) {
      // A directory of the unit's own is no gap: a change in it selects the
      // unit already.
      const dir = cwdDir === undefined ? null : `${repoRelative(path.resolve(crate, cwdDir))}/`;
      if (dir && roots.some((root) => dir.startsWith(`${root}/`))) continue;
      unresolved.push(`${repoRelative(file)}:${text.slice(0, index).split('\n').length}`);
    }
  }
  return { source: texts.join('\n'), files, dirs: [...dirs], unresolved };
}

// A string with `../` in it and no spaces: a relative path. Matched one string
// at a time, so a `'"'` earlier in the file can't pair the quotes up wrongly.
const RELATIVE_PATH = /"([^"\s]*\.\.\/[^"\s]*)"/g;
// A string joined to the crate's directory: `Path::new(env!(…)).join("src")`,
// `concat!(env!(…), "/resources/x")` or `"$CARGO_MANIFEST_DIR/src/x"`.
const MANIFEST_PATH =
  /env!\(\s*"CARGO_MANIFEST_DIR"\s*\)[\s),&]*(?:\.join\(\s*)?"([^"\s]*)"|"\$CARGO_MANIFEST_DIR([^"\s]*)"/g;

// The absolute paths that the Rust source `text` of `file` names, in the crate
// at `crate`.
function pathsReadBy(file, text, crate) {
  const targets = [];
  for (const [, literal] of text.matchAll(RELATIVE_PATH)) {
    // `"../"` alone names no file. It is test data, and as a directory it
    // would read everything under it.
    if (!/[^./]/.test(literal)) continue;
    // include_str!, include_bytes! and #[path] start from the file's
    // directory, and a path handed to std::fs from the crate's, where cargo
    // runs the tests. `./` because the string may start with a slash, as the
    // tail of a concat! does.
    for (const base of [path.dirname(file), crate]) {
      targets.push(path.resolve(base, `./${literal}`));
    }
  }
  for (const [, joined, embedded] of text.matchAll(MANIFEST_PATH)) {
    targets.push(path.resolve(crate, `./${joined ?? embedded}`));
  }
  return targets;
}

// A relative string handed to `read_dir`, which is taken from the directory
// cargo runs the tests in. One with `../` in it is a RELATIVE_PATH.
const CWD_READ_DIR = /\bread_dir\(\s*&?\s*"(?!\/)([^"\s]*)"/g;

// Where the Rust source `text` builds a path that pathsReadBy can't follow, as
// offsets into it: a `CARGO_MANIFEST_DIR` outside any MANIFEST_PATH, and a
// CWD_READ_DIR, given with its directory as `cwdDir`. Line comments don't
// count.
function unresolvedReads(text) {
  const inComment = (index) => text.slice(text.lastIndexOf('\n', index) + 1, index).includes('//');
  const resolved = [...text.matchAll(MANIFEST_PATH)].map((m) => [m.index, m.index + m[0].length]);
  const found = [];
  for (const { index } of text.matchAll(/CARGO_MANIFEST_DIR/g)) {
    if (!resolved.some(([start, end]) => start <= index && index < end)) found.push({ index });
  }
  for (const { index, 1: cwdDir } of text.matchAll(CWD_READ_DIR)) {
    if (!cwdDir.includes('../')) found.push({ index, cwdDir });
  }
  return found.filter(({ index }) => !inComment(index));
}

function isDirectory(file) {
  return statSync(file, { throwIfNoEntry: false })?.isDirectory() ?? false;
}

// Each Rust file under `file`, itself included, with its text.
function rustSources(file) {
  let entries;
  try {
    entries = readdirSync(file, { withFileTypes: true });
  } catch (error) {
    if (error.code === 'ENOENT') return [];
    if (error.code !== 'ENOTDIR') throw error;
    return file.endsWith('.rs') ? [{ file, text: readFileSync(file, 'utf8') }] : [];
  }
  return entries.flatMap((entry) => rustSources(path.join(file, entry.name)));
}

// Whether the unit's source names this very file.
function names(unit, file) {
  return unit.files.has(file);
}

// Whether the unit's source names a directory the file is in.
function walks(unit, file) {
  return unit.dirs.some((dir) => file.startsWith(dir));
}

// `NAME, PATH` for each path outside its crate that a workspace crate reads.
function cratesOutsideReads(top) {
  return workspaceCrates(top).flatMap((crate) =>
    outsideReads(top, readUnit(top, crate.dir, [crate.dir]), crate.dir).map((file) => [
      crate.name,
      file,
    ])
  );
}

// `NAME, PATH` for each path outside src-tauri that a module of the app or
// stagedctl reads.
function stagedOutsideReads(top) {
  return [...stagedModules(top), ['stagedctl', stagedctlUnit(top)]].flatMap(([name, unit]) =>
    outsideReads(top, unit, STAGED_DIR).map((file) => [name, file])
  );
}

// The paths a unit reads that exist and are not under `dir`. A directory keeps
// its trailing slash.
function outsideReads(top, unit, dir) {
  return [...unit.files, ...unit.dirs]
    .filter((file) => !file.startsWith(`${dir}/`) && existsSync(path.join(top, file)))
    .sort();
}

// `NAME, FILE:LINE` for each path that a crate, or a module of the app or
// stagedctl, builds in a way the script can't follow.
function unresolvedIn(top, mode) {
  const units =
    mode === 'crates'
      ? workspaceCrates(top).map((crate) => [crate.name, readUnit(top, crate.dir, [crate.dir])])
      : [...stagedModules(top), ['stagedctl', stagedctlUnit(top)]];
  return units.flatMap(([name, unit]) => unit.unresolved.map((where) => [name, where]));
}

// Whether `source` refers to top-level module `name`: `crate::name` or an item
// in a `use crate::{…}` group, nested groups included.
function namesModule(source, name) {
  if (new RegExp(`\\bcrate::${name}\\b`).test(source)) return true;
  const word = new RegExp(`\\b${name}\\b`);
  for (
    let start = source.indexOf('crate::{');
    start !== -1;
    start = source.indexOf('crate::{', start + 1)
  ) {
    let depth = 0;
    let end = start + 'crate::'.length;
    for (; end < source.length; end++) {
      if (source[end] === '{') depth++;
      else if (source[end] === '}' && --depth === 0) break;
    }
    if (word.test(source.slice(start + 'crate::{'.length, end))) return true;
  }
  return false;
}

// Whether `source` quotes the file's name as the end of a string literal, as
// `"resources/pikchr/grammar.md"` does for a path that is joined to a
// directory at run time.
function quotes(source, file) {
  return new RegExp(`["/]${escapeRegExp(path.posix.basename(file))}"`).test(source);
}

// The root workspace's crates: { name, dir (repo-relative), deps (names) }.
function workspaceCrates(top) {
  const metadata = JSON.parse(
    run('cargo', ['metadata', '--no-deps', '--format-version', '1'], top)
  );
  const byDir = new Map(
    metadata.packages.map((pkg) => [path.dirname(pkg.manifest_path), pkg.name])
  );
  return metadata.packages.map((pkg) => ({
    name: pkg.name,
    dir: path.relative(top, path.dirname(pkg.manifest_path)),
    deps: pkg.dependencies
      .filter((dep) => dep.path && byDir.has(dep.path))
      .map((dep) => byDir.get(dep.path)),
  }));
}

// The named crates and every workspace crate that depends on them, directly or
// not.
function withDependents(crates, roots) {
  const selected = new Set(roots);
  let grew = true;
  while (grew) {
    grew = false;
    for (const crate of crates) {
      if (!selected.has(crate.name) && crate.deps.some((dep) => selected.has(dep))) {
        selected.add(crate.name);
        grew = true;
      }
    }
  }
  return selected;
}

function list(names) {
  return [...names].sort().join(', ');
}

function escapeRegExp(text) {
  return text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

function run(command, args, cwd) {
  const result = spawnSync(command, args, { cwd, encoding: 'utf8', maxBuffer: 1 << 28 });
  if (result.error) fail(`${command}: ${result.error.message}`);
  if (result.status !== 0) fail(`${command} ${args.join(' ')} failed:\n${result.stderr}`);
  return result.stdout;
}

function fail(message) {
  console.error(message);
  process.exit(2);
}

main(process.argv);
