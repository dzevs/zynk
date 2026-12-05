// Test-only transport adapter. These suites characterize lifecycle ordering at
// a socket sink; real pane/Mach authority is covered by the native Rust tests.
import { mock, expect } from "bun:test";
import { EventEmitter } from "node:events";
import net from "node:net";

export function mockAuthorityHelperThroughSocketSink(acceptAttempt: (timeoutMs: number) => boolean = () => true, observeBinary: (binary: string) => void = () => {}) {
  mock.module("node:child_process", () => ({
    execFile(binary, args, options, callback) {
      observeBinary(binary);
      expect(args).toEqual(["__authority-call"]);
      expect(options.killSignal).toBe("SIGKILL");
      expect(options.shell ?? false).toBe(false);
      expect(options.timeout).toBeLessThanOrEqual(1500);
      expect(options.maxBuffer).toBe(8 * 1024 * 1024);
      const stdin = new EventEmitter() as EventEmitter & { end: (bytes: string) => void };
      stdin.end = (bytes) => {
        const request = JSON.parse(bytes);
        expect(["pane.report_agent", "pane.report_agent_session"]).toContain(request.method);
        if (!acceptAttempt(options.timeout)) {
          queueMicrotask(() => callback(new Error("helper attempt not delivered"), ""));
          return;
        }
        let done = false;
        const socket = net.createConnection(process.env.ZYNK_SOCKET_PATH!, () => socket.write(`${bytes}\n`));
        const abort = () => finish(new Error("helper aborted"));
        const finish = (error = null) => {
          if (done) return;
          done = true;
          options.signal?.removeEventListener("abort", abort);
          socket.destroy();
          callback(error, error ? "" : JSON.stringify({ id: request.id, result: {} }));
        };
        socket.on("data", () => finish());
        socket.on("error", (error) => finish(error));
        socket.on("end", () => finish(new Error("no reply")));
        socket.setTimeout(options.timeout, () => finish(new Error("helper timeout")));
        options.signal?.addEventListener("abort", abort, { once: true });
        if (options.signal?.aborted) abort();
      };
      return { stdin };
    },
  }));
}
