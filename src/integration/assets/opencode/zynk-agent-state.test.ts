// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
import { afterEach, beforeEach, expect, mock, test } from "bun:test";
import { mockAuthorityHelperThroughSocketSink } from "../authority.mock";

const originalArgv = process.argv;
afterEach(() => { process.argv = originalArgv; });

const requests: unknown[] = [];
const clients: FakeClient[] = [];
const requestWaiters: Array<() => void> = [];
let autoAcknowledge = true;
let importCounter = 0;
const helperTimeouts: number[] = [];
let dropFirstHelper = false;
const helperBinaries: string[] = [];

type FakeClient = {
  emit: (event: string) => void;
};

mock.module("node:net", () => ({
  default: {
    createConnection(_path: string, onConnect: () => void) {
      const handlers = new Map<string, () => void>();
      const client = {
        write(input: string) {
          requests.push(JSON.parse(input.trim()));
          requestWaiters.shift()?.();
          if (autoAcknowledge) {
            queueMicrotask(() => client.emit("data"));
          }
        },
        setTimeout() {},
        on(event: string, handler: () => void) {
          handlers.set(event, handler);
        },
        destroy() {},
        emit(event: string) {
          handlers.get(event)?.();
        },
      };
      clients.push(client);
      queueMicrotask(onConnect);
      return client;
    },
  },
}));

mockAuthorityHelperThroughSocketSink((timeoutMs) => {
  helperTimeouts.push(timeoutMs);
  return !dropFirstHelper || helperTimeouts.length > 1;
}, (binary) => helperBinaries.push(binary));

beforeEach(() => {
  process.argv = ["bun", "/$bunfs/root/src/index.js", "run"];
  requests.length = 0;
  clients.length = 0;
  requestWaiters.length = 0;
  autoAcknowledge = true;
  helperTimeouts.length = 0;
  dropFirstHelper = false;
  helperBinaries.length = 0;
  delete process.env.ZYNK_BIN_PATH;
  process.env.ZYNK_ENV = "1";
  process.env.ZYNK_SOCKET_PATH = "test.sock";
  process.env.ZYNK_PANE_ID = "test:p1";
});

async function loadPlugin() {
  importCounter += 1;
  const { ZynkAgentStatePlugin } = await import(`./zynk-agent-state.js?test=${importCounter}`);
  return ZynkAgentStatePlugin();
}

function waitForNextRequest(): Promise<void> {
  return new Promise((resolve) => requestWaiters.push(resolve));
}

test("dual server entrypoint preserves V1 hooks without attributing V2 shared-server events", async () => {
  const module = await import(`./zynk-agent-state.js?entrypoint-test=${++importCounter}`);
  expect(module.default.server).toBe(module.ZynkAgentStatePlugin);
  expect(await module.default.setup({})).toBeUndefined();
  expect(requests).toHaveLength(0);
  const hooks = await module.default.server();
  await hooks["chat.message"]({ sessionID: "v1-root" });
  expect(requests).toHaveLength(1);
  expect(requests[0]).toMatchObject({
    method: "pane.report_agent",
    params: { agent_session_id: "v1-root", state: "working", source: "zynk:opencode" },
  });
});

test("ignores payload-less OpenCode events without an identity or lifecycle report", async () => {
  const plugin = await loadPlugin();
  await plugin.event({});
  expect(requests).toHaveLength(0);
});

test("only local run and Mini own server lifecycle, never a shared server or a TUI worker", async () => {
  for (const args of [
    ["run"], ["run", "--session", "existing"], ["--mini"], ["--mini", "--session", "existing"],
    ["--print-logs", "--log-level", "DEBUG", "run"], ["run", "--", "--attach"],
  ]) {
    process.argv = ["bun", "/$bunfs/root/src/index.js", ...args];
    expect((await loadPlugin()).event).toBeFunction();
  }
  for (const args of [
    [], ["--session", "existing"], ["serve"], ["web"], ["attach", "http://localhost:4096"],
    ["run", "--attach", "http://localhost:4096"], ["--mini", "--attach=http://localhost:4096"],
    ["serve", "--", "--mini"],
  ]) {
    process.argv = ["bun", "/$bunfs/root/src/index.js", ...args];
    expect(await loadPlugin()).toEqual({});
  }
  process.argv = ["bun", "/$bunfs/root/src/cli/tui/worker.js"];
  expect(await loadPlugin()).toEqual({});
  expect(requests).toHaveLength(0);
});

