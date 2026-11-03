// The TUI plugin at an error: OpenCode 1's `session.error` and OpenCode 2's `session.execution.failed`
// are reported as `error` with the first line of the message; an output limit keeps `blocked`, and an
// abort is not an error and is not recorded (the pane ends idle). The idle that follows an error
// keeps it until the next turn's busy, and an error that comes again is reported again.
//
// Run by tests/integration_opencode_plugins.rs, with $TAW_PLUGIN the installed TUI plugin and
// $TAW_BIN_EXPECTED the taw path it was rendered with.
import assert from "node:assert/strict";
import { afterEach, beforeEach, test } from "node:test";
import { pathToFileURL } from "node:url";

import { control, requests } from "./fake-child-process.mjs";

const pluginUrl = pathToFileURL(process.env.TAW_PLUGIN).href;
const disposers = [];
let importCounter = 0;

beforeEach(() => {
  requests.length = 0;
  control.hold = false;
  control.fail = false;
  control.held.length = 0;
  process.env.TMUX_PANE = "%1";
});

afterEach(() => {
  for (const dispose of disposers.splice(0)) dispose();
});

async function loadPlugin() {
  importCounter += 1;
  return (await import(`${pluginUrl}?test=${importCounter}`)).default;
}

const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const reports = () =>
  requests
    .filter((request) => request.params.state !== undefined)
    .map((request) => [request.params.state, request.params.message]);

// Waits until `ready()` holds, for at most 20 s, and fails with the reports seen.
async function until(ready, what) {
  const deadline = Date.now() + 20_000;
  while (!ready()) {
    if (Date.now() > deadline) assert.fail(`never: ${what}; reported ${JSON.stringify(reports())}`);
    await wait(5);
  }
}
const lastReport = () => reports().at(-1);

// OpenCode 1: the plugin reads the client and the event bus.
function v1Api() {
  const listeners = new Map();
  const session = { id: "root" };
  let dispose;
  disposers.push(() => dispose?.());
  return {
    emit(type, properties) {
      for (const receive of listeners.get(type) ?? []) receive({ type, properties });
    },
    api: {
      client: {
        session: {
          get: async () => ({ data: session }),
          status: async () => ({ data: {} }),
          message: async () => ({ data: { parts: [] } }),
        },
        permission: { list: async () => ({ data: [] }) },
        question: { list: async () => ({ data: [] }) },
      },
      event: {
        on(type, receive) {
          if (!listeners.has(type)) listeners.set(type, new Set());
          listeners.get(type).add(receive);
          return () => listeners.get(type).delete(receive);
        },
      },
      route: { current: { name: "session", params: { sessionID: "root" } } },
      state: { session: { get: () => session } },
      lifecycle: { onDispose(handler) { dispose = handler; return () => {}; } },
    },
  };
}

async function startV1() {
  const tui = v1Api();
  await (await loadPlugin()).tui(tui.api);
  await until(() => lastReport()?.[0] === "idle", "the first idle");
  tui.emit("session.status", { sessionID: "root", status: { type: "busy" } });
  await until(() => lastReport()?.[0] === "working", "working");
  return tui;
}

test("V1 an API error is reported as error with the first line of its message", async () => {
  const tui = await startV1();
  tui.emit("session.error", {
    sessionID: "root",
    error: { name: "APIError", data: { message: "\n  Overloaded: the provider is busy  \nrequest id 42" } },
  });
  await until(() => lastReport()?.[0] === "error", "an error report");
  assert.deepEqual(lastReport(), ["error", "Overloaded: the provider is busy"]);
});

test("V1 an error with no message is reported with its name, and only the next turn ends it", async () => {
  const tui = await startV1();
  tui.emit("session.error", { sessionID: "root", error: { name: "UnknownError", data: {} } });
  await until(() => lastReport()?.[0] === "error", "an error report");
  assert.deepEqual(lastReport(), ["error", "UnknownError"]);
  requests.length = 0;
  tui.emit("session.idle", { sessionID: "root" });
  await wait(100);
  // The same error again after a new turn is reported again.
  tui.emit("session.status", { sessionID: "root", status: { type: "busy" } });
  await until(() => lastReport()?.[0] === "working", "working again");
  assert.deepEqual(reports(), [["working", undefined]], "the idle after the error was reported");
  tui.emit("session.error", { sessionID: "root", error: { name: "UnknownError", data: {} } });
  await until(() => lastReport()?.[0] === "error", "the second error report");
  assert.deepEqual(lastReport(), ["error", "UnknownError"]);
});

// Both emitted in one dispatch: the queued report reads the state only when it runs, after the idle.
test("V1 keeps the error that arrives with its idle", async () => {
  const tui = await startV1();
  const before = reports().length;
  tui.emit("session.error", {
    sessionID: "root",
    error: { name: "APIError", data: { message: "Overloaded: the provider is busy" } },
  });
  tui.emit("session.idle", { sessionID: "root" });
  await until(() => reports().length > before, "a report after the error and its idle");
  await wait(100);
  assert.deepEqual(lastReport(), ["error", "Overloaded: the provider is busy"]);
});

