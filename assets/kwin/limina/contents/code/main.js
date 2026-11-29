// Limina KWin edge bridge.
//
// The script never captures or injects input. It only reports the cursor
// position while it rests on an outer screen edge, so the daemon can decide
// whether a handoff is allowed. Keyboard/mouse capture remains in the
// privileged evdev helper.

const SERVICE = "org.limina.Bridge";
const PATH = "/org/limina/Bridge";
const INTERFACE = "org.limina.Bridge";
const EDGE_TOLERANCE = 1;
const EDGE_REPEAT_MS = 40;

let lastEdgeAt = 0;

function screens() {
    return workspace.screens || [];
}

function hasNeighbour(screen, side) {
    const a = screen.geometry;
    const all = screens();
    for (let i = 0; i < all.length; i++) {
        const b = all[i].geometry;
        if (b === a) {
            continue;
        }
        const overlapY = Math.min(a.y + a.height, b.y + b.height) - Math.max(a.y, b.y);
        const overlapX = Math.min(a.x + a.width, b.x + b.width) - Math.max(a.x, b.x);
        if (side === "left" && b.x + b.width === a.x && overlapY > 0) {
            return true;
        }
        if (side === "right" && b.x === a.x + a.width && overlapY > 0) {
            return true;
        }
        if (side === "top" && b.y + b.height === a.y && overlapX > 0) {
            return true;
        }
        if (side === "bottom" && b.y === a.y + a.height && overlapX > 0) {
            return true;
        }
    }
    return false;
}

function outerSide(screen, point) {
    const g = screen.geometry;
    if (point.x <= g.x + EDGE_TOLERANCE && !hasNeighbour(screen, "left")) {
        return "left";
    }
    if (point.x >= g.x + g.width - 1 - EDGE_TOLERANCE && !hasNeighbour(screen, "right")) {
        return "right";
    }
    if (point.y <= g.y + EDGE_TOLERANCE && !hasNeighbour(screen, "top")) {
        return "top";
    }
    if (point.y >= g.y + g.height - 1 - EDGE_TOLERANCE && !hasNeighbour(screen, "bottom")) {
        return "bottom";
    }
    return "";
}

function report(screen, side, point) {
    const now = Date.now();
    if (now - lastEdgeAt < EDGE_REPEAT_MS) {
        return;
    }
    lastEdgeAt = now;
    const g = screen.geometry;
    callDBus(
        SERVICE,
        PATH,
        INTERFACE,
        "Edge",
        side,
        Math.round(point.x - g.x),
        Math.round(point.y - g.y),
        Math.round(g.width),
        Math.round(g.height)
    );
}

function onCursorChanged() {
    const point = workspace.cursorPos;
    const screen = workspace.screenAt(point);
    if (!screen) {
        return;
    }
    const side = outerSide(screen, point);
    if (side !== "") {
        report(screen, side, point);
    }
}

workspace.cursorPosChanged.connect(onCursorChanged);
callDBus(SERVICE, PATH, INTERFACE, "Hello");
onCursorChanged();
