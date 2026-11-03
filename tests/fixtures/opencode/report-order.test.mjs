// OpenCode's server plugin and Kilo's run one taw at a time: a report starts only when the run of
// the one before it has exited, so a later report (an idle) can never reach the pane before an
// earlier one (an error), which taw would then drop for its lower --seq.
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
  process.argv = ["bun", "/$bunfs/root/src/index.js", "run"];
  process.env.TMUX_PANE = "%1";
});

async function loadPlugin() {
  importCounter += 1;
  const { TawAgentStatePlugin } = await import(`${pluginUrl}?test=${importCounter}`);
  return TawAgentStatePlugin();
}

const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const states = () => requests.map((request) => request.params.state);

// Waits until `ready()` holds, for at most 20 s, and fails with the runs seen.
async function until(ready, what) {
  const deadline = Date.now() + 20_000;
  while (!ready()) {
    if (Date.now() > deadline) assert.fail(`never: ${what}; ran ${JSON.stringify(states())}`);
    await wait(5);
  }
}

test("a report starts only when the run before it has exited", async () => {
  control.hold = true;
  const plugin = await loadPlugin();
  // Not awaited: the server plugin's handlers wait for taw, which is held here.
  void plugin["chat.message"]({ sessionID: "root-session" });
  void plugin.event({
    event: {
      type: "session.error",
      properties: {
        sessionID: "root-session",
        error: { name: "APIError", data: { message: "Overloaded" } },
      },
    },
  });
  await until(() => requests.length >= 1, "the first run");
  await wait(50);
  assert.deepEqual(states(), ["working"], "the error ran while the working run was still going");
  control.held.shift()();
  await until(() => requests.length >= 2, "the second run");
  assert.deepEqual(states(), ["working", "error"]);
  assert.ok(requests[0].params.seq < requests[1].params.seq, "the seqs are not in order");
  control.held.shift()();
});
