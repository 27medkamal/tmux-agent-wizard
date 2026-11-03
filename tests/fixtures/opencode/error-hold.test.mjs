// OpenCode's server plugin and Kilo's after a `session.error`: the idle the agent sends right after
// the error is not reported, so the pane keeps the error until the next turn starts; the next turn's
// working and the idle that ends it are reported as always.
//
// Run by tests/integration_opencode_plugins.rs, with $TAW_PLUGIN the installed plugin of either.
import assert from "node:assert/strict";
import { beforeEach, test } from "node:test";
import { pathToFileURL } from "node:url";

import { control, requests } from "./fake-child-process.mjs";

const pluginUrl = pathToFileURL(process.env.TAW_PLUGIN).href;
let importCounter = 0;

beforeEach(() => {
  requests.length = 0;
  control.hold = false;
  control.fail = false;
  control.held.length = 0;
  // The server plugin reports only for `opencode run` and Mini; Kilo's reads no argument.
  process.argv = ["bun", "/$bunfs/root/src/index.js", "run"];
  process.env.TMUX_PANE = "%1";
});

async function loadPlugin() {
  importCounter += 1;
  const { TawAgentStatePlugin } = await import(`${pluginUrl}?test=${importCounter}`);
  return TawAgentStatePlugin();
}

const event = (type, properties = {}) => ({
  event: { type, properties: { sessionID: "root-session", ...properties } },
});
const reports = () =>
  requests
    .filter((request) => request.method === "pane.report_agent")
    .map((request) => [request.params.state, request.params.message]);
const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// Waits until `ready()` holds, for at most 20 s, and fails with the reports seen.
async function until(ready, what) {
  const deadline = Date.now() + 20_000;
  while (!ready()) {
    if (Date.now() > deadline) assert.fail(`never: ${what}; reported ${JSON.stringify(reports())}`);
    await wait(5);
  }
}

test("the idle after an error is not reported, and the next turn is", async () => {
  const plugin = await loadPlugin();
  await plugin.event(event("session.error", {
    error: { name: "APIError", data: { message: "Overloaded: the provider is busy" } },
  }));
  await plugin.event(event("session.status", { status: "idle" }));
  await plugin.event(event("session.idle"));
  await plugin["chat.message"]({ sessionID: "root-session" });
  await plugin.event(event("session.idle"));
  // Kilo's handlers do not wait for taw, so the reports are waited for here.
  await until(() => reports().length >= 3, "the next turn's working and idle");
  await wait(50);
  assert.deepEqual(reports(), [
    ["error", "Overloaded: the provider is busy"],
    ["working", undefined],
    ["idle", undefined],
  ]);
});

test("the idle after an abort is reported, as always", async () => {
  const plugin = await loadPlugin();
  await plugin.event(event("session.error", {
    error: { name: "MessageAbortedError", data: { message: "The operation was aborted." } },
  }));
  await plugin.event(event("session.idle"));
  await until(() => reports().length >= 2, "the blocked and the idle");
  await wait(50);
  assert.deepEqual(reports(), [["blocked", undefined], ["idle", undefined]]);
});