// The error's report is still running when the idle comes: the report the idle queues reads error.
test("V1 keeps the error whose idle comes while its report is in flight", async () => {
  const tui = await startV1();
  requests.length = 0;
  control.hold = true;
  tui.emit("session.error", {
    sessionID: "root",
    error: { name: "APIError", data: { message: "Overloaded: the provider is busy" } },
  });
  await until(() => reports().length === 1, "the error report starting");
  tui.emit("session.status", { sessionID: "root", status: { type: "idle" } });
  tui.emit("session.idle", { sessionID: "root" });
  control.hold = false;
  control.held.shift()();
  // Time for the report the idle queued to run before the next turn starts.
  await wait(100);
  tui.emit("session.status", { sessionID: "root", status: { type: "busy" } });
  await until(() => lastReport()?.[0] === "working", "the next turn");
  assert.deepEqual(reports(), [["error", "Overloaded: the provider is busy"], ["working", undefined]]);
});

test("V1 an output limit stays blocked with no message, and an abort is not recorded", async () => {
  const tui = await startV1();
  tui.emit("session.error", { sessionID: "root", error: { name: "MessageOutputLengthError", data: {} } });
  await until(() => lastReport()?.[0] === "blocked", "the blocked report");
  assert.deepEqual(lastReport(), ["blocked", undefined]);
  tui.emit("session.idle", { sessionID: "root" });
  await until(() => lastReport()?.[0] === "idle", "the idle");
  tui.emit("session.status", { sessionID: "root", status: { type: "busy" } });
  await until(() => lastReport()?.[0] === "working", "working again");
  requests.length = 0;
  tui.emit("session.error", {
    sessionID: "root",
    error: { name: "MessageAbortedError", data: { message: "The operation was aborted." } },
  });
  tui.emit("session.idle", { sessionID: "root" });
  await until(() => lastReport()?.[0] === "idle", "the idle after the abort");
  assert.deepEqual(reports(), [["idle", undefined]]);
});

// OpenCode 2: the plugin reads the data listener.
function v2Api() {
  const sessions = new Map([["a", { id: "a" }]]);
  const listeners = new Set();
  return {
    api: {
      ui: { router: { current: () => ({ type: "session", sessionID: "a" }) } },
      data: {
        session: {
          get: (id) => sessions.get(id),
          family: () => [...sessions.keys()],
          status: () => "idle",
          permission: { list: () => [] },
          form: { list: () => [] },
        },
        listen: (handler) => {
          listeners.add(handler);
          return () => listeners.delete(handler);
        },
      },
    },
    emit(type, data) {
      for (const listener of listeners) listener({ details: { type, data } });
    },
  };
}

test("V2 a failed run is reported as error with the first line of its message, by whatever shape", async () => {
  const cases = [
    [{ name: "APIError", data: { message: "Rate limited\nretry in 5 s" } }, "Rate limited"],
    [{ type: "provider", message: "  Out of credit  " }, "Out of credit"],
    [{ name: "UnknownError", data: {} }, "UnknownError"],
    ["The provider went away\nsecond line", "The provider went away"],
    [undefined, "error"],
  ];
  for (const [error, message] of cases) {
    requests.length = 0;
    const tui = v2Api();
    const dispose = await (await loadPlugin()).setup(tui.api);
    disposers.push(dispose);
    await until(() => lastReport()?.[0] === "idle", "the first idle");
    tui.emit("session.execution.started", { sessionID: "a" });
    await until(() => lastReport()?.[0] === "working", "working");
    tui.emit("session.execution.failed", { sessionID: "a", error });
    await until(() => lastReport()?.[0] === "error", `an error report for ${JSON.stringify(error)}`);
    assert.deepEqual(lastReport(), ["error", message]);
    tui.emit("session.execution.started", { sessionID: "a" });
    await until(() => lastReport()?.[0] === "working", "working again");
    assert.equal(lastReport()[1], undefined);
    dispose();
  }
});

test("V2 a failed run that hit the output limit stays blocked with no message", async () => {
  const tui = v2Api();
  disposers.push(await (await loadPlugin()).setup(tui.api));
  await until(() => lastReport()?.[0] === "idle", "the first idle");
  tui.emit("session.execution.started", { sessionID: "a" });
  await until(() => lastReport()?.[0] === "working", "working");
  tui.emit("session.execution.failed", { sessionID: "a", error: { name: "MessageOutputLengthError", data: {} } });
  await until(() => lastReport()?.[0] === "blocked", "the blocked report");
  assert.deepEqual(lastReport(), ["blocked", undefined]);
});
