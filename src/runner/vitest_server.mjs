// titer's warm vitest: one vitest, built from the repo's own command through vitest's node API,
// runs every mutant's tests so that each mutant skips vitest's startup. It reports itself
// unsupported whenever it cannot show that a run matches a fresh `vitest run`, and titer then
// runs a process per mutant.
// argv: TAG VITEST_PACKAGE_DIR VITEST_ARGS...; requests and replies are one JSON line each.
import { Writable } from "node:stream";
import module, { createRequire } from "node:module";
import fs, { realpathSync } from "node:fs";
import childProcess from "node:child_process";
import workerThreads from "node:worker_threads";
import { createInterface } from "node:readline";
import { join, resolve, sep } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const [tag, packageDir, ...argv] = process.argv.slice(2);
const reply = (value) => process.stdout.write(`${tag}${JSON.stringify(value)}\n`);

let log = "";
const sink = () =>
  new Writable({
    write(chunk, _encoding, done) {
      log += chunk.toString();
      done();
    },
  });

function unsupported(reason) {
  reply({ ready: false, reason });
  process.exit(0);
}

let api;
try {
  const entry = createRequire(join(packageDir, "package.json")).resolve("vitest/node");
  api = await import(pathToFileURL(entry).href);
} catch (error) {
  unsupported(`cannot load vitest/node: ${error?.message ?? error}`);
}
if (typeof api.createVitest !== "function" || typeof api.parseCLI !== "function") {
  unsupported("vitest/node has no createVitest or parseCLI");
}

