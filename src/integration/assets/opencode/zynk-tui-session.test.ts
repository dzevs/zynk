// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
import { afterEach, beforeEach, expect, mock, test } from "bun:test";
import { mockAuthorityHelperThroughSocketSink } from "../authority.mock";
import { copyFileSync, mkdirSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const requests: unknown[] = [];
const activeDisposers: Array<() => void> = [];
const requestWaiters: Array<() => void> = [];
const stateWaiters: Array<() => void> = [];
let importCounter = 0;
let holdConnections = false;
let failConnections = false;
const connections: Array<() => void> = [];

mock.module("node:net", () => ({
  default: {
    createConnection(_path: string, onConnect: () => void) {
      const handlers = new Map<string, (error?: Error) => void>();
      let helperTimeout: ReturnType<typeof setTimeout> | undefined;
      const client = {
        destroyed: false,
        write(input: string) {
          if (client.destroyed) return;
          const request = JSON.parse(input.trim());
          requests.push(request);
          if (isRecord(request) && isRecord(request.params) && request.params.state !== undefined) {
            stateWaiters.shift()?.();
          }
          requestWaiters.shift()?.();
          queueMicrotask(() => client.emit("data"));
        },
        setTimeout(timeoutMs: number, handler: () => void) {
          if (!client.destroyed) helperTimeout = setTimeout(handler, timeoutMs);
        },
        on(event: string, handler: (error?: Error) => void) {
          handlers.set(event, handler);
        },
        destroy() {
          client.destroyed = true;
          clearTimeout(helperTimeout);
        },
        emit(event: string) {
          handlers.get(event)?.(event === "error" ? new Error("simulated connect failure") : undefined);
        },
      };
      if (holdConnections) connections.push(onConnect);
      else if (failConnections) queueMicrotask(() => client.emit("error"));
      else queueMicrotask(onConnect);
      return client;
    },
  },
}));

mockAuthorityHelperThroughSocketSink();

beforeEach(() => {
  requests.length = 0;
  requestWaiters.length = 0;
  stateWaiters.length = 0;
  holdConnections = false;
  failConnections = false;
  connections.length = 0;
  process.env.ZYNK_ENV = "1";
  process.env.ZYNK_SOCKET_PATH = "test.sock";
  process.env.ZYNK_PANE_ID = "test:p1";
});

afterEach(() => {
  for (const dispose of activeDisposers.splice(0)) {
    dispose();
  }
});

async function loadPlugin() {
  importCounter += 1;
  const module = await import(`./zynk-tui-session.js?test=${importCounter}`);
  return module.default;
}

function fakeApi() {
  const sessions = new Map<string, { id: string; parentID?: string }>();
  const statuses: Record<string, { type: string }> = {};
  const permissions: Array<{ id: string; sessionID: string; tool?: { messageID: string; callID: string } }> = [];
  const questions: typeof permissions = [];
  const messages = new Map<string, { info?: { error?: { name: string } }; parts: Array<object> }>();
  const listeners = new Map<string, Set<(event: object) => void>>();
  const calls: string[] = [];
  let current: { name: string; params?: { sessionID: string } } = { name: "home" };
  let dispose: (() => void) | undefined;
  activeDisposers.push(() => dispose?.());

  return {
    statuses, permissions, questions, messages, listeners, calls,
    emit(type: string, properties: object) {
      for (const receive of listeners.get(type) ?? []) receive({ type, properties });
    },
    api: {
      client: {
        session: {
          async get({ sessionID }: { sessionID: string }) {
            calls.push(`get:${sessionID}`);
            const data = sessions.get(sessionID);
            if (!data) throw new Error("session not found");
            return { data };
          },
          async status() { calls.push("status"); return { data: { ...statuses } }; },
          async message({ messageID }: { sessionID: string; messageID: string }) {
            calls.push(`message:${messageID}`);
            const data = messages.get(messageID);
            if (!data) throw new Error("message unavailable");
            return { data };
          },
        },
        permission: { async list() { return { data: [...permissions] }; } },
        question: { async list() { return { data: [...questions] }; } },
      },
      event: {
        on(type: string, receive: (event: object) => void) {
          if (!listeners.has(type)) listeners.set(type, new Set());
          listeners.get(type)!.add(receive);
          return () => listeners.get(type)!.delete(receive);
        },
      },
      route: {
        get current() {
          return current;
        },
      },
      state: {
        session: {
          get(sessionID: string) {
            return sessions.get(sessionID);
          },
        },
      },
      lifecycle: {
        onDispose(handler: () => void) {
          dispose = handler;
          return () => {};
        },
      },
    },
    addSession(session: { id: string; parentID?: string }) {
      sessions.set(session.id, session);
    },
    select(sessionID: string) {
      current = { name: "session", params: { sessionID } };
    },
    home() { current = { name: "home" }; },
    dispose() {
      dispose?.();
    },
  };
}

function waitForNextRequest(): Promise<void> {
  return new Promise((resolve) => requestWaiters.push(resolve));
}

function waitForStateReport(): Promise<void> {
  return new Promise((resolve) => stateWaiters.push(resolve));
}

async function loadV2Entrypoint() {
  const root = mkdtempSync(join(tmpdir(), "zynk-opencode-v2-"));
  try {
    const plugin = join(root, "zynk-opencode");
    mkdirSync(plugin);
    copyFileSync(fileURLToPath(new URL("./zynk-tui-session.js", import.meta.url)), join(root, "zynk-tui-session.js"));
    const wrapper = join(plugin, "tui.js");
    copyFileSync(fileURLToPath(new URL("./tui.js", import.meta.url)), wrapper);
    return (await import(wrapper)).default;
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}

test("bundled V2 directory entrypoint loads the actual shared TUI asset", async () => {
  const entry = await loadV2Entrypoint();
  expect(entry.id).toBe("zynk.opencode.session-selection");
  expect(entry.tui).toBeFunction();
  expect(entry.setup).toBeFunction();
});

test("reports a root session when only the local route changes", async () => {
  const plugin = await loadPlugin();
  const tui = fakeApi();
  tui.addSession({ id: "session-a" });
  await plugin.tui(tui.api);

  const dispatched = waitForNextRequest();
  tui.select("session-a");
  await dispatched;

  expect(requests).toHaveLength(1);
  expect(requestParam(requests[0], "agent_session_id")).toBe("session-a");
  expect(requestParam(requests[0], "session_start_source")).toBe("select");
  expect(requestParam(requests[0], "seq")).toBeUndefined();
});

test("retries an initial selection while Zynk detects the process", async () => {
  const plugin = await loadPlugin();
  const tui = fakeApi();
  tui.addSession({ id: "session-a" });
  tui.select("session-a");

  await plugin.tui(tui.api);
  await new Promise((resolve) => setTimeout(resolve, 125));

  const selections = requests.filter((request) => requestParam(request, "state") === undefined);
  expect(selections.length).toBeGreaterThanOrEqual(2);
  expect(selections.every((request) => requestParam(request, "agent_session_id") === "session-a")).toBe(true);
});

test("does not report root sessions not selected by this TUI", async () => {
  const plugin = await loadPlugin();
  const tui = fakeApi();
  tui.addSession({ id: "session-a" });
  tui.addSession({ id: "session-b" });
  tui.select("session-a");
  await plugin.tui(tui.api);

  await new Promise((resolve) => setTimeout(resolve, 125));

  expect(requests.length).toBeGreaterThan(0);
  expect(requests.every((request) => requestParam(request, "agent_session_id") === "session-a")).toBe(
    true,
  );
});

test("does not replace the root session with a selected child session", async () => {
  const plugin = await loadPlugin();
  const tui = fakeApi();
  tui.addSession({ id: "root-session" });
  tui.addSession({ id: "child-session", parentID: "root-session" });
  tui.select("root-session");
  await plugin.tui(tui.api);
  await flushReports();

  tui.select("child-session");
  await new Promise((resolve) => setTimeout(resolve, 125));

  expect(requests.length).toBeGreaterThan(0);
  expect(requests.every((r) => requestParam(r, "agent_session_id") === "root-session")).toBe(true);
});

test("stops route polling when the TUI plugin is disposed", async () => {
  const plugin = await loadPlugin();
  const tui = fakeApi();
  tui.addSession({ id: "session-a" });
  await plugin.tui(tui.api);
  tui.dispose();
  tui.select("session-a");

  await new Promise((resolve) => setTimeout(resolve, 125));

  expect(requests).toHaveLength(0);
});

function requestParam(request: unknown, name: string): unknown {
  if (!isRecord(request) || !isRecord(request.params)) {
    return undefined;
  }
  return request.params[name];
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

function v2Api() {
  const sessions = new Map([
    ["a", { id: "a" }],
    ["b", { id: "b" }],
    ["child", { id: "child", parentID: "a" }],
  ]);
  let route = { type: "session", sessionID: "a" };
  const listeners = new Set<(event: unknown) => void>();
  const permissions = new Map<string, Array<{ id: string }> | undefined>();
  const forms = new Map<string, Array<{ id: string }> | undefined>();
  return {
    api: {
      ui: { router: { current: () => route } },
      data: {
        session: {
          get: (id: string) => sessions.get(id),
          list: () => [...sessions.values()],
          family: (_id: string) => [...sessions.keys()],
          status: (_id: string) => "idle",
          permission: { list: (id: string) => permissions.get(id) },
          form: { list: (id: string) => forms.get(id) },
        },
        listen: (handler: (event: unknown) => void) => {
          listeners.add(handler);
          return () => listeners.delete(handler);
        },
      },
    },
    select(sessionID: string) { route = { type: "session", sessionID }; },
    home() { route = { type: "home", sessionID: "" }; },
    emit(type: string, data?: object) {
      for (const listener of listeners) listener({ details: { type, data } });
    },
    listeners,
    sessions,
    permissions,
    forms,
  };
}

const flushReports = () => new Promise<void>((resolve) => setImmediate(resolve));
const states = () => requests.filter((r) => requestParam(r, "state") !== undefined)
  .map((r) => requestParam(r, "state"));

function indexedV2Api() {
  const tui = v2Api();
  tui.sessions.clear();
  const families = new Map<string, string[]>();
  const statuses = new Map<string, string>();
  // OpenCode 43469a32 client/data.ts resolveRoot/registerSession: an orphan
  // is indexed under its missing parent, not under a guessed complete family.
  function resolveRoot(sessionID: string) {
    let current = sessionID;
    let parentID = tui.sessions.get(sessionID)?.parentID;
    const seen = new Set([sessionID]);
    while (parentID) {
      if (seen.has(parentID)) break;
      seen.add(parentID);
      current = parentID;
      parentID = tui.sessions.get(parentID)?.parentID;
    }
    return current;
  }
  function remember(info: { id: string; parentID?: string }) {
    tui.sessions.set(info.id, info);
    const root = resolveRoot(info.id);
    const members = families.get(root) ?? [];
    if (info.id !== root && families.has(info.id)) {
      for (const member of families.get(info.id)!) if (!members.includes(member)) members.push(member);
      families.delete(info.id);
    }
    if (!members.includes(info.id)) members.push(info.id);
    families.set(root, members);
  }
  tui.api.data.session.family = (id: string) => families.get(resolveRoot(id)) ?? [];
  tui.api.data.session.status = (id: string) => statuses.get(id) ?? "idle";
  return { ...tui, remember, statuses, resolveRoot };
}

test("R5 V2 partial host families cannot finish while an orphan is running", async () => {
  const tui = indexedV2Api();
  tui.remember({ id: "R" });
  tui.remember({ id: "C", parentID: "R" });
  tui.remember({ id: "foreign" });
  tui.statuses.set("foreign", "running");
  tui.select("R");
  const dispose = (await loadV2Entrypoint()).setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  expect(states().at(-1)).toBe("idle");
  tui.statuses.set("R", "running");
  tui.emit("session.execution.started", { sessionID: "R" });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  // Reconnect syncs H itself; G's info is still absent in the real host index.
  tui.remember({ id: "H", parentID: "G" });
  tui.statuses.set("H", "running");
  expect(tui.resolveRoot("H")).toBe("G");
  expect(tui.api.data.session.family("R")).toEqual(["R", "C"]);
  expect(tui.api.data.session.family("H")).toEqual(["H"]);
  tui.statuses.set("R", "idle");
  tui.emit("session.execution.succeeded", { sessionID: "R" });
  await flushReports();
  expect(states().at(-1)).toBe("unknown");
  tui.permissions.set("C", [{ id: "known-blocker" }]);
  tui.emit("session.updated", { sessionID: "C" });
  await flushReports();
  expect(states().at(-1)).toBe("blocked");
  tui.permissions.set("C", []);
  tui.remember({ id: "G", parentID: "C" });
  expect(tui.resolveRoot("H")).toBe("R");
  expect(tui.api.data.session.family("R")).toContain("H");
  tui.emit("session.updated", { sessionID: "G" });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  tui.statuses.set("H", "idle");
  tui.emit("session.execution.succeeded", { sessionID: "H" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
  expect(requests.every((r) => requestParam(r, "agent_session_id") === "R")).toBe(true);
});

test("R5 V2 unresolved execution events stay unknown across a lagging cache", async () => {
  const tui = indexedV2Api();
  tui.remember({ id: "R" });
  tui.select("R");
  const dispose = (await loadV2Entrypoint()).setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  tui.remember({ id: "H", parentID: "G" });
  tui.emit("session.execution.started", { sessionID: "H" });
  await flushReports();
  expect(states().at(-1)).toBe("unknown");
  tui.statuses.set("H", "running");
  tui.remember({ id: "G", parentID: "R" });
  tui.emit("session.updated", { sessionID: "G" });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  tui.statuses.set("H", "idle");
  tui.emit("session.execution.interrupted", { sessionID: "H" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
});

test("R5 V2 resolving an orphan under a foreign root never claims its work", async () => {
  const tui = indexedV2Api();
  tui.remember({ id: "R" });
  tui.remember({ id: "F" });
  tui.remember({ id: "H", parentID: "G" });
  tui.statuses.set("H", "running");
  tui.select("R");
  const dispose = (await loadV2Entrypoint()).setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  expect(states().at(-1)).toBe("unknown");
  tui.remember({ id: "G", parentID: "F" });
  tui.emit("session.updated", { sessionID: "G" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
  tui.emit("session.execution.started", { sessionID: "H" });
  await flushReports();
  expect(states()).not.toContain("working");
  expect(requests.every((r) => requestParam(r, "agent_session_id") === "R")).toBe(true);
});

test("R5 V2 partial-family catalog overflow cannot fabricate idle", async () => {
  const tui = indexedV2Api();
  tui.remember({ id: "R" });
  for (let index = 0; index < 1024; index++) tui.remember({ id: `foreign-${index}` });
  tui.remember({ id: "H", parentID: "missing" });
  tui.statuses.set("H", "running");
  tui.select("R");
  const dispose = (await loadV2Entrypoint()).setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  expect(states().at(-1)).toBe("unknown");
});

test.each(["forward", "reverse", "rotated"])("R5 V2 idle history and foreign roots do not consume activity capacity (%s)", async (order) => {
  const tui = indexedV2Api();
  tui.remember({ id: "R" });
  for (let index = 0; index < 1100; index++) {
    tui.remember({ id: `settled-${index}`, parentID: "R" });
    tui.remember({ id: `foreign-${index}` });
  }
  tui.api.data.session.list = () => {
    const items = [...tui.sessions.values()];
    if (order === "reverse") return items.reverse();
    if (order === "rotated") {
      const pivot = Math.floor(items.length / 2);
      return [...items.slice(pivot), ...items.slice(0, pivot)];
    }
    return items;
  };
  tui.select("R");
  const dispose = (await loadV2Entrypoint()).setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  expect(states().at(-1)).toBe("idle");
  tui.remember({ id: "H", parentID: "missing" });
  tui.statuses.set("H", "running");
  tui.emit("session.updated", { sessionID: "H" });
  await flushReports();
  expect(states().at(-1)).toBe("unknown");
  tui.statuses.set("H", "idle");
  tui.emit("session.execution.succeeded", { sessionID: "H" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
  for (let index = 0; index < 1100; index++) tui.statuses.set(`foreign-${index}`, "running");
  tui.emit("session.updated", { sessionID: "foreign-0" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
  expect(requests.every((r) => requestParam(r, "agent_session_id") === "R")).toBe(true);
});

function familyApi() {
  const tui = fakeApi();
  tui.addSession({ id: "root" });
  tui.addSession({ id: "child", parentID: "root" });
  tui.addSession({ id: "sibling", parentID: "root" });
  tui.addSession({ id: "grandchild", parentID: "child" });
  tui.addSession({ id: "other" });
  tui.select("root");
  return tui;
}

test("V1 hydrates active descendants and keeps working until the whole family settles", async () => {
  const tui = familyApi();
  tui.statuses.child = { type: "busy" };
  tui.statuses.grandchild = { type: "retry" };
  tui.statuses.other = { type: "busy" };
  await (await loadPlugin()).tui(tui.api);
  await flushReports();
  expect(states().at(-1)).toBe("working");
  tui.emit("session.status", { sessionID: "child", status: { type: "idle" } });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  tui.emit("session.status", { sessionID: "grandchild", status: { type: "idle" } });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
  expect(requests.every((r) => requestParam(r, "agent_session_id") === "root")).toBe(true);
});

test("V1 retains sibling blockers and cancellation does not finish an active parent", async () => {
  const tui = familyApi();
  tui.statuses.root = { type: "busy" };
  await (await loadPlugin()).tui(tui.api);
  await flushReports();
  tui.emit("permission.asked", { id: "p", sessionID: "child" });
  tui.emit("question.asked", { id: "q", sessionID: "sibling", tool: { messageID: "m", callID: "call" } });
  await flushReports();
  expect(states().at(-1)).toBe("blocked");
  tui.emit("permission.replied", { requestID: "p", sessionID: "child" });
  await flushReports();
  expect(states().at(-1)).toBe("blocked");
  tui.emit("session.idle", { sessionID: "sibling" });
  await flushReports();
  expect(states().at(-1)).toBe("blocked");
  tui.emit("message.part.updated", { part: {
    type: "tool", sessionID: "sibling", messageID: "m", callID: "call", state: { status: "error" },
  } });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  tui.emit("session.idle", { sessionID: "root" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
});

test("V1 hydration rejects aborted tool requests even if their session is busy again", async () => {
  for (const kind of ["permissions", "questions"] as const) {
    const tui = familyApi();
    tui.statuses.child = { type: "busy" };
    tui[kind].push({ id: "stale", sessionID: "child", tool: { messageID: "m", callID: "call" } });
    tui.messages.set("m", { info: { error: { name: "MessageAbortedError" } }, parts: [
      { type: "tool", callID: "call", state: { status: "error" } },
    ] });
    await (await loadPlugin()).tui(tui.api);
    await flushReports();
    expect(states().at(-1)).toBe("working");
    tui.dispose();
  }
});

test("V1 validates pending tools instead of assuming an idle owner has no requests", async () => {
  const tui = familyApi();
  tui.permissions.push({ id: "pending", sessionID: "child", tool: { messageID: "m", callID: "call" } });
  tui.messages.set("m", { parts: [{ type: "tool", callID: "call", state: { status: "running" } }] });
  await (await loadPlugin()).tui(tui.api);
  await flushReports();
  expect(states().at(-1)).toBe("blocked");
  tui.emit("message.part.updated", { part: {
    type: "tool", sessionID: "child", messageID: "m", callID: "call", state: { status: "error" },
  } });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
});

test("V1 replays completion and replies over a late initial snapshot", async () => {
  const tui = familyApi();
  let resolveStatus!: (result: { data: Record<string, { type: string }> }) => void;
  tui.api.client.session.status = () => new Promise((resolve) => { resolveStatus = resolve; });
  tui.permissions.push({ id: "p", sessionID: "child" });
  await (await loadPlugin()).tui(tui.api);
  await flushReports();
  expect(states()).not.toContain("idle");
  tui.emit("session.idle", { sessionID: "child" });
  tui.emit("permission.replied", { sessionID: "child", requestID: "p" });
  resolveStatus({ data: { child: { type: "busy" } } });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
});

test("V1 retains replies received between failed hydration and its retry", async () => {
  const tui = familyApi();
  tui.permissions.push({ id: "p", sessionID: "child" });
  const status = tui.api.client.session.status;
  tui.api.client.session.status = async () => {
    tui.api.client.session.status = status;
    throw new Error("temporarily unavailable");
  };
  await (await loadPlugin()).tui(tui.api);
  await flushReports();
  tui.emit("permission.replied", { sessionID: "child", requestID: "p" });
  await new Promise((resolve) => setTimeout(resolve, 650));
  expect(states().at(-1)).toBe("idle");
  expect(states()).not.toContain("blocked");
});


test("R3 V1 journal overflow stays unknown across late stale hydration", async () => {
  const tui = familyApi();
  tui.permissions.push({ id: "cancelled", sessionID: "child" });
  let release!: (result: { data: object }) => void;
  tui.api.client.session.status = () => new Promise((resolve) => { release = resolve; });
  await (await loadPlugin()).tui(tui.api);
  await flushReports();
  tui.emit("session.status", { sessionID: "root", status: { type: "busy" } });
  tui.emit("permission.replied", { sessionID: "child", requestID: "cancelled" });
  tui.emit("session.deleted", { info: { id: "child", parentID: "root" } });
  for (let index = 0; index < 1100; index++) {
    tui.emit("session.status", { sessionID: "root", status: { type: "busy" } });
  }
  await flushReports();
  expect(states().at(-1)).toBe("unknown");
  const before = states().length;
  release({ data: { root: { type: "idle" }, child: { type: "busy" } } });
  await flushReports();
  expect(states().at(-1)).toBe("unknown");
  expect(states().slice(before).every((state) => state === "unknown")).toBe(true);
});

test("R3 V1 repeated hydration failures retain reply and delete tombstones", async () => {
  const tui = familyApi();
  tui.permissions.push({ id: "cancelled", sessionID: "child" });
  let fail = true;
  tui.api.client.session.status = async () => {
    tui.calls.push("status");
    if (fail) throw new Error("owned diagnostic unavailable");
    return { data: { root: { type: "idle" }, child: { type: "busy" } } };
  };
  await (await loadPlugin()).tui(tui.api);
  await flushReports();
  tui.emit("session.status", { sessionID: "root", status: { type: "busy" } });
  tui.emit("permission.replied", { sessionID: "child", requestID: "cancelled" });
  tui.emit("session.deleted", { info: { id: "child", parentID: "root" } });
  for (let round = 0; round < 2; round++) {
    for (let index = 0; index < 32; index++) {
      tui.emit("session.status", { sessionID: "root", status: { type: "busy" } });
    }
    await new Promise((resolve) => setTimeout(resolve, 650));
    expect(states().at(-1)).toBe("working");
  }
  expect(tui.calls.filter((call) => call === "status").length).toBeGreaterThanOrEqual(3);
  fail = false;
  tui.emit("session.idle", { sessionID: "root" });
  await new Promise((resolve) => setTimeout(resolve, 650));
  expect(states().at(-1)).toBe("idle");
  expect(states()).not.toContain("blocked");
});

test("R3 V1 bounded journal refuses oversized decision facts and ignores missing data", async () => {
  const tui = familyApi();
  let release!: (result: { data: object }) => void;
  tui.api.client.session.status = () => new Promise((resolve) => { release = resolve; });
  await (await loadPlugin()).tui(tui.api);
  await flushReports();
  for (const receive of tui.listeners.get("session.status") ?? []) {
    expect(() => receive({ type: "session.status" })).not.toThrow();
  }
  tui.emit("session.status", { sessionID: "x".repeat(513), status: { type: "busy" } });
  await flushReports();
  expect(states().at(-1)).toBe("unknown");
  release({ data: {} });
  await flushReports();
  expect(states().at(-1)).toBe("unknown");
});

test("V1 deleted sessions cannot return through a late hydration snapshot", async () => {
  const tui = familyApi();
  let resolveStatus!: (result: { data: Record<string, { type: string }> }) => void;
  tui.api.client.session.status = () => new Promise((resolve) => { resolveStatus = resolve; });
  tui.permissions.push({ id: "p", sessionID: "child" });
  await (await loadPlugin()).tui(tui.api);
  await flushReports();
  tui.emit("session.deleted", { info: { id: "child", parentID: "root" } });
  resolveStatus({ data: { child: { type: "busy" } } });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
});

test("V1 ignores stale hydration across A/B/A route changes and disposal", async () => {
  const tui = familyApi();
  let resolveOld!: (result: { data: Record<string, { type: string }> }) => void;
  const status = tui.api.client.session.status;
  tui.api.client.session.status = () => {
    tui.api.client.session.status = status;
    return new Promise((resolve) => { resolveOld = resolve; });
  };
  await (await loadPlugin()).tui(tui.api);
  tui.select("other");
  tui.emit("session.updated", { info: { id: "other" } });
  await flushReports();
  tui.select("root");
  tui.emit("session.updated", { info: { id: "root" } });
  await flushReports();
  requests.length = 0;
  resolveOld({ data: { root: { type: "busy" } } });
  await flushReports();
  expect(states()).not.toContain("working");
  tui.dispose();
  expect([...tui.listeners.values()].every((set) => set.size === 0)).toBe(true);
});

test("V1 a directly attached child owns its descendants, not its parent or siblings", async () => {
  const tui = familyApi();
  tui.select("child");
  tui.statuses.root = { type: "busy" };
  tui.statuses.sibling = { type: "busy" };
  await (await loadPlugin()).tui(tui.api);
  await flushReports();
  expect(states().at(-1)).toBe("idle");
  tui.emit("session.status", { sessionID: "grandchild", status: { type: "busy" } });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  tui.select("grandchild");
  tui.emit("session.updated", { info: { id: "grandchild", parentID: "child" } });
  await flushReports();
  expect(requests.every((r) => requestParam(r, "agent_session_id") === "child")).toBe(true);
});

test("V1 a terminal tool event during hydration cannot revive a cancelled blocker", async () => {
  const tui = familyApi();
  tui.questions.push({ id: "q", sessionID: "child", tool: { messageID: "m", callID: "call" } });
  let resolveMessage!: (result: { data: { parts: Array<object> } }) => void;
  tui.api.client.session.message = () => new Promise((resolve) => { resolveMessage = resolve; });
  await (await loadPlugin()).tui(tui.api);
  await flushReports();
  tui.emit("message.part.updated", { part: {
    type: "tool", sessionID: "child", messageID: "m", callID: "call", state: { status: "error" },
  } });
  resolveMessage({ data: { parts: [{ type: "tool", callID: "call", state: { status: "running" } }] } });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
});

test("V1 unknown tool evidence remains blocked and retries failed message reads", async () => {
  const tui = familyApi();
  tui.permissions.push({ id: "p", sessionID: "child", tool: { messageID: "m", callID: "call" } });
  await (await loadPlugin()).tui(tui.api);
  await flushReports();
  expect(states().at(-1)).toBe("blocked");
  tui.messages.set("m", { parts: [{ type: "tool", callID: "call", state: { status: "error" } }] });
  await new Promise((resolve) => setTimeout(resolve, 650));
  expect(states().at(-1)).toBe("idle");
});

test("V1 request validation matches the exact tool and deduplicates message reads", async () => {
  const tui = familyApi();
  tui.permissions.push({ id: "p", sessionID: "child", tool: { messageID: "m", callID: "running" } });
  tui.questions.push({ id: "q", sessionID: "child", tool: { messageID: "m", callID: "finished" } });
  tui.messages.set("m", { parts: [
    { type: "tool", callID: "running", state: { status: "running" } },
    { type: "tool", callID: "finished", state: { status: "completed" } },
  ] });
  await (await loadPlugin()).tui(tui.api);
  await flushReports();
  expect(states().at(-1)).toBe("blocked");
  expect(tui.calls.filter((call) => call === "message:m")).toHaveLength(1);
  tui.emit("permission.replied", { sessionID: "child", requestID: "p" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
});

test("V1 reselecting an aborted request does not resurrect it or poll completed tools", async () => {
  const tui = familyApi();
  tui.permissions.push({ id: "p", sessionID: "child", tool: { messageID: "m", callID: "call" } });
  tui.messages.set("m", { parts: [{ type: "tool", callID: "call", state: { status: "error" } }] });
  await (await loadPlugin()).tui(tui.api);
  await flushReports();
  tui.select("other");
  tui.emit("session.updated", { info: { id: "other" } });
  await flushReports();
  tui.select("root");
  tui.emit("session.updated", { info: { id: "root" } });
  await flushReports();
  expect(states()).not.toContain("blocked");
  const reads = tui.calls.length;
  await new Promise((resolve) => setTimeout(resolve, 650));
  expect(tui.calls).toHaveLength(reads);
});

test("V1 home and selected-session deletion settle authority and retry a dropped idle report", async () => {
  for (const action of ["home", "delete"]) {
    const tui = familyApi();
    tui.statuses.root = { type: "busy" };
    await (await loadPlugin()).tui(tui.api);
    await flushReports();
    expect(states().at(-1)).toBe("working");
    failConnections = true;
    if (action === "home") {
      tui.home();
      tui.emit("session.updated", { info: { id: "root" } });
    } else tui.emit("session.deleted", { info: { id: "root" } });
    await flushReports();
    failConnections = false;
    await new Promise((resolve) => setTimeout(resolve, 650));
    expect(states().at(-1)).toBe("idle");
    tui.dispose();
  }
});

test("V1 a delayed home settlement cannot overwrite the next selected session", async () => {
  const tui = familyApi();
  tui.statuses.root = { type: "busy" };
  await (await loadPlugin()).tui(tui.api);
  await flushReports();
  requests.length = 0;
  holdConnections = true;
  tui.home();
  tui.emit("session.updated", { info: { id: "root" } });
  await flushReports();
  expect(connections.length).toBeGreaterThan(0);
  tui.select("other");
  tui.emit("session.updated", { info: { id: "other" } });
  holdConnections = false;
  for (const connect of connections.splice(0)) connect();
  await flushReports();
  expect(requests.length).toBeGreaterThan(0);
  expect(requests.every((r) => requestParam(r, "agent_session_id") === "other")).toBe(true);
  expect(states().at(-1)).toBe("idle");
});

test("V2 ignores events without data", async () => {
  const plugin = await loadPlugin();
  const tui = v2Api();
  expect(plugin.setup).toBeFunction();
  const dispose = await plugin.setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  requests.length = 0;
  expect(() => tui.emit("legacy.event")).not.toThrow();
  tui.emit("session.execution.started", { sessionID: "a" });
  await flushReports();
  expect(states()).toEqual(["working"]);
});

test("V2 shipped entrypoint keeps each directly attached subtree pane-local", async () => {
  const entry = await loadV2Entrypoint();
  for (const attached of ["a", "child"]) {
    requests.length = 0;
    const tui = v2Api();
    tui.sessions.set("grandchild", { id: "grandchild", parentID: "child" });
    tui.sessions.set("sibling", { id: "sibling", parentID: "a" });
    tui.select(attached);
    const dispose = entry.setup(tui.api);
    activeDisposers.push(dispose);
    await flushReports();
    expect(requests.length).toBeGreaterThan(0);
    expect(requests.every((r) => requestParam(r, "agent_session_id") === attached)).toBe(true);
    tui.emit("permission.asked", { sessionID: "sibling", id: "sibling" });
    await flushReports();
    expect(states().at(-1)).toBe(attached === "a" ? "blocked" : "idle");
    tui.emit("permission.replied", { sessionID: "sibling", requestID: "sibling" });
    tui.emit("permission.asked", { sessionID: "grandchild", id: "descendant" });
    await flushReports();
    expect(states().at(-1)).toBe("blocked");
    tui.select("grandchild");
    tui.emit("session.updated", { sessionID: "grandchild" });
    await flushReports();
    expect(requests.every((r) => requestParam(r, "agent_session_id") === attached)).toBe(true);
    requests.length = 0;
    tui.select("b");
    tui.emit("session.updated", { sessionID: "b" });
    await flushReports();
    expect(requests.length).toBeGreaterThan(0);
    expect(requests.every((r) => requestParam(r, "agent_session_id") === "b")).toBe(true);
    expect(states().at(-1)).toBe("idle");
    dispose();
  }
});


test("R3 V2 child-only execution keeps the pane working", async () => {
  const tui = v2Api();
  const dispose = (await loadV2Entrypoint()).setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  requests.length = 0;
  tui.emit("session.execution.started", { sessionID: "child" });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  tui.emit("session.execution.succeeded", { sessionID: "child" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
});

test("R3 V2 root completion waits for every executing descendant", async () => {
  const tui = v2Api();
  tui.sessions.set("grandchild", { id: "grandchild", parentID: "child" });
  const dispose = (await loadV2Entrypoint()).setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  tui.emit("session.execution.started", { sessionID: "a" });
  tui.emit("session.execution.started", { sessionID: "child" });
  tui.emit("session.execution.started", { sessionID: "grandchild" });
  tui.emit("session.execution.succeeded", { sessionID: "a" });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  tui.emit("session.execution.interrupted", { sessionID: "child" });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  tui.emit("session.execution.succeeded", { sessionID: "grandchild" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
});

test("R3 V2 descendant completion and blockers aggregate without foreign-root work", async () => {
  const tui = v2Api();
  const dispose = (await loadV2Entrypoint()).setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  tui.emit("session.execution.started", { sessionID: "b" });
  tui.emit("session.execution.started", { sessionID: "child" });
  tui.emit("permission.asked", { sessionID: "child", id: "permission" });
  await flushReports();
  expect(states().at(-1)).toBe("blocked");
  tui.emit("permission.replied", { sessionID: "child", requestID: "permission" });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  tui.emit("session.execution.failed", { sessionID: "child" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
  tui.emit("session.execution.started", { sessionID: "child" });
  tui.emit("session.execution.succeeded", { sessionID: "child" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
});

test("R3 V2 hydrates running descendants and reconciles event/cache ordering", async () => {
  const tui = v2Api();
  const cache = new Map([["a", "idle"], ["child", "running"], ["b", "running"]]);
  tui.api.data.session.status = (id: string) => cache.get(id);
  const dispose = (await loadV2Entrypoint()).setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  expect(states().at(-1)).toBe("working");
  tui.emit("session.execution.succeeded", { sessionID: "child" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
  cache.set("child", "idle");
  tui.emit("session.updated", { sessionID: "child" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
});

test("R3 V2 bounds pending execution deltas without fabricating completion", async () => {
  const tui = v2Api();
  const dispose = (await loadV2Entrypoint()).setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  for (let index = 0; index < 1025; index++) {
    const id = `worker-${index}`;
    tui.sessions.set(id, { id, parentID: "a" });
    tui.emit("session.execution.started", { sessionID: id });
  }
  for (let index = 0; index < 1025; index++) {
    tui.emit("session.execution.succeeded", { sessionID: `worker-${index}` });
  }
  await flushReports();
  expect(states().at(-1)).toBe("unknown");
  requests.length = 0;
  tui.select("b");
  tui.emit("session.updated", { sessionID: "b" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
  expect(requests.every((r) => requestParam(r, "agent_session_id") === "b")).toBe(true);
});

test("R3 V2 child deletion keeps other running children after its failure", async () => {
  const tui = v2Api();
  tui.sessions.set("sibling", { id: "sibling", parentID: "a" });
  const dispose = (await loadV2Entrypoint()).setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  tui.emit("session.execution.started", { sessionID: "sibling" });
  tui.emit("session.execution.failed", { sessionID: "child" });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  tui.emit("session.deleted", { sessionID: "child" });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  tui.emit("session.execution.succeeded", { sessionID: "sibling" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
});

test("R4 V2 descendant failure cannot strand the root or its next turn", async () => {
  const tui = v2Api();
  const dispose = (await loadV2Entrypoint()).setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  tui.emit("session.execution.started", { sessionID: "a" });
  tui.emit("session.execution.started", { sessionID: "child" });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  tui.emit("session.execution.failed", { sessionID: "child" });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  tui.emit("session.execution.succeeded", { sessionID: "a" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
  tui.emit("session.execution.started", { sessionID: "a" });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  tui.emit("session.execution.succeeded", { sessionID: "a" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
});

test("R4 V2 selected child failure still blocks until its next execution", async () => {
  const tui = v2Api();
  tui.select("child");
  const dispose = (await loadV2Entrypoint()).setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  tui.emit("session.execution.failed", { sessionID: "child" });
  await flushReports();
  expect(states().at(-1)).toBe("blocked");
  tui.emit("session.execution.started", { sessionID: "child" });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  tui.emit("session.execution.succeeded", { sessionID: "child" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
});

test.each([undefined, null])("R4 V2 absent cache statuses settle without exhausting deltas (%s)", async (absent) => {
  const tui = v2Api();
  tui.api.data.session.status = (id: string) => id === "a" ? "idle" : absent;
  const dispose = (await loadV2Entrypoint()).setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  expect(states().at(-1)).toBe("idle");
  for (let index = 0; index < 1025; index++) {
    const id = `settled-${index}`;
    tui.sessions.set(id, { id, parentID: "a" });
    tui.emit("session.execution.started", { sessionID: id });
    tui.emit("session.execution.succeeded", { sessionID: id });
  }
  await flushReports();
  expect(states().at(-1)).toBe("idle");
  tui.emit("session.execution.started", { sessionID: "a" });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  tui.emit("session.execution.succeeded", { sessionID: "a" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
});

test("R4 V2 genuinely unknown cache values remain unknown", async () => {
  const tui = v2Api();
  let status = "future-state";
  tui.api.data.session.status = (id: string) => id === "child" ? status : "idle";
  const dispose = (await loadV2Entrypoint()).setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  expect(states().at(-1)).toBe("unknown");
  tui.emit("permission.asked", { sessionID: "child", id: "unknown-permission" });
  await flushReports();
  expect(states().at(-1)).toBe("blocked");
  tui.emit("permission.replied", { sessionID: "child", requestID: "unknown-permission" });
  await flushReports();
  expect(states().at(-1)).toBe("unknown");
  status = "idle";
  tui.emit("session.updated", { sessionID: "child" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
});

test("V2 completes and interrupts without legacy idle events", async () => {
  for (const terminal of ["succeeded", "interrupted", "failed"]) {
    const plugin = await loadPlugin();
    const tui = v2Api();
    const dispose = await plugin.setup(tui.api);
    activeDisposers.push(dispose);
    await flushReports();
    requests.length = 0;
    tui.emit("session.execution.started", { sessionID: "a" });
    tui.emit(`session.execution.${terminal}`, { sessionID: "a" });
    await flushReports();
    expect(states()).toEqual(["working", terminal === "failed" ? "blocked" : "idle"]);
    dispose();
  }
});

test("V2 aggregates root and child blockers and ignores other roots and child completion", async () => {
  const plugin = await loadPlugin();
  const tui = v2Api();
  const dispose = await plugin.setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  requests.length = 0;
  tui.emit("session.execution.started", { sessionID: "a" });
  tui.emit("permission.asked", { sessionID: "a", id: "permission-a" });
  tui.emit("form.created", { form: { sessionID: "child", id: "form-child" } });
  tui.emit("permission.replied", { sessionID: "a", requestID: "permission-a" });
  tui.emit("session.execution.succeeded", { sessionID: "child" });
  tui.emit("session.execution.started", { sessionID: "b" });
  tui.emit("permission.asked", { sessionID: "b", id: "other" });
  await flushReports();
  expect(states().at(-1)).toBe("blocked");
  expect(requests.every((r) => requestParam(r, "agent_session_id") === "a")).toBe(true);
  tui.emit("form.cancelled", { sessionID: "child", id: "form-child" });
  tui.emit("session.execution.succeeded", { sessionID: "a" });
  await flushReports();
  expect(states().slice(-2)).toEqual(["working", "idle"]);
});

test.each(["a", "child"])("R5 V2 selected deletion retires a held route and cancels obsolete work (%s)", async (selected) => {
  const tui = v2Api();
  tui.select(selected);
  const dispose = (await loadV2Entrypoint()).setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  tui.emit("session.created", { sessionID: selected, parentID: selected === "child" ? "a" : undefined });
  tui.emit("session.execution.started", { sessionID: selected });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  requests.length = 0;
  holdConnections = true;
  tui.emit("permission.asked", { sessionID: selected, id: "obsolete" });
  await flushReports();
  expect(connections.length).toBeGreaterThan(0);
  tui.sessions.delete(selected);
  expect(tui.api.ui.router.current().sessionID).toBe(selected);
  tui.emit("session.deleted", { sessionID: selected });
  holdConnections = false;
  for (const connect of connections.splice(0)) connect();
  await flushReports();
  expect(states()).toEqual(["idle"]);
  expect(requests.every((r) => requestParam(r, "agent_session_id") === selected)).toBe(true);
  expect(requests.some((r) => isRecord(r) && r.method === "pane.report_agent_session")).toBe(false);
  const retired = requests.length;
  tui.emit("session.execution.started", { sessionID: selected });
  tui.emit("permission.asked", { sessionID: selected, id: "after-deletion" });
  await flushReports();
  expect(requests).toHaveLength(retired);
  requests.length = 0;
  tui.select("b");
  tui.emit("session.execution.started", { sessionID: "b" });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  expect(requests.some((r) => isRecord(r) && r.method === "pane.report_agent_session")).toBe(true);
  expect(requests.every((r) => requestParam(r, "agent_session_id") === "b")).toBe(true);
});

test("V2 discards queued reports after selection changes and stops on disposal", async () => {
  const plugin = await loadPlugin();
  const tui = v2Api();
  const dispose = await plugin.setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  requests.length = 0;
  tui.emit("session.execution.started", { sessionID: "a" });
  tui.select("b");
  tui.emit("session.execution.started", { sessionID: "b" });
  await flushReports();
  expect(requests.every((r) => requestParam(r, "agent_session_id") === "b")).toBe(true);
  requests.length = 0;
  tui.emit("session.execution.succeeded", { sessionID: "b" });
  tui.home();
  tui.emit("session.updated", { sessionID: "b" });
  await flushReports();
  expect(states()).toEqual(["idle"]);
  expect(requests.every((r) => requestParam(r, "agent_session_id") === "b")).toBe(true);
  requests.length = 0;
  dispose();
  expect(tui.listeners.size).toBe(0);
  tui.select("a");
  await new Promise((resolve) => setTimeout(resolve, 250));
  expect(requests).toHaveLength(0);
});

test("V2 settles a working selection on the home route", async () => {
  const plugin = await loadPlugin();
  const tui = v2Api();
  const dispose = await plugin.setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  tui.emit("session.execution.started", { sessionID: "a" });
  await flushReports();
  expect(states().at(-1)).toBe("working");
  requests.length = 0;
  tui.home();
  tui.emit("session.updated", { sessionID: "a" });
  await flushReports();
  expect(states()).toEqual(["idle"]);
  expect(requests.every((r) => requestParam(r, "agent_session_id") === "a")).toBe(true);
});

test("V2 home settlement retries a dropped idle without reselecting the old session", async () => {
  const tui = v2Api();
  const dispose = await (await loadPlugin()).setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  tui.emit("session.execution.started", { sessionID: "a" });
  await flushReports();
  requests.length = 0;
  failConnections = true;
  tui.home();
  tui.emit("session.updated", { sessionID: "a" });
  await flushReports();
  failConnections = false;
  await waitForStateReport();
  expect(states().at(-1)).toBe("idle");
  expect(requests.every((r) => requestParam(r, "agent_session_id") === "a")).toBe(true);
  expect(requests.some((r) => isRecord(r) && r.method === "pane.report_agent_session")).toBe(false);
});

test("V2 home settlement cannot overwrite the next selected session", async () => {
  const tui = v2Api();
  const dispose = await (await loadPlugin()).setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  requests.length = 0;
  holdConnections = true;
  tui.home();
  tui.emit("session.updated", { sessionID: "a" });
  await flushReports();
  expect(connections.length).toBeGreaterThan(0);
  tui.select("b");
  tui.emit("session.execution.started", { sessionID: "b" });
  holdConnections = false;
  for (const connect of connections.splice(0)) connect();
  await flushReports();
  expect(requests.length).toBeGreaterThan(0);
  expect(requests.every((r) => requestParam(r, "agent_session_id") === "b")).toBe(true);
  expect(states().at(-1)).toBe("working");
});

test("V2 reconciles late blocker hydration without reviving an already-replied request", async () => {
  const plugin = await loadPlugin();
  const tui = v2Api();
  const dispose = await plugin.setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  tui.permissions.set("child", [{ id: "late" }]);
  await waitForStateReport();
  expect(states().at(-1)).toBe("blocked");
  tui.emit("permission.replied", { sessionID: "child", requestID: "late" });
  await waitForStateReport();
  expect(states().at(-1)).toBe("idle");
  tui.permissions.set("child", []);
  tui.forms.set("child", [{ id: "second" }]);
  await waitForStateReport();
  expect(states().at(-1)).toBe("blocked");
  tui.sessions.delete("child");
  tui.emit("session.deleted", { sessionID: "child" });
  await flushReports();
  expect(states().at(-1)).toBe("idle");
});

test("V2 cancels pending delivery after disposal or an observed session switch", async () => {
  for (const action of ["dispose", "switch"]) {
    const plugin = await loadPlugin();
    const tui = v2Api();
    holdConnections = true;
    requests.length = 0;
    const dispose = await plugin.setup(tui.api);
    activeDisposers.push(dispose);
    await flushReports();
    expect(connections.length).toBeGreaterThan(0);
    if (action === "dispose") dispose();
    else {
      tui.select("b");
      tui.emit("session.execution.started", { sessionID: "b" });
    }
    holdConnections = false;
    for (const connect of connections.splice(0)) connect();
    await flushReports();
    if (action === "dispose") expect(requests).toHaveLength(0);
    else {
      expect(requests.length).toBeGreaterThan(0);
      expect(requests.every((r) => requestParam(r, "agent_session_id") === "b")).toBe(true);
    }
    dispose();
  }
});

test("V2 settles a connection that never completes", async () => {
  const plugin = await loadPlugin();
  const tui = v2Api();
  holdConnections = true;
  const dispose = await plugin.setup(tui.api);
  activeDisposers.push(dispose);
  const started = Date.now();
  while (connections.length <= 1 && Date.now() - started < 2_000) {
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
  expect(connections.length).toBeGreaterThan(1);
  dispose();
});

test("V2 resends the latest state after a failed delivery", async () => {
  const plugin = await loadPlugin();
  const tui = v2Api();
  const dispose = await plugin.setup(tui.api);
  activeDisposers.push(dispose);
  await flushReports();
  // Exhaust the selection retry schedule so only the event report remains.
  await new Promise((resolve) => setTimeout(resolve, 1_600));
  requests.length = 0;
  tui.emit("session.execution.started", { sessionID: "a" });
  await flushReports();
  failConnections = true;
  tui.emit("session.execution.succeeded", { sessionID: "a" });
  const resend = waitForStateReport();
  await new Promise((resolve) => setTimeout(resolve, 700));
  failConnections = false;
  await resend;
  expect(states().at(-1)).toBe("idle");
  dispose();
});