for (const integration of ["opencode", "kilo"]) {
  test(`${integration} uses PATH when the inherited helper image is absent`, async () => {
    const platform = Object.getOwnPropertyDescriptor(process, "platform")!;
    Object.defineProperty(process, "platform", { ...platform, value: "darwin" });
    process.env.ZYNK_BIN_PATH = "/nonexistent/zynk-removed-image";
    try {
      importCounter += 1;
      const path = integration === "opencode" ? "./zynk-agent-state.js" : "../kilo/zynk-agent-state.js";
      const { ZynkAgentStatePlugin } = await import(`${path}?fallback-test=${importCounter}`);
      const plugin = await ZynkAgentStatePlugin();
      await plugin["chat.message"]({ sessionID: "fallback-session" });
      expect(helperBinaries).toEqual(["zynk"]);
      expect(helperTimeouts).toEqual([500]);
    } finally {
      Object.defineProperty(process, "platform", platform);
    }
  });

  test(`${integration} retries a failed Darwin helper once without Unix fallback`, async () => {
    const platform = Object.getOwnPropertyDescriptor(process, "platform")!;
    Object.defineProperty(process, "platform", { ...platform, value: "darwin" });
    dropFirstHelper = true;
    try {
      importCounter += 1;
      const path = integration === "opencode" ? "./zynk-agent-state.js" : "../kilo/zynk-agent-state.js";
      const { ZynkAgentStatePlugin } = await import(`${path}?retry-test=${importCounter}`);
      const plugin = await ZynkAgentStatePlugin();
      await plugin["chat.message"]({ sessionID: "retry-session" });
      expect(helperTimeouts).toEqual([500, 1500]);
      expect(requests).toHaveLength(1);
      expect(requests[0]).toMatchObject({
        method: "pane.report_agent",
        params: { agent_session_id: "retry-session", state: "working" },
      });
    } finally {
      Object.defineProperty(process, "platform", platform);
    }
  });
}

test("stays disabled without the zynk socket environment", async () => {
  delete process.env.ZYNK_SOCKET_PATH;

  expect(await loadPlugin()).toEqual({});
  expect(requests).toEqual([]);
});

test("serializes lifecycle reports", async () => {
  autoAcknowledge = false;
  const plugin = await loadPlugin();
  const firstDispatched = waitForNextRequest();
  const working = plugin.event({
    event: {
      type: "session.status",
      properties: { sessionID: "root-session", status: { type: "busy" } },
    },
  });
  await firstDispatched;

  const secondDispatched = waitForNextRequest();
  const idle = plugin.event({
    event: {
      type: "session.status",
      properties: { sessionID: "root-session", status: { type: "idle" } },
    },
  });
  expect(clients).toHaveLength(1);

  clients[0]?.emit("data");
  await secondDispatched;
  expect(clients).toHaveLength(2);
  clients[1]?.emit("data");
  await Promise.all([working, idle]);

  expect(requests.map(requestState)).toEqual(["working", "idle"]);
  const sequences = requests.map(requestSeq);
  expect(sequences[0]).toEqual(expect.any(Number));
  expect(sequences[1]).toBe((sequences[0] as number) + 1);
});

test("suppresses redundant same-session updates", async () => {
  const plugin = await loadPlugin();

  await plugin.event({
    event: {
      type: "session.status",
      properties: { sessionID: "root-session", status: { type: "busy" } },
    },
  });
  await plugin.event({
    event: { type: "session.updated", properties: { sessionID: "root-session" } },
  });
  await plugin.event({
    event: { type: "session.updated", properties: { sessionID: "replacement-session" } },
  });

  expect(requests.map(requestMethod)).toEqual([
    "pane.report_agent",
    "pane.report_agent_session",
  ]);
  expect(requests.map(requestSessionID)).toEqual(["root-session", "replacement-session"]);
});

test("does not classify server activity in another root session as a selection", async () => {
  const plugin = await loadPlugin();

  await plugin["chat.message"]({ sessionID: "visible-session" });
  await plugin["chat.message"]({ sessionID: "attached-client-session" });

  expect(requests.map(requestMethod)).toEqual([
    "pane.report_agent",
    "pane.report_agent",
  ]);
  expect(requests.map(requestSessionID)).toEqual([
    "visible-session",
    "attached-client-session",
  ]);
});

