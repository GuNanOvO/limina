import assert from "node:assert/strict";
import fs from "node:fs";
import vm from "node:vm";

const source = fs.readFileSync(
    new URL("../assets/kwin/limina/contents/code/main.js", import.meta.url),
    "utf8",
);

function createHarness({ bridgeUp = false } = {}) {
    let now = 10_000;
    let available = bridgeUp;
    const calls = [];
    const screen = {
        name: "DP-1",
        geometry: { x: 0, y: 0, width: 1280, height: 800 },
        devicePixelRatio: 1,
    };
    const workspace = {
        cursorPos: { x: 100, y: 100 },
        screens: [screen],
        screenAt: () => screen,
        cursorPosChanged: { cb: () => {}, connect(cb) { this.cb = cb; } },
        screensChanged: { cb: () => {}, connect(cb) { this.cb = cb; } },
        virtualScreenSizeChanged: { cb: () => {}, connect(cb) { this.cb = cb; } },
    };
    const context = vm.createContext({
        workspace,
        Date: { now: () => now },
        callDBus(service, path, iface, method, ...args) {
            const callback =
                typeof args[args.length - 1] === "function" ? args.pop() : null;
            calls.push({ method, args });
            if (!available) {
                return;
            }
            if (method === "Hello") {
                callback?.("limina-bridge");
            } else if (method === "Screens") {
                callback?.(true);
            } else if (method === "Edge") {
                callback?.(true);
            } else {
                callback?.();
            }
        },
    });
    vm.runInContext(source, context, { filename: "kwin-edge-main.js" });
    return {
        calls,
        methods() {
            return calls.map((call) => call.method);
        },
        count(method) {
            return calls.filter((call) => call.method === method).length;
        },
        setBridgeUp(value) {
            available = value;
        },
        advance(ms) {
            now += ms;
        },
        move(x, y) {
            workspace.cursorPos = { x, y };
            workspace.cursorPosChanged.cb();
        },
        screensChanged() {
            workspace.screensChanged.cb();
        },
    };
}

{
    const h = createHarness({ bridgeUp: false });
    assert.deepEqual(h.methods(), [], "script load must not call D-Bus before bridge availability is known");

    h.move(1200, 400);
    assert.deepEqual(h.methods(), ["Hello"], "first pointer event should attempt hello");
    h.advance(100);
    h.move(1201, 400);
    assert.equal(h.count("Hello"), 1, "hello retries must be throttled between pointer events");

    h.setBridgeUp(true);
    h.advance(1000);
    h.move(1279, 400);
    assert.equal(h.count("Hello"), 2);
    assert.equal(h.count("Screens"), 1, "successful hello should register screens");
    assert.equal(h.count("Edge"), 1, "edge should be reported after bridge readiness");
    assert.equal(h.calls.find((call) => call.method === "Edge").args[1], "right");
}

{
    const h = createHarness({ bridgeUp: false });
    for (let i = 0; i < 20; i += 1) {
        h.advance(50);
        h.move(1200 + i, 400);
    }
    assert.equal(h.count("Hello"), 1, "pointer motion while offline must not busy-retry hello");
    h.advance(100);
    h.move(1220, 400);
    assert.equal(h.count("Hello"), 2, "event-driven retry should resume after throttle");
}

{
    const h = createHarness({ bridgeUp: true });
    h.screensChanged();
    assert.equal(h.count("Hello"), 1);
    assert.equal(h.count("Screens"), 1);

    h.setBridgeUp(false);
    h.screensChanged();
    h.advance(1000);
    h.move(1279, 400);
    assert.equal(h.count("Screens"), 3, "screens should retry on pointer activity");
    assert.equal(h.count("Edge"), 0, "edges must wait for a confirmed screen report");

    h.setBridgeUp(true);
    h.advance(1000);
    h.move(1279, 400);
    assert.equal(h.count("Screens"), 4);
    assert.equal(h.count("Edge"), 1, "edge should resume once screens are confirmed");
}

console.log("kwin edge script connection tests passed");
