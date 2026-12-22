// Appends each result to RESULTS as soon as it is known, one JSON line per result, in the
// shape of the `testResults` entries of vitest's own JSON report. vitest writes that report
// only when the whole run ends, so a run that titer stops has none. Every test that vitest
// collected has a "pending" line first, since base can collect other parameters than head.
//
// titer puts a line that defines RESULTS in front of this file. An environment variable
// would be visible to the tests, and only on base.
import { appendFileSync } from "node:fs";

// The stack starts with the message, except that vitest 3 gives a test that timed out the
// stack of its registration.
const text = ({ name, message, stack }) =>
  stack?.includes(message) ? stack : `${name}: ${message}\n${stack ?? ""}`;

const append = (entry) => appendFileSync(RESULTS, `${JSON.stringify(entry)}\n`);

const appendTest = (test, status, errors) => {
  const ancestorTitles = [];
  for (let suite = test.parent; suite.type === "suite"; suite = suite.parent) {
    ancestorTitles.unshift(suite.name);
  }
  const result = {
    id: test.id,
    ancestorTitles,
    title: test.name,
    status,
    location: test.location,
    failureMessages: (errors ?? []).map(text),
  };
  append({ name: test.module.moduleId, status: "passed", assertionResults: [result] });
};

export default class {
  onTestModuleCollected(module) {
    for (const test of module.children.allTests()) {
      // A test that the selection leaves out also has the mode "skip".
      if (test.options.mode !== "skip" && test.options.mode !== "todo") {
        appendTest(test, "pending");
      }
    }
  }

  onTestCaseResult(test) {
    const { state, errors } = test.result();
    appendTest(test, state, errors);
  }

  onTestModuleEnd(module) {
    const [error] = module.errors();
    if (error) {
      append({ name: module.moduleId, status: "failed", message: error.message });
    }
  }
}
