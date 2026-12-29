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
const EDGE_REARM_PX = 12;
const EDGE_APPROACH = 48;
const SEAM_TOLERANCE = 4;
const EDGE_REPEAT_MS = 20;
const EDGE_RETRY_BASE_MS = 100;
const EDGE_RETRY_MAX_MS = 2000;
// The daemon may hold the Edge reply while it re-checks remote attribution
// and the source resolves a handoff (claim ack + release). Keep the edge
// latched longer than that round trip; only a truly lost callback may reset.
const EDGE_PENDING_MS = 1500;
const SCREENS_RETRY_MS = 1000;
const BRIDGE_RETRY_MS = 1000;

let bridgeReady = false;
let lastBridgeAttemptAt = 0;
let lastEdgeAt = 0;
let lastEdgeSide = "";
let edgeArmed = true;
let lastApproachSide = "";
let lastScreen = null;
let lastScreensJson = "";
let lastScreensAttemptAt = 0;
let edgePending = false;
let edgePendingAt = 0;
let edgeRetryAt = 0;
let edgeRejectSide = "";
let edgeRejectStreak = 0;
let pendingEdgeSide = "";
let pendingEdgeOutput = -1;
let pendingEdgePositionKey = "";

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

function rearmSide(screen, point) {
    return outerSideAt(screen, point, EDGE_REARM_PX);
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

function ensureBridge(now) {
    if (bridgeReady || now - lastBridgeAttemptAt < BRIDGE_RETRY_MS) {
        return;
    }
    lastBridgeAttemptAt = now;
    try {
        callDBus(SERVICE, PATH, INTERFACE, "Hello", function (reply) {
            if (!reply) {
                return;
            }
            bridgeReady = true;
            lastScreen = null;
            lastScreensJson = "";
            lastScreensAttemptAt = 0;
            reportScreens();
        });
    } catch (err) {
        // Keep retrying from the next pointer or screen event after the
        // throttle window; never poll while the bridge is unavailable.
    }
}

function reportScreens() {
    if (!bridgeReady) {
        return;
    }
    const json = JSON.stringify(screenList());
    if (json === lastScreensJson) {
        return;
    }
    lastScreensAttemptAt = Date.now();
    callDBus(SERVICE, PATH, INTERFACE, "Screens", json, function (ok) {
        if (ok) {
            lastScreensJson = json;
            onCursorChanged();
        }
    });
}

function retryScreensIfNeeded(now) {
    if (!bridgeReady) {
        ensureBridge(now);
        return;
    }
    if (lastScreensJson === "" && now - lastScreensAttemptAt >= SCREENS_RETRY_MS) {
        reportScreens();
    }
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
    const now = Date.now();
    if (!bridgeReady) {
        ensureBridge(now);
        return;
    }
    if (lastScreensJson === "") {
        retryScreensIfNeeded(now);
        return;
    }
    const point = workspace.cursorPos;
    const screen = screenFor(point);
    if (!screen) {
        return;
    }
    const near = nearSide(screen, point);
    if (near !== "") {
        if (near !== lastApproachSide) {
            lastApproachSide = near;
            callDBus(SERVICE, PATH, INTERFACE, "Approach");
        }
    } else {
        lastApproachSide = "";
    }
    const side = outerSide(screen, point);
    if (edgePending && side !== "" && side === pendingEdgeSide) {
        const g = screen.geometry;
        const outputId = screenIdFor(screen);
        const x = Math.round(point.x - g.x);
        const y = Math.round(point.y - g.y);
        const key = outputId + ":" + side + ":" + x + ":" + y;
        if (outputId === pendingEdgeOutput && key !== pendingEdgePositionKey) {
            pendingEdgePositionKey = key;
            callDBus(
                SERVICE,
                PATH,
                INTERFACE,
                "EdgePosition",
                outputId,
                side,
                x,
                y,
                Math.max(1, Math.round(g.width)),
                Math.max(1, Math.round(g.height))
            );
        }
    }
    if (side === "") {
        // Re-arm once the pointer is clear of the injected warp's entry zone,
        // without waiting for the much wider approach notification radius.
        if (!edgeArmed || edgePending || lastEdgeSide !== "") {
            if (rearmSide(screen, point) === "") {
                callDBus(SERVICE, PATH, INTERFACE, "Leave");
                edgeArmed = true;
                lastEdgeSide = "";
            }
        }
        edgeRetryAt = 0;
        edgeRejectSide = "";
        edgeRejectStreak = 0;
        return;
    }
    if (edgePending && now - edgePendingAt > EDGE_PENDING_MS) {
        // A lost/never-called D-Bus callback must not latch the edge forever.
        edgePending = false;
        pendingEdgeSide = "";
        pendingEdgeOutput = -1;
        pendingEdgePositionKey = "";
    }
    if (!edgeArmed || edgePending || side === lastEdgeSide || now < edgeRetryAt) {
        return;
    }
    if (now - lastEdgeAt < EDGE_REPEAT_MS) {
        return;
    }
    edgePending = true;
    edgePendingAt = now;
    lastEdgeAt = now;
    const g = screen.geometry;
    const edgeOutput = screenIdFor(screen);
    const edgeX = Math.round(point.x - g.x);
    const edgeY = Math.round(point.y - g.y);
    const edgeWidth = Math.max(1, Math.round(g.width));
    const edgeHeight = Math.max(1, Math.round(g.height));
    pendingEdgeSide = side;
    pendingEdgeOutput = edgeOutput;
    pendingEdgePositionKey = edgeOutput + ":" + side + ":" + edgeX + ":" + edgeY;
    callDBus(
        SERVICE,
        PATH,
        INTERFACE,
        "Edge",
        edgeOutput,
        side,
        edgeX,
        edgeY,
        edgeWidth,
        edgeHeight,
        function (accepted) {
            edgePending = false;
            pendingEdgeSide = "";
            pendingEdgeOutput = -1;
            pendingEdgePositionKey = "";
            if (accepted) {
                edgeArmed = false;
                lastEdgeSide = side;
                edgeRetryAt = 0;
                edgeRejectSide = "";
                edgeRejectStreak = 0;
            } else {
                // No neighbour, daemon suppressed the entry edge, locked/away
                // session, or failed forward. Back off exponentially while
                // the pointer stays on this edge; leaving the edge resets it.
                edgeArmed = true;
                lastEdgeSide = "";
                const rejectedAt = Date.now();
                if (edgeRejectSide === side) {
                    edgeRejectStreak += 1;
                } else {
                    edgeRejectSide = side;
                    edgeRejectStreak = 1;
                }
                const delay = Math.min(
                    EDGE_RETRY_BASE_MS * Math.pow(2, edgeRejectStreak - 1),
                    EDGE_RETRY_MAX_MS
                );
                edgeRetryAt = rejectedAt + delay;
            }
        }
    );
}

function refreshScreens() {
    lastScreen = null;
    lastScreensJson = "";
    lastScreensAttemptAt = 0;
    if (bridgeReady) {
        reportScreens();
    } else {
        ensureBridge(Date.now());
    }
}

workspace.cursorPosChanged.connect(onCursorChanged);
workspace.screensChanged.connect(refreshScreens);
workspace.virtualScreenSizeChanged.connect(refreshScreens);
ensureBridge(Date.now());