test("does not classify server-global root creation as a local selection", async () => {
  const plugin = await loadPlugin();

  await plugin.event({
    event: { type: "session.created", properties: { sessionID: "attached-session" } },
  });
  await plugin.event({
    event: { type: "session.updated", properties: { sessionID: "attached-session" } },
  });
  await plugin["chat.message"]({ sessionID: "attached-session" });

  expect(requests.map(requestMethod)).toEqual(["pane.report_agent"]);
  expect(requests.map(requestSessionID)).toEqual(["attached-session"]);
});

test("reports retry status as working", async () => {
  const plugin = await loadPlugin();

  await plugin.event({
    event: {
      type: "session.status",
      properties: { sessionID: "root-session", status: { type: "retry" } },
    },
  });

  expect(requests.map(requestMethod)).toEqual(["pane.report_agent"]);
  expect(requests.map(requestState)).toEqual(["working"]);
  expect(requests.map(requestSessionID)).toEqual(["root-session"]);
});

test("reports child prompts under the owning root session", async () => {
  const plugin = await loadPlugin();

  await plugin.event({
    event: {
      type: "session.created",
      properties: {
        sessionID: "child-session",
        info: { id: "child-session", parentID: "root-session" },
      },
    },
  });

  for (const type of ["permission.asked", "question.asked"]) {
    await plugin.event({ event: { type, properties: { sessionID: "child-session" } } });
  }
  for (const type of ["permission.replied", "question.replied", "question.rejected"]) {
    await plugin.event({ event: { type, properties: { sessionID: "child-session" } } });
  }

  expect(requests.map(requestState)).toEqual([
    "blocked",
    "blocked",
    "working",
    "working",
    "working",
  ]);
  expect(requests.map(requestSessionID)).toEqual([
    "root-session",
    "root-session",
    "root-session",
    "root-session",
    "root-session",
  ]);
});

test("reports a nested child's prompt under its root", async () => {
  const plugin = await loadPlugin();

  await plugin.event({
    event: {
      type: "session.created",
      properties: {
        sessionID: "child-session",
        info: { id: "child-session", parentID: "root-session" },
      },
    },
  });
  await plugin.event({
    event: {
      type: "session.created",
      properties: {
        sessionID: "grandchild-session",
        info: { id: "grandchild-session", parentID: "child-session" },
      },
    },
  });

  await plugin.event({
    event: { type: "permission.asked", properties: { sessionID: "grandchild-session" } },
  });

  expect(requests.map(requestState)).toEqual(["blocked"]);
  expect(requests.map(requestSessionID)).toEqual(["root-session"]);
});

test("does not attribute another root's child prompt to the last reported root", async () => {
  const plugin = await loadPlugin();

  await plugin.event({
    event: {
      type: "session.status",
      properties: { sessionID: "root-session", status: { type: "idle" } },
    },
  });
  await plugin.event({
    event: {
      type: "session.created",
      properties: {
        sessionID: "foreign-child",
        info: { id: "foreign-child", parentID: "other-root" },
      },
    },
  });

  await plugin.event({
    event: { type: "permission.asked", properties: { sessionID: "foreign-child" } },
  });

  expect(requests.map(requestState)).toEqual(["idle", "blocked"]);
  expect(requests.map(requestSessionID)).toEqual(["root-session", "other-root"]);
});

test("sends nothing for a child whose ancestry is cyclic", async () => {
  const plugin = await loadPlugin();

  await plugin.event({
    event: {
      type: "session.created",
      properties: {
        sessionID: "cycle-a",
        info: { id: "cycle-a", parentID: "cycle-b" },
      },
    },
  });
  await plugin.event({
    event: {
      type: "session.created",
      properties: {
        sessionID: "cycle-b",
        info: { id: "cycle-b", parentID: "cycle-a" },
      },
    },
  });

  await plugin.event({
    event: { type: "permission.asked", properties: { sessionID: "cycle-a" } },
  });

  expect(requests).toEqual([]);
});

function requestMethod(request: unknown): unknown {
  return isRecord(request) ? request.method : undefined;
}

function requestState(request: unknown): unknown {
  return requestParam(request, "state");
}

function requestSeq(request: unknown): unknown {
  return requestParam(request, "seq");
}

function requestSessionID(request: unknown): unknown {
  return requestParam(request, "agent_session_id");
}

function requestParam(request: unknown, name: string): unknown {
  if (!isRecord(request) || !isRecord(request.params)) {
    return undefined;
  }
  return request.params[name];
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}