const { filter, options } = api.parseCLI(argv);
if (options.watch || !options.run) unsupported("the command does not run `vitest run`");
// Options that one vitest handles across runs as `vitest run` does for one run: titer's own
// flags and a few that pick the config, projects, workers, or timeouts. Any other option
// may hold state across runs or take CLI handling that parseCLI skips, so it runs fresh.
const known = new Set([
  "--", "color", "run", "reporter", "outputFile", "includeTaskLocation", "coverage",
  "passWithNoTests", "bail", "cache", "fsModuleCachePath", "config", "c", "root", "r",
  "dir", "project", "p", "exclude", "changed", "related", "typecheck", "environment",
  "maxWorkers", "testTimeout", "hookTimeout", "teardownTimeout", "silent", "globals",
]);
const unknown = Object.keys(options).filter((key) => !known.has(key));
if (unknown.length || options["--"]?.length) {
  unsupported(`the command passes options that run fresh: ${unknown.join(", ") || "--"}`);
}
// What `vitest run` sets up before it loads the config, which can read any of it.
process.env.TEST = "true";
process.env.VITEST = "true";
process.env.NODE_ENV ??= "test";
if (options.exclude) {
  options.cliExclude = [options.exclude].flat();
  delete options.exclude;
}
if (typeof options.typecheck?.only === "boolean") options.typecheck.enabled ??= true;
// A config can read any file while it loads, and what it reads stays fixed for the life of
// this vitest. Every file opened or loaded during startup therefore counts as a config
// dependency, so that a mutant of one runs fresh.
const read = new Set();
const note = (file) => {
  try {
    // fs takes a path as a string, a URL, or the bytes of either.
    const named = file instanceof Uint8Array ? Buffer.from(file).toString() : file;
    const path = named instanceof URL || String(named).startsWith("file:") ? fileURLToPath(named) : named;
    if (typeof path !== "string") return;
    // titer never mutates installed packages, and vitest itself loads thousands of them.
    const keep = (abs) => abs.split(sep).includes("node_modules") || read.add(abs);
    keep(resolve(path));
    keep(realpathSync(path));
  } catch {}
};
if (typeof module.registerHooks !== "function") {
  unsupported("node cannot report the modules a config loads");
}
const hooks = module.registerHooks({
  load(url, context, next) {
    if (url.startsWith("file:")) note(url);
    return next(url, context);
  },
});
const patched = [
  [fs, ["readFileSync", "readFile", "openSync", "open", "createReadStream"]],
  [fs.promises, ["readFile", "open"]],
].flatMap(([owner, names]) =>
  names.map((name) => {
    const original = owner[name];
    owner[name] = function (file, ...rest) {
      note(file);
      return original.call(this, file, ...rest);
    };
    return () => (owner[name] = original);
  }),
);
// A child process or a worker thread can read files that this process never sees, so a
// startup that starts either has dependencies no one can list.
const untracked = new Set();
for (const name of ["spawn", "spawnSync", "exec", "execSync", "execFile", "execFileSync", "fork"]) {
  const original = childProcess[name];
  childProcess[name] = function (...args) {
    untracked.add(`child_process.${name}`);
    return original.apply(this, args);
  };
  patched.push(() => (childProcess[name] = original));
}
const OriginalWorker = workerThreads.Worker;
workerThreads.Worker = class extends OriginalWorker {
  constructor(...args) {
    untracked.add("worker_threads.Worker");
    super(...args);
  }
};
patched.push(() => (workerThreads.Worker = OriginalWorker));
module.syncBuiltinESMExports();
let vitest;
try {
  vitest = await api.createVitest("test", { ...options, watch: false }, {}, {
    stdout: sink(),
    stderr: sink(),
    cliFilters: filter,
  });
} catch (error) {
  unsupported(`vitest did not start: ${error?.message ?? error}`);
} finally {
  for (const restore of patched) restore();
  module.syncBuiltinESMExports();
  hooks.deregister();
}
const missing = [
  "standalone",
  "getRelevantTestSpecifications",
  "runTestSpecifications",
  "invalidateFile",
].filter((name) => typeof vitest[name] !== "function");
if (missing.length) unsupported(`vitest has no ${missing.join(", ")}`);
if (untracked.size) {
  unsupported(`startup ran code whose file reads cannot be tracked: ${[...untracked].join(", ")}`);
}
// The root project runs its own global setup even when it lists other projects.
const projects = [
  ...new Set([
    ...(typeof vitest.getRootProject === "function" ? [vitest.getRootProject()] : []),
    ...vitest.projects,
  ]),
];
// A worker that outlives a run keeps the modules it loaded, a global setup runs once per
// vitest, and a shuffle seed is drawn once per vitest, so none of them would match a fresh
// run. Only the isolated forks and threads pools start each test file from scratch.
const stale = projects.find(
  (p) =>
    p.config.isolate === false ||
    !["forks", "threads", undefined].includes(p.config.pool) ||
    p.config.globalSetup?.length ||
    p.config.browser?.enabled ||
    p.config.typecheck?.enabled ||
    p.config.sequence?.shuffle ||
    p.config.experimental?.preParse,
);
if (stale) {
  unsupported("a project's config does not let one vitest run like a fresh one");
}
// A plugin lives in this process, so whatever state it keeps carries from one run into the
// next. A config's plugins cannot be told apart by name, so each project may hold only the
// plugins that this vitest registers with no config file at all, as many times as it does.
const count = (plugins) => {
  const counts = new Map();
  for (const plugin of plugins ?? []) counts.set(plugin?.name, (counts.get(plugin?.name) ?? 0) + 1);
  return counts;
};
let bare;
try {
  const empty = await api.createVitest(
    "test",
    { config: false, root: vitest.config.root, watch: false, run: true },
    {},
    { stdout: sink(), stderr: sink() },
  );
  bare = count(empty.vite?.config?.plugins);
  await empty.close();
} catch (error) {
  unsupported(`vitest did not start without a config: ${error?.message ?? error}`);
}
const custom = projects.flatMap((p) => {
  if (!p.vite?.config?.plugins) return ["unknown"];
  return [...count(p.vite.config.plugins)].filter(([name, n]) => n > (bare.get(name) ?? 0)).map(([name]) => name);
});
if (custom.length) {
  unsupported(`the config uses plugins that may keep state between runs: ${[...new Set(custom)].join(", ")}`);
}
await vitest.standalone();
log = "";
// Each run ends by dropping --changed and --related, as if it were watch mode's first run.
const selection = { changed: vitest.config.changed, related: vitest.config.related };
// The root config, each project's config, and the files they import or read load once, at
// startup.
const deps = [
  ...[vitest, ...projects].flatMap((p) => [
    ...(p.vite?.config?.configFile ? [p.vite.config.configFile] : []),
    ...(p.vite?.config?.configFileDependencies ?? []),
  ]),
  ...read,
];
reply({ ready: true, deps });

for await (const line of createInterface({ input: process.stdin })) {
  if (!line.trim()) continue;
  const request = JSON.parse(line);
  log = "";
  process.exitCode = 0;
  for (const file of request.invalidate) {
    vitest.invalidateFile(file);
    vitest.watcher?.invalidates?.add(file);
  }
  vitest.config.outputFile = request.output;
  vitest.config.changed = selection.changed;
  vitest.config.related = selection.related && [...selection.related];
  try {
    const specs = await vitest.getRelevantTestSpecifications([...filter, ...request.filters]);
    if (specs.length) await vitest.runTestSpecifications(specs, false);
  } catch (error) {
    process.exitCode = 1;
    vitest.logger.printError(error, { verbose: false });
  }
  reply({ exit: process.exitCode ?? 0, log });
}
await vitest.close();
process.exit(0);
