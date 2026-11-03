// OpenCode's server plugin and Kilo's at a `session.error`: an error is reported as `error` with
// the first line of its message, and an abort or an output limit keeps the `blocked` it always had.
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
  // The server plugin reports only for `opencode run` and Mini; Kilo's reads no argument.
  process.argv = ["bun", "/$bunfs/root/src/index.js", "run"];
  process.env.TMUX_PANE = "%1";
});

async function loadPlugin() {
  importCounter += 1;
  const { TawAgentStatePlugin } = await import(`${pluginUrl}?test=${importCounter}`);
  return TawAgentStatePlugin();
}

const sessionError = (error) => ({
  event: { type: "session.error", properties: { sessionID: "root-session", error } },
});
const reports = () =>
  requests
    .filter((request) => request.method === "pane.report_agent")
    .map((request) => [request.params.state, request.params.message]);

test("an API error is reported as error with the first line of its message", async () => {
  const plugin = await loadPlugin();
  await plugin.event(sessionError({
    name: "APIError",
    data: { message: "\n  Overloaded: the provider is busy  \nrequest id 42", isRetryable: false },
  }));
  assert.deepEqual(reports(), [["error", "Overloaded: the provider is busy"]]);
  assert.equal(requests[0].params.agent_session_id, "root-session");
});

test("an error with no message is reported with its name", async () => {
  const plugin = await loadPlugin();
  await plugin.event(sessionError({ name: "UnknownError", data: {} }));
  assert.deepEqual(reports(), [["error", "UnknownError"]]);
});

test("an abort and an output limit keep blocked, with no message", async () => {
  for (const error of [
    { name: "MessageAbortedError", data: { message: "The operation was aborted." } },
    { name: "MessageOutputLengthError", data: {} },
  ]) {
    requests.length = 0;
    const plugin = await loadPlugin();
    await plugin.event(sessionError(error));
    assert.deepEqual(reports(), [["blocked", undefined]], error.name);
  }
});
