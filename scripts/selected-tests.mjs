#!/usr/bin/env node
// Runs the Rust tests a branch's changes can reach, for the pre-push hook
// (lefthook.yml and the `ci-local` recipe in apps/staged/justfile). CI, `just
// ci` and `just check` still run every test.
//
// Usage: node scripts/selected-tests.mjs crates|staged-rust [--dry-run] [-- PATH...]
//
//   crates       `cargo test` for the workspace crates the branch changes, and
//                the crates that depend on them.
//   staged-rust  `cargo test` for the Staged app (apps/staged/src-tauri),
//                filtered to the top-level modules of `staged_lib` that the
//                branch changes, the modules that name them (`crate::module`
//                or a changed crate), and the modules whose source quotes a
//                changed file's name (`include_str!`, `include_bytes!`).
//
//   --dry-run    print the selection and the commands without running them
//   -- PATH...   select for these repo-relative paths instead of the branch's
//                changes
//
// "Changes" are the same as in scripts/unchanged: the working tree, including
// uncommitted and untracked files, against the point where HEAD forked from
// origin's default branch.
//
// The selection is a heuristic. It follows direct references only, so a test
// that reaches a change through a module that doesn't itself name it is left to
// CI. It falls back to every test when it can't place a change: no
// merge-base, a manifest, lockfile, build script, toolchain or hook change,
// lib.rs or main.rs, or a file under src-tauri that no module quotes. Set
// PRE_PUSH_ALL_TESTS=1 to run every test.
//
// staged-rust picks tests by name, so every test of the app has to be named
// from a top-level module. lib.rs's own tests are in src/lib_tests.rs for that
// reason. If lib.rs or main.rs defines a test again, or the app gains
// integration tests (src-tauri/tests/), every test runs until this script
// learns to select them.
//
// scripts/selected-tests.test.mjs checks the selection (`just app staged
// test-selection`).
import { spawnSync } from 'node:child_process';
import { existsSync, readdirSync, readFileSync } from 'node:fs';
import path from 'node:path';

const USAGE = 'usage: node scripts/selected-tests.mjs crates|staged-rust [--dry-run] [-- PATH...]';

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
  let explicitPaths = null;
  while (args.length) {
    const arg = args.shift();
    if (arg === '--dry-run') {
      dryRun = true;
    } else if (arg === '--') {
      explicitPaths = args.splice(0);
    } else {
      fail(USAGE);
    }
  }

  const top = run('git', ['rev-parse', '--show-toplevel'], process.cwd()).trim();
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

  const crates = workspaceCrates(top);
  const changed = new Set();
  for (const p of changes.paths) {
    if (!p.startsWith('crates/')) continue;
    const crate = crates.find((c) => p.startsWith(`${c.dir}/`));
    if (!crate) return { ...all, summary: `${p} is in no crate; testing every crate.` };
    changed.add(crate.name);
  }
  if (changed.size === 0) {
    return { all: false, commands: [], summary: 'no crate changed; no crate tests to run.' };
  }
  const selected = withDependents(crates, changed);
  const dependents = [...selected].filter((name) => !changed.has(name));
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
      `testing ${selected.size} of ${crates.length} crates. Changed: ${list(changed)}.` +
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
  const crates = workspaceCrates(top);
  // Why each module is selected, for the summary.
  const changedModules = new Set();
  const changedCrates = new Set();
  let stagedctlChanged = false;
  const quoted = new Set();

  for (const p of changes.paths) {
    if (p.startsWith(`${STAGED_SRC}/`)) {
      const name = p
        .slice(STAGED_SRC.length + 1)
        .split('/')[0]
        .replace(/\.rs$/, '');
      const isQuoted = quotedBy(modules, p, quoted);
      if (modules.has(name)) {
        changedModules.add(name);
      } else if (!isQuoted) {
        // A new top-level module also changes lib.rs, so this is a file
        // directly in src/ that no module reads.
        return { ...all, summary: `${p} is in no module; running every test.` };
      }
      continue;
    }
    if (p.startsWith(`${STAGEDCTL_DIR}/`)) {
      stagedctlChanged = true;
      quotedBy(modules, p, quoted);
      continue;
    }
    if (p.startsWith('crates/')) {
      const crate = crates.find((c) => p.startsWith(`${c.dir}/`));
      if (crate) changedCrates.add(crate.name);
      continue;
    }
    if (!quotedBy(modules, p, quoted) && p.startsWith(`${STAGED_DIR}/`)) {
      // Resources, icons, capabilities, tauri.conf.json and the like reach
      // the build in ways no module source shows.
      return { ...all, summary: `${p} changed; running every test.` };
    }
    // Anything else outside src-tauri that no module quotes, such as the
    // frontend, can't reach a Rust test.
  }

  const users = new Set();
  for (const [name, source] of modules) {
    if (changedModules.has(name)) continue;
    if ([...changedModules].some((m) => namesModule(source, m))) users.add(name);
  }
  const reachedCrates = withDependents(crates, changedCrates);
  const crateUsers = new Set();
  for (const crate of reachedCrates) {
    const ident = new RegExp(`\\b${crate.replaceAll('-', '_')}::`);
    for (const [name, source] of modules) {
      if (!changedModules.has(name) && !users.has(name) && ident.test(source)) crateUsers.add(name);
    }
  }
  for (const name of [...quoted]) {
    if (changedModules.has(name) || users.has(name) || crateUsers.has(name)) quoted.delete(name);
  }

  const selected = [...new Set([...changedModules, ...users, ...crateUsers, ...quoted])].sort();
  const commands = [];
  if (selected.length > 0) {
    // --workspace, like `just test`, so the build unifies features the same
    // way and reuses its artifacts. The filters also apply to stagedctl's
    // tests, which rarely match.
    commands.push({ cwd, argv: [...testArgs, '--', ...selected.map((name) => `${name}::`)] });
  }
  if (stagedctlChanged) {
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
  if (quoted.size) reasons.push(`Quoting a changed file: ${list(quoted)}.`);
  let summary =
    selected.length > 0
      ? `testing ${selected.length} of ${modules.size} modules. ${reasons.join(' ')}`
      : 'no module is reached; no staged_lib tests to run.';
  if (stagedctlChanged) summary += ' stagedctl changed; testing it.';
  return { all: false, commands, summary };
}

