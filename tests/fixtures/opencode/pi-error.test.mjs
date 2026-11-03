// Pi's and OMP's plugins at the end of a turn that ended on an error: one the agent does not
// retry itself is reported as `error` with the first line of its message; one it retries, an
// aborted turn and an output limit are not.
//
// Run by tests/integration_opencode_plugins.rs once for each, with $TAW_AGENT naming it.
import assert from "node:assert/strict";
import { beforeEach, test } from "node:test";
import { pathToFileURL } from "node:url";

import { control, requests } from "./fake-child-process.mjs";

const AGENT = process.env.TAW_AGENT;
let copies = 0;

beforeEach(() => {
  requests.length = 0;
  control.hold = false;
  control.fail = false;
  process.env.TMUX_PANE = "%1";
  delete process.env.OMPCODE;
  // OMP's idle report waits this long for another start, and its retry hold this long for the retry.
  process.env.TAW_OMP_IDLE_DEBOUNCE_MS = "0";
  process.env.TAW_OMP_RETRY_GRACE_MS = "100";
});

const context = (idle) => ({
  mode: "tui",
  hasUI: true,
  isIdle: () => idle,
  sessionManager: { getSessionFile: () => "/home/agent/.pi/sessions/s.jsonl", getSessionId: () => "pi-id-1" },
});

/** A fresh copy of the plugin, loaded: its handlers by event name. */
async function loaded() {
  copies += 1;
  const { default: plugin } = await import(`${pathToFileURL(process.env.TAW_PLUGIN).href}?copy=${copies}`);
  const handlers = {};
  plugin({ on: (name, handler) => { handlers[name] = handler; }, events: { on() {} } });
  return handlers;
}

const states = () =>
  requests
    .filter((request) => request.method === "pane.report_agent")
    .map((request) => [request.params.state, request.params.message]);

/**
 * Waits up to 20 s for a state reported after the first `after` to be the last and be `state`, and
 * returns every state reported.
 */
async function settlesOn(state, after = 0) {
  const deadline = Date.now() + 20_000;
  while (states().length <= after || states().at(-1)?.[0] !== state) {
    if (Date.now() > deadline) {
      assert.fail(`the plugin never settled on ${state}; it reported ${JSON.stringify(states())}`);
    }
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  return states();
}

/** One run of the agent that ends with `assistant`, and the settle after it (only Pi takes it). */
async function turn(handlers, assistant, { aborted = false } = {}) {
  await handlers.agent_start({}, context(false));
  await handlers.agent_end?.({ messages: [{ role: "user", content: "go" }, { role: "assistant", ...assistant }] }, context(false));
  await handlers.agent_settled?.({ aborted }, context(true));
}

async function started() {
  const handlers = await loaded();
  await handlers.session_start({ reason: "startup" }, context(true));
  await settlesOn("idle");
  return handlers;
}

test("an error the agent does not retry is reported as error with the first line of its message", async () => {
  const handlers = await started();
  let before = states().length;
  await turn(handlers, { stopReason: "error", errorMessage: "401 invalid x-api-key\nsee the docs" });
  const seen = await settlesOn("error", before);
  assert.deepEqual(seen.slice(before), [["working", undefined], ["error", "401 invalid x-api-key"]]);

  // The next turn replaces it.
  before = states().length;
  await turn(handlers, { stopReason: "stop" });
  assert.deepEqual((await settlesOn("idle", before)).slice(before), [["working", undefined], ["idle", undefined]]);
});

test("an error the agent retries is not reported as error", async () => {
  const handlers = await started();
  await handlers.agent_start({}, context(false));
  await handlers.agent_end?.({ messages: [{ role: "assistant", stopReason: "error", errorMessage: "429 rate limit exceeded" }] }, context(false));
  if (AGENT === "omp") {
    // OMP holds working through its own retry, and says blocked when no retry comes.
    assert.deepEqual(await settlesOn("blocked"), [["idle", undefined], ["working", undefined], ["blocked", "429 rate limit exceeded"]]);
  } else {
    // Pi retries before it settles: the retry's own end is the turn's.
    await handlers.agent_start({}, context(false));
    await handlers.agent_end?.({ messages: [{ role: "assistant", stopReason: "stop" }] }, context(false));
    await handlers.agent_settled({ aborted: false }, context(true));
    assert.deepEqual(await settlesOn("idle"), [["idle", undefined], ["working", undefined], ["idle", undefined]]);
  }
});

test("an aborted turn and an output limit end idle, not error", async () => {
  const handlers = await started();
  let before = states().length;
  await turn(handlers, { stopReason: "aborted", errorMessage: "Request was aborted" }, { aborted: true });
  await settlesOn("idle", before);
  before = states().length;
  await turn(handlers, { stopReason: "length" });
  const seen = await settlesOn("idle", before);
  assert.deepEqual(seen, [
    ["idle", undefined], ["working", undefined], ["idle", undefined], ["working", undefined], ["idle", undefined],
  ]);
});
