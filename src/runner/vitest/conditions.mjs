// Writes the mode of each test in FILE to MODES, and cancels the run before any test starts.
// vitest settles `it.skipIf`, `it.runIf`, and the `skip` and `todo` options when it collects a file.
//
// titer puts a line that defines FILE, MODES, and PROJECT in front of this file.
import { realpathSync, writeFileSync } from "node:fs";

const path = realpathSync(FILE);
const isSelected = (specification) => realpathSync(specification.moduleId) === path;

const suites = (test) => {
  const titles = [];
  for (let suite = test.parent; suite.type === "suite"; suite = suite.parent) {
    titles.unshift(suite.name);
  }
  return titles;
};

export default class {
  report = { projects: [], collected: [], filtered: false, tests: [] };

  onInit(vitest) {
    this.vitest = vitest;
    // What vitest joins the titles with to match a name filter. `fullName` always has " > ".
    this.separator = Number.parseInt(vitest.version, 10) >= 5 ? " > " : " ";
    // vitest also runs every file whose path contains the file argument, and a shard can leave
    // out the file itself. The sequencer decides what starts.
    const { sequence } = vitest.config;
    const Sequencer = sequence.sequencer;
    sequence.sequencer = class {
      constructor(context) {
        this.inner = new Sequencer(context);
      }

      shard(specifications) {
        return specifications;
      }

      sort(specifications) {
        const selected = specifications.filter(
          (s) => isSelected(s) && (PROJECT === null || s.project.name === PROJECT),
        );
        return this.inner.sort(selected);
      }
    };
  }

  // The file runs once for each vitest project that includes it.
  onTestRunStart(specifications) {
    this.report.projects = specifications.filter(isSelected).map((s) => s.project.name);
  }

  onTestModuleCollected(module) {
    const { report, vitest } = this;
    report.collected.push(module.project.name);
    report.filtered ||= Boolean(
      vitest.config.testNamePattern || module.project.config.testNamePattern,
    );
    for (const test of module.children.allTests()) {
      report.tests.push({
        line: test.location?.line,
        suite: suites(test),
        name: test.name,
        fullName: [...suites(test), test.name].join(this.separator),
        skipped: test.options.mode === "skip" || test.options.mode === "todo",
      });
    }
    writeFileSync(MODES, JSON.stringify(report));
    // The promise settles only after the run, which waits for this hook.
    vitest.cancelCurrentRun("keyboard-input");
  }
}
