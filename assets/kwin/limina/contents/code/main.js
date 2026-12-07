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
const EDGE_APPROACH = 48;
const SEAM_TOLERANCE = 4;
const EDGE_REPEAT_MS = 20;
const APPROACH_REPEAT_MS = 250;

let lastEdgeAt = 0;
let lastEdgeSide = "";
let edgeArmed = true;
let lastApproachAt = 0;
let lastApproachSide = "";
let lastScreen = null;
let lastScreensAt = 0;

function screens() {
    return workspace.screens || [];
}

function screenFor(point) {
    const cached = lastScreen;
    if (cached && cached.geometry && point.x >= cached.geometry.x
        && point.x < cached.geometry.x + cached.geometry.width
        && point.y >= cached.geometry.y
        && point.y < cached.geometry.y + cached.geometry.height) {
        return cached;
    }
    lastScreen = workspace.screenAt(point);
    return lastScreen;
}

function nearSide(screen, point) {
    return outerSideAt(screen, point, EDGE_APPROACH);
}

function hasNeighbour(screen, side, point) {
    const a = screen.geometry;
    const all = screens();
    for (let i = 0; i < all.length; i++) {
        if (all[i] === screen) {
            continue;
        }
        const b = all[i].geometry;
        if (b.x === a.x && b.y === a.y && b.width === a.width && b.height === a.height) {
            continue;
        }
        // Fractional scaling and Qt rect rounding commonly leave a 1-2px
        // logical gap/overlap on an internal seam. Treat a point on that seam
        // as covered when the neighbour is within a few pixels and spans the
        // cursor's perpendicular coordinate.
        const leftAdjacent = Math.abs((b.x + b.width) - a.x) <= SEAM_TOLERANCE;
        const rightAdjacent = Math.abs(b.x - (a.x + a.width)) <= SEAM_TOLERANCE;
        const topAdjacent = Math.abs((b.y + b.height) - a.y) <= SEAM_TOLERANCE;
        const bottomAdjacent = Math.abs(b.y - (a.y + a.height)) <= SEAM_TOLERANCE;
        const coversY = point.y >= b.y - SEAM_TOLERANCE
            && point.y <= b.y + b.height + SEAM_TOLERANCE;
        const coversX = point.x >= b.x - SEAM_TOLERANCE
            && point.x <= b.x + b.width + SEAM_TOLERANCE;
        if (side === "left" && leftAdjacent && coversY) {
            return true;
        }
        if (side === "right" && rightAdjacent && coversY) {
            return true;
        }
        if (side === "top" && topAdjacent && coversX) {
            return true;
        }
        if (side === "bottom" && bottomAdjacent && coversX) {
            return true;
        }
    }
    return false;
}

function outerSide(screen, point) {
    return outerSideAt(screen, point, EDGE_TOLERANCE);
}

function outerSideAt(screen, point, tolerance) {
    const g = screen.geometry;
    if (point.x <= g.x + tolerance && !hasNeighbour(screen, "left", point)) {
        return "left";
    }
    if (point.x >= g.x + g.width - 1 - tolerance && !hasNeighbour(screen, "right", point)) {
        return "right";
    }
    if (point.y <= g.y + tolerance && !hasNeighbour(screen, "top", point)) {
        return "top";
    }
    if (point.y >= g.y + g.height - 1 - tolerance && !hasNeighbour(screen, "bottom", point)) {
        return "bottom";
    }
    return "";
}


function screenList() {
    const list = [];
    const all = screens();
    for (let i = 0; i < all.length; i++) {
        const screen = all[i];
        const g = screen.geometry;
        list.push({
            name: screen.name || String(i),
            x: Math.round(g.x),
            y: Math.round(g.y),
            width: Math.max(1, Math.round(g.width)),
            height: Math.max(1, Math.round(g.height)),
            scale_milli: Math.max(1, Math.round((screen.devicePixelRatio || 1) * 1000)),
        });
    }
    list.sort(function (a, b) { return a.x - b.x || a.y - b.y || a.name.localeCompare(b.name); });
    for (let i = 0; i < list.length; i++) {
        list[i].id = i;
        list[i].seat = "seat0";
    }
    return list;
}

function reportScreens() {
    lastScreensAt = Date.now();
    callDBus(SERVICE, PATH, INTERFACE, "Screens", JSON.stringify(screenList()));
}

function screenIdFor(screen) {
    const list = screenList();
    const g = screen.geometry;
    for (let i = 0; i < list.length; i++) {
        if (list[i].x === Math.round(g.x) && list[i].y === Math.round(g.y)
            && list[i].width === Math.max(1, Math.round(g.width))
            && list[i].height === Math.max(1, Math.round(g.height))) {
            return list[i].id;
        }
    }
    return 0;
}

function onCursorChanged() {
    // The bridge service can start after this script. Re-report geometry
    // occasionally on cursor activity so a startup report lost before the
    // bridge connected is eventually delivered.
    if (Date.now() - lastScreensAt > 5000) {
        reportScreens();
    }
    const point = workspace.cursorPos;
    const screen = screenFor(point);
    if (!screen) {
        return;
    }
    const near = nearSide(screen, point);
    if (near !== "") {
        const approachNow = Date.now();
        if (near !== lastApproachSide || approachNow - lastApproachAt >= APPROACH_REPEAT_MS) {
            lastApproachAt = approachNow;
            lastApproachSide = near;
            callDBus(SERVICE, PATH, INTERFACE, "Approach");
        }
    } else {
        lastApproachSide = "";
    }
    const side = outerSide(screen, point);
    if (side === "") {
        // Re-arm only after the pointer has left the edge zone. Without this,
        // a target pinned at the outer pixel emits Edge on every tiny cursor
        // update and the two nodes can ping-pong forever.
        edgeArmed = true;
        lastEdgeSide = "";
        return;
    }
    if (!edgeArmed || side === lastEdgeSide) {
        return;
    }
    const now = Date.now();
    if (now - lastEdgeAt < EDGE_REPEAT_MS) {
        return;
    }
    edgeArmed = false;
    lastEdgeSide = side;
    lastEdgeAt = now;
    const g = screen.geometry;
    callDBus(
        SERVICE,
        PATH,
        INTERFACE,
        "Edge",
        screenIdFor(screen),
        side,
        Math.round(point.x - g.x),
        Math.round(point.y - g.y),
        Math.round(g.width),
        Math.round(g.height)
    );
}

workspace.cursorPosChanged.connect(onCursorChanged);
workspace.screensChanged.connect(function () {
    lastScreen = null;
    reportScreens();
});
callDBus(SERVICE, PATH, INTERFACE, "Hello");
reportScreens();
onCursorChanged();