const TEST_ATTRIBUTE = /#\[(\w+::)*test\b/; // #[test], #[tokio::test]
// `#[cfg(test)] mod tests {`. `#[cfg(test)] mod name;` is not one: that module
// has a file, and a name, of its own.
const INLINE_TEST_MODULE = /#\[cfg\(test\)\]\s*(pub(\([^)]*\))?\s+)?mod\s+\w+\s*\{/;

// Why the module filters can't reach every test of the app, or null when they
// can. A test defined in lib.rs or main.rs is named from the crate root
// (`tests::…`), and an integration test from its own file, so no
// `<module>::` filter matches either.
function testsOutsideModules(top) {
  for (const file of ['lib.rs', 'main.rs']) {
    let source;
    try {
      source = readFileSync(path.join(top, STAGED_SRC, file), 'utf8');
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
      continue;
    }
    if (TEST_ATTRIBUTE.test(source) || INLINE_TEST_MODULE.test(source)) {
      return (
        `${STAGED_SRC}/${file} defines tests, which no module filter selects ` +
        `(move them to ${STAGED_SRC}/lib_tests.rs)`
      );
    }
  }
  if (existsSync(path.join(top, STAGED_DIR, 'tests'))) {
    return `${STAGED_DIR}/tests holds integration tests, which no module filter selects`;
  }
  return null;
}

// Top-level modules of staged_lib, each with the text of all its .rs files.
// lib.rs and main.rs are left out: a change to them runs every test. Their
// tests are a module like any other, lib_tests.
function stagedModules(top) {
  const src = path.join(top, STAGED_SRC);
  const modules = new Map();
  for (const entry of readdirSync(src, { withFileTypes: true })) {
    let name;
    if (entry.isDirectory()) {
      name = entry.name;
    } else if (entry.name.endsWith('.rs') && entry.name !== 'lib.rs' && entry.name !== 'main.rs') {
      name = entry.name.slice(0, -3);
    } else {
      continue;
    }
    const text = rustSources(path.join(src, entry.name)).join('\n');
    modules.set(name, (modules.get(name) ?? '') + text);
  }
  return modules;
}

function rustSources(file) {
  let entries;
  try {
    entries = readdirSync(file, { withFileTypes: true });
  } catch (error) {
    if (error.code !== 'ENOTDIR') throw error;
    return file.endsWith('.rs') ? [readFileSync(file, 'utf8')] : [];
  }
  return entries.flatMap((entry) => rustSources(path.join(file, entry.name)));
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

// Adds to `into` the modules whose source quotes the file's name as the end of
// a string literal, as `include_str!("../web_server.rs")` does. Returns whether
// any module does.
function quotedBy(modules, file, into) {
  const literal = new RegExp(`["/]${escapeRegExp(path.posix.basename(file))}"`);
  let found = false;
  for (const [name, source] of modules) {
    if (literal.test(source)) {
      into.add(name);
      found = true;
    }
  }
  return found;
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
function withDependents(crates, names) {
  const selected = new Set(names);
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
