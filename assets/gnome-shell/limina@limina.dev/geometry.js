// Pure geometry for the Limina GNOME Shell edge bridge.
//
// Everything in this file works in GNOME Shell logical (stage) pixels and
// deliberately has no GI imports, so the edge algorithm can be exercised
// outside a GNOME session. The extension feeds it Main.layoutManager.monitors.
//
// An output record is: {id, x, y, width, height, scale_milli, seat}
// A barrier segment is: {output, side, x1, y1, x2, y2}

export const SIDES = Object.freeze(['left', 'right', 'top', 'bottom']);

// Fractional scaling and per-monitor rectangle rounding can leave a one
// pixel discrepancy on an internal seam. Treat an output whose facing edge
// is within this many pixels as a neighbour instead of an outer edge.
export const DEFAULT_SEAM_TOLERANCE = 1;

const MIN_SEGMENT_LENGTH = 1;

/**
 * Normalize monitor records into stable output records sorted left to right,
 * then top to bottom. Duplicate rectangles (mirrored monitors) are kept as
 * separate outputs; buildEdgeSegments() coalesces their identical edges.
 *
 * Accepts either Meta.Monitor-like objects with a `geometry` property or
 * plain Meta.Rectangle-like objects. Scale prefers the monitor's
 * geometry_scale, then devicePixelRatio/device_pixel_ratio, then the
 * fallback (a number or an index => number function).
 *
 * @param {Array<object>} monitors monitor records from the shell
 * @param {number|Function} fallbackScale scale used when the monitor has none
 * @returns {Array<object>} normalized output records with stable ids
 */
export function normalizeOutputs(monitors, fallbackScale = 1) {
    const fallbackFor = typeof fallbackScale === 'function'
        ? fallbackScale
        : () => fallbackScale;
    const records = [];
    const list = Array.isArray(monitors) ? monitors : [];

    for (let index = 0; index < list.length; index++) {
        const monitor = list[index];
        if (!monitor)
            continue;

        const rect = monitor.geometry ?? monitor;
        const x = Math.round(Number(rect.x));
        const y = Math.round(Number(rect.y));
        const width = Math.round(Number(rect.width));
        const height = Math.round(Number(rect.height));
        if (!Number.isFinite(x) || !Number.isFinite(y) ||
            !Number.isFinite(width) || !Number.isFinite(height) ||
            width < 1 || height < 1)
            continue;

        const rawScale = monitor.geometry_scale ?? rect.geometry_scale ??
            monitor.geometryScale ?? rect.geometryScale ??
            monitor.devicePixelRatio ?? rect.devicePixelRatio ??
            monitor.device_pixel_ratio ?? rect.device_pixel_ratio ??
            fallbackFor(typeof monitor.index === 'number' ? monitor.index : index);
        const scale = Number(rawScale);
        const scaleMilli = Number.isFinite(scale) && scale > 0
            ? Math.max(1, Math.round(scale * 1000))
            : 1000;

        records.push({
            x,
            y,
            width,
            height,
            scale_milli: scaleMilli,
            seat: typeof monitor.seat === 'string' && monitor.seat !== ''
                ? monitor.seat
                : 'seat0',
            originalIndex: index,
        });
    }

    records.sort((a, b) =>
        a.x - b.x || a.y - b.y || a.originalIndex - b.originalIndex);

    return records.map((record, id) => ({
        id,
        x: record.x,
        y: record.y,
        width: record.width,
        height: record.height,
        scale_milli: record.scale_milli,
        seat: record.seat,
    }));
}

/**
 * Build the barrier segments that lie on the outer edges of the workspace.
 *
 * Each output contributes its four edges, then every interval covered by an
 * output on the other side of that edge is subtracted. This leaves barriers
 * only on true workspace boundaries, including when monitors are offset,
 * partially overlap along an edge, or touch only at a corner. Identical
 * segments from mirrored outputs are coalesced into one segment whose
 * `output` is the first (lowest id) copy.
 *
 * @param {Array<object>} outputs normalized output records
 * @param {number} tolerance seam tolerance in logical pixels
 * @returns {Array<object>} barrier segments in stable output/side order
 */
export function buildEdgeSegments(
    outputs, tolerance = DEFAULT_SEAM_TOLERANCE
) {
    const list = Array.isArray(outputs) ? outputs : [];
    const tol = Number.isFinite(tolerance) && tolerance >= 0
        ? tolerance
        : DEFAULT_SEAM_TOLERANCE;
    const segments = [];
    const seen = new Set();

    for (const output of list) {
        for (const side of SIDES) {
            const vertical = side === 'left' || side === 'right';
            const edge = vertical
                ? (side === 'left' ? output.x : output.x + output.width)
                : (side === 'top' ? output.y : output.y + output.height);
            const start = vertical ? output.y : output.x;
            const end = start + (vertical ? output.height : output.width);
            const covered = [];

            for (const other of list) {
                if (other === output || !isAcross(other, side, edge, tol))
                    continue;

                const otherStart = vertical ? other.y : other.x;
                const otherEnd = otherStart +
                    (vertical ? other.height : other.width);
                const from = Math.max(start, otherStart);
                const to = Math.min(end, otherEnd);
                if (to > from)
                    covered.push([from, to]);
            }

            for (const [from, to] of subtractIntervals(start, end, covered)) {
                if (to - from < MIN_SEGMENT_LENGTH)
                    continue;

                const x1 = vertical ? edge : from;
                const y1 = vertical ? from : edge;
                const x2 = vertical ? edge : to;
                const y2 = vertical ? to : edge;
                const key = `${side}:${x1},${y1},${x2},${y2}`;
                if (seen.has(key))
                    continue;

                seen.add(key);
                segments.push({output: output.id, side, x1, y1, x2, y2});
            }
        }
    }

    return segments;
}

/**
 * Whether another output occupies the space just outside an edge.
 *
 * The edge coordinate is the output's own boundary, so touching neighbours
 * are found with a small tolerance. A neighbour whose rectangle crosses the
 * boundary (rather than merely touching it) also counts, which keeps the
 * algorithm correct for overlapping and partially offset monitor layouts.
 */
function isAcross(other, side, edge, tolerance) {
    switch (side) {
    case 'left':
        return other.x < edge &&
            other.x + other.width >= edge - tolerance;
    case 'right':
        return other.x + other.width > edge &&
            other.x <= edge + tolerance;
    case 'top':
        return other.y < edge &&
            other.y + other.height >= edge - tolerance;
    case 'bottom':
        return other.y + other.height > edge &&
            other.y <= edge + tolerance;
    default:
        return false;
    }
}

/** Subtract covered intervals from [start, end), returning sorted pieces. */
function subtractIntervals(start, end, covered) {
    let pieces = [[start, end]];

    covered.sort((a, b) => a[0] - b[0] || a[1] - b[1]);
    for (const [coverStart, coverEnd] of covered) {
        const remaining = [];
        for (const [pieceStart, pieceEnd] of pieces) {
            if (coverEnd <= pieceStart || coverStart >= pieceEnd) {
                remaining.push([pieceStart, pieceEnd]);
                continue;
            }
            if (coverStart > pieceStart)
                remaining.push([pieceStart, Math.min(coverStart, pieceEnd)]);
            if (coverEnd < pieceEnd)
                remaining.push([Math.max(coverEnd, pieceStart), pieceEnd]);
        }
        pieces = remaining;
    }

    return pieces;
}
