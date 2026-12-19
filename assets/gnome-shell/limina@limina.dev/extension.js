// Limina GNOME Shell edge bridge.
//
// The extension never captures or injects input. It places Meta.Barriers on
// the outer edges of the workspace, reports crossings to the Limina session
// bridge over D-Bus, and can hide the local cursor while a remote node
// controls this display.

import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import St from 'gi://St';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

import {buildEdgeSegments, normalizeOutputs} from './geometry.js';

const BUS_NAME = 'org.limina.GnomeShell';
const OBJECT_PATH = '/org/limina/GnomeShell';
const INTERFACE_NAME = 'org.limina.GnomeShell.Bridge';

// Re-arm a barrier even if Mutter fails to deliver its "left" signal (for
// example when a barrier is torn down while the pointer is held on it).
const LATCH_TIMEOUT_MS = 1500;

const VISUAL_EDGE_THICKNESS = 6;
const VISUAL_RING_RADIUS = 28;
const VISUAL_RING_STROKE = 4;
const VISUAL_CUE_COLOR = '#ff5c9e';
const VISUAL_TICK_MS = 16;
const VISUAL_SIDES = ['left', 'right', 'top', 'bottom'];

const INTERFACE_XML = `
<node>
  <interface name="${INTERFACE_NAME}">
    <signal name="Outputs">
      <arg name="outputs" type="s"/>
    </signal>
    <signal name="Edge">
      <arg name="output" type="q"/>
      <arg name="side" type="s"/>
      <arg name="x" type="i"/>
      <arg name="y" type="i"/>
      <arg name="width" type="i"/>
      <arg name="height" type="i"/>
    </signal>
    <signal name="Pointer">
      <arg name="output" type="q"/>
      <arg name="x" type="i"/>
      <arg name="y" type="i"/>
    </signal>
    <signal name="EdgeLeave"/>
    <method name="SetCursorHidden">
      <arg name="hidden" type="b" direction="in"/>
    </method>
    <method name="ShowVisualCue">
      <arg name="kind" type="s" direction="in"/>
      <arg name="output" type="q" direction="in"/>
      <arg name="side" type="s" direction="in"/>
      <arg name="x" type="i" direction="in"/>
      <arg name="y" type="i" direction="in"/>
      <arg name="duration_ms" type="u" direction="in"/>
    </method>
    <method name="ShowCalibration">
      <arg name="output" type="q" direction="in"/>
      <arg name="side" type="s" direction="in"/>
      <arg name="start" type="q" direction="in"/>
      <arg name="end" type="q" direction="in"/>
      <arg name="cursor" type="i" direction="in"/>
      <arg name="duration_ms" type="u" direction="in"/>
    </method>
    <method name="ClearVisualCue"/>
    <method name="Ping">
      <arg name="result" type="u" direction="out"/>
    </method>
  </interface>
</node>`;

export default class LiminaEdgeBridgeExtension extends Extension {
    _barriers = [];
    _barrierSignals = [];
    _latched = new Set();
    _latchTimeouts = new Map();
    _outputs = [];
    _outputById = new Map();
    _monitorsChangedId = 0;
    _dbus = null;
    _dbusConnection = null;
    _busOwnerId = 0;
    _cursorHidden = false;
    _visualOverlay = null;
    _visualCue = null;
    _visualTimeoutId = 0;
    _calibrationOverlay = null;
    _calibrationParts = null;
    _calibrationKey = "";
    _calibrationTimeoutId = 0;
    _pointerTimerId = 0;

    enable() {
        this._teardown();

        this._monitorsChangedId = Main.layoutManager.connect(
            'monitors-changed', () => this._rebuild());
        this._exportDbus();
        this._rebuild();
    }

    disable() {
        this._teardown();

        this._outputs = [];
        this._outputById = new Map();
        this._latched = new Set();
        this._latchTimeouts = new Map();
    }

    // D-Bus methods. Gio.DBusExportedObject.wrapJSObject invokes these with
    // the extension instance as `this`.

    SetCursorHidden(hidden) {
        this._applyCursor(Boolean(hidden));
    }

    ShowVisualCue(kind, output, side, x, y, durationMs) {
        this._showVisualCue(kind, output, side, x, y, durationMs);
    }

    ShowCalibration(output, side, start, end, cursor, durationMs) {
        this._showCalibration(output, side, start, end, cursor, durationMs);
        this._startPointerTracking();
    }

    ClearVisualCue() {
        this._clearVisualCue();
        this._clearCalibration();
    }

    Ping() {
        // The session bridge subscribes to Outputs before it pings. Replaying
        // the current geometry here lets a bridge that starts after the
        // extension still receive the initial output list.
        this._emitOutputs();
        return 1;
    }

    _teardown() {
        this._disconnectMonitors();
        this._destroyBarriers();
        this._clearVisualCue();
        this._clearCalibration();
        this._unexportDbus();
        this._restoreCursor();
    }

    _disconnectMonitors() {
        if (this._monitorsChangedId === 0)
            return;
        try {
            Main.layoutManager.disconnect(this._monitorsChangedId);
        } catch (error) {
            logError(error, 'Limina: cannot disconnect monitors-changed');
        }
        this._monitorsChangedId = 0;
    }

    _rebuild() {
        this._destroyBarriers();
        this._clearVisualCue();

        let outputs = [];
        try {
            outputs = normalizeOutputs(
                Main.layoutManager.monitors,
                index => this._fallbackScale(index));
        } catch (error) {
            logError(error, 'Limina: cannot read the monitor layout');
        }

        this._outputs = outputs;
        this._outputById = new Map(outputs.map(output => [output.id, output]));

        let segments = [];
        try {
            segments = buildEdgeSegments(outputs);
        } catch (error) {
            logError(error, 'Limina: cannot compute the workspace edges');
        }
        for (const segment of segments)
            this._addBarrier(segment);

        this._emitOutputs();
    }

    _fallbackScale(index) {
        try {
            if (typeof global.display.get_monitor_scale === 'function')
                return global.display.get_monitor_scale(index);
        } catch (error) {
            // LayoutManager monitors normally carry geometry_scale already.
        }
        return 1;
    }

    _addBarrier(segment) {
        let barrier = null;
        try {
            barrier = Meta.Barrier.new(
                global.backend,
                segment.x1, segment.y1, segment.x2, segment.y2,
                this._barrierDirection(segment.side),
                Meta.BarrierFlags.NONE);
        } catch (error) {
            logError(error, `Limina: cannot create the ${segment.side} barrier`);
            return;
        }

        const hitId = barrier.connect(
            'hit', () => this._onBarrierHit(segment, barrier));
        const leftId = barrier.connect(
            'left', () => {
                const wasLatched = this._latched.has(barrier);
                this._clearLatch(barrier);
                if (wasLatched)
                    this._emitEdgeLeave();
            });
        this._barrierSignals.push(
            {object: barrier, id: hitId},
            {object: barrier, id: leftId});
        this._barriers.push(barrier);
    }

    _barrierDirection(side) {
        // Meta.Barrier directions are the directions the barrier blocks, so
        // an outer edge blocks motion further out of the workspace.
        switch (side) {
        case 'left':
            return Meta.BarrierDirection.NEGATIVE_X;
        case 'right':
            return Meta.BarrierDirection.POSITIVE_X;
        case 'top':
            return Meta.BarrierDirection.NEGATIVE_Y;
        case 'bottom':
            return Meta.BarrierDirection.POSITIVE_Y;
        default:
            return Meta.BarrierDirection.NEGATIVE_X;
        }
    }

    _onBarrierHit(segment, barrier) {
        if (this._latched.has(barrier))
            return;

        const output = this._outputById.get(segment.output);
        if (!output)
            return;

        // Emit exactly one Edge per crossing. The barrier is re-armed when
        // the pointer leaves its hit box, or by the fallback timer above.
        this._latched.add(barrier);
        this._scheduleUnlatch(barrier);

        let pointerX = output.x;
        let pointerY = output.y;
        try {
            [pointerX, pointerY] = global.get_pointer();
        } catch (error) {
            logError(error, 'Limina: cannot read the pointer position');
        }

        // Report a point inside the output: the bridge rejects negative
        // edge coordinates, and a pointer constrained exactly on an outer
        // edge can otherwise round one pixel past the boundary.
        const x = Math.min(output.width - 1,
            Math.max(0, Math.round(pointerX - output.x)));
        const y = Math.min(output.height - 1,
            Math.max(0, Math.round(pointerY - output.y)));
        this._emitEdge(output.id, segment.side, x, y,
            output.width, output.height);
    }

    _scheduleUnlatch(barrier) {
        const sourceId = GLib.timeout_add(
            GLib.PRIORITY_DEFAULT, LATCH_TIMEOUT_MS, () => {
                this._latchTimeouts.delete(barrier);
                this._latched.delete(barrier);
                return GLib.SOURCE_REMOVE;
            });
        this._latchTimeouts.set(barrier, sourceId);
    }

    _clearLatch(barrier) {
        const sourceId = this._latchTimeouts.get(barrier);
        if (sourceId !== undefined) {
            this._latchTimeouts.delete(barrier);
            try {
                GLib.source_remove(sourceId);
            } catch (error) {
                // The source already ran.
            }
        }
        this._latched.delete(barrier);
    }

    _destroyBarriers() {
        for (const {object, id} of this._barrierSignals) {
            try {
                object.disconnect(id);
            } catch (error) {
                logError(error, 'Limina: cannot disconnect a barrier signal');
            }
        }
        this._barrierSignals = [];

        for (const sourceId of this._latchTimeouts.values()) {
            try {
                GLib.source_remove(sourceId);
            } catch (error) {
                // The source already ran.
            }
        }
        this._latchTimeouts.clear();
        if (this._latched.size > 0)
            this._emitEdgeLeave();
        this._latched.clear();

        for (const barrier of this._barriers) {
            try {
                barrier.destroy();
            } catch (error) {
                logError(error, 'Limina: cannot destroy a barrier');
            }
        }
        this._barriers = [];
    }

    _exportDbus() {
        try {
            this._dbusConnection = Gio.bus_get_sync(Gio.BusType.SESSION, null);
        } catch (error) {
            logError(error, 'Limina: no session bus; edge signals disabled');
            return;
        }

        try {
            this._dbus = Gio.DBusExportedObject.wrapJSObject(
                INTERFACE_XML, this);
            this._dbus.export(this._dbusConnection, OBJECT_PATH);
            this._busOwnerId = Gio.bus_own_name_on_connection(
                this._dbusConnection,
                BUS_NAME,
                Gio.BusNameOwnerFlags.NONE,
                () => this._emitOutputs(),
                () => log(`Limina: D-Bus name ${BUS_NAME} is already owned`));
        } catch (error) {
            logError(error, `Limina: cannot export ${INTERFACE_NAME}`);
            this._unexportDbus();
        }
    }

    _unexportDbus() {
        if (this._dbus) {
            try {
                this._dbus.unexport();
            } catch (error) {
                logError(error, 'Limina: cannot unexport the D-Bus object');
            }
            this._dbus = null;
        }

        if (this._busOwnerId !== 0) {
            try {
                Gio.bus_unown_name(this._busOwnerId);
            } catch (error) {
                logError(error, `Limina: cannot unown ${BUS_NAME}`);
            }
            this._busOwnerId = 0;
        }

        this._dbusConnection = null;
    }

    _emitOutputs() {
        if (!this._dbus)
            return;
        const json = JSON.stringify(this._outputs);
        try {
            this._dbus.emit_signal(
                'Outputs', new GLib.Variant('(s)', [json]));
        } catch (error) {
            logError(error, 'Limina: cannot emit Outputs');
        }
    }

    _emitEdgeLeave() {
        if (!this._dbus)
            return;
        try {
            this._dbus.emit_signal('EdgeLeave', new GLib.Variant('()', []));
        } catch (error) {
            logError(error, 'Limina: cannot emit EdgeLeave');
        }
    }

    _emitEdge(outputId, side, x, y, width, height) {
        if (!this._dbus)
            return;
        try {
            this._dbus.emit_signal(
                'Edge', new GLib.Variant('(qsiiii)',
                    [outputId, side, x, y, width, height]));
        } catch (error) {
            logError(error, 'Limina: cannot emit Edge');
        }
    }

    _showCalibration(output, side, start, end, cursor, durationMs) {
        const geometry = this._outputById.get(output);
        if (!geometry)
            return;
        const width = Math.round(geometry.width);
        const height = Math.round(geometry.height);
        if (width < 1 || height < 1 || start >= end || end > 1000)
            return;
        const duration = Math.max(1, Math.min(5000, Number(durationMs) || 1000));
        const key = `${output}:${side}`;
        if (this._calibrationKey !== key || !this._calibrationOverlay) {
            this._clearCalibration();
            const overlay = new St.Widget({
                reactive: false,
                can_focus: false,
                track_hover: false,
            });
            overlay.set_position(Math.round(geometry.x), Math.round(geometry.y));
            overlay.set_size(width, height);
            const make = style => new St.Widget({
                reactive: false,
                can_focus: false,
                track_hover: false,
                style,
            });
            const protectedStyle = 'background-color: rgba(145, 150, 165, 0.28);';
            const bandStyle = 'background-color: rgba(80, 210, 255, 0.86);';
            const laserStyle = 'background-color: rgba(80, 210, 255, 0.95);';
            const before = make(protectedStyle);
            const after = make(protectedStyle);
            const band = make(bandStyle);
            const laser = make(laserStyle);
            overlay.add_child(before);
            overlay.add_child(after);
            overlay.add_child(band);
            overlay.add_child(laser);
            try {
                Main.layoutManager.uiGroup.add_child(overlay);
            } catch (error) {
                logError(error, 'Limina: cannot add the calibration overlay');
                return;
            }
            this._calibrationOverlay = overlay;
            this._calibrationParts = {before, after, band, laser};
            this._calibrationKey = key;
        }
        const parts = this._calibrationParts;
        const range = rangeBand(side, width, height, start, end, 8);
        if (!range)
            return;
        const before = edgeBandRange(side, width, height, 0, start, 2);
        const after = edgeBandRange(side, width, height, end, 1000, 2);
        setWidget(parts.before, before);
        setWidget(parts.after, after);
        setWidget(parts.band, range.rect);
        const laser = laserBand(side, width, height, cursor, 2);
        setWidget(parts.laser, laser);
        if (this._calibrationTimeoutId !== 0) {
            try {
                GLib.source_remove(this._calibrationTimeoutId);
            } catch (error) {
                // already fired
            }
        }
        this._calibrationTimeoutId = GLib.timeout_add(
            GLib.PRIORITY_DEFAULT, duration + 200, () => {
                this._calibrationTimeoutId = 0;
                this._clearCalibration();
                return GLib.SOURCE_REMOVE;
            });
    }

    _startPointerTracking() {
        if (this._pointerTimerId !== 0)
            return;
        this._pointerTimerId = GLib.timeout_add(
            GLib.PRIORITY_DEFAULT, 33, () => this._emitPointer());
    }

    _stopPointerTracking() {
        if (this._pointerTimerId === 0)
            return;
        try {
            GLib.source_remove(this._pointerTimerId);
        } catch (error) {
            // The source already ran.
        }
        this._pointerTimerId = 0;
    }

    _emitPointer() {
        try {
            const [x, y] = global.get_pointer();
            for (const output of this._outputs) {
                if (x < output.x || y < output.y ||
                    x >= output.x + output.width ||
                    y >= output.y + output.height)
                    continue;
                const localX = Math.min(output.width - 1,
                    Math.max(0, Math.round(x - output.x)));
                const localY = Math.min(output.height - 1,
                    Math.max(0, Math.round(y - output.y)));
                this._dbus?.emit_signal(
                    'Pointer', new GLib.Variant('(qii)', [output.id, localX, localY]));
                break;
            }
        } catch (error) {
            logError(error, 'Limina: cannot report the pointer position');
        }
        return GLib.SOURCE_CONTINUE;
    }

    _clearCalibration() {
        this._stopPointerTracking();
        if (this._calibrationTimeoutId !== 0) {
            try {
                GLib.source_remove(this._calibrationTimeoutId);
            } catch (error) {
                // already fired
            }
            this._calibrationTimeoutId = 0;
        }
        if (this._calibrationOverlay) {
            try {
                this._calibrationOverlay.destroy();
            } catch (error) {
                logError(error, 'Limina: cannot destroy the calibration overlay');
            }
            this._calibrationOverlay = null;
        }
        this._calibrationParts = null;
        this._calibrationKey = "";
    }

    _showVisualCue(kind, output, side, x, y, durationMs) {
        this._clearVisualCue();

        const geometry = this._outputById.get(output);
        if (!geometry)
            return;
        const duration = Number(durationMs);
        if (!Number.isFinite(duration) || duration <= 0)
            return;
        const effectiveDuration = Math.round(Math.min(5000, Math.max(1, duration)));
        const width = Math.round(geometry.width);
        const height = Math.round(geometry.height);
        if (width < 1 || height < 1)
            return;

        const bands = [];
        let hasRing = false;
        let ringX = 0;
        let ringY = 0;
        if (kind === 'edge_flash') {
            const band = edgeBand(side, width, height);
            if (!band)
                return;
            bands.push(band);
        } else if (kind === 'identify_screen') {
            for (const candidate of VISUAL_SIDES) {
                const band = edgeBand(candidate, width, height);
                if (band)
                    bands.push(band);
            }
        } else if (kind === 'enter') {
            const band = edgeBand(side, width, height);
            if (!band)
                return;
            bands.push(band);
            ringX = Number(x);
            ringY = Number(y);
            if (!Number.isFinite(ringX) || !Number.isFinite(ringY))
                return;
            hasRing = true;
        } else {
            return;
        }

        const overlay = new St.Widget({
            reactive: false,
            can_focus: false,
            track_hover: false,
        });
        overlay.set_position(Math.round(geometry.x), Math.round(geometry.y));
        overlay.set_size(width, height);
        overlay.opacity = 0;

        for (const band of bands) {
            const widget = new St.Widget({
                reactive: false,
                can_focus: false,
                track_hover: false,
                style: `background-color: ${VISUAL_CUE_COLOR};`,
            });
            widget.set_position(band.x, band.y);
            widget.set_size(band.width, band.height);
            overlay.add_child(widget);
        }

        let ring = null;
        if (hasRing) {
            ring = new St.Widget({
                reactive: false,
                can_focus: false,
                track_hover: false,
                style: `border: ${VISUAL_RING_STROKE}px solid ${VISUAL_CUE_COLOR}; ` +
                    'border-radius: 999px; background-color: transparent;',
            });
            const radius = ringRadius(0);
            ring.set_position(Math.round(ringX - radius), Math.round(ringY - radius));
            ring.set_size(radius * 2, radius * 2);
            overlay.add_child(ring);
        }

        try {
            Main.layoutManager.uiGroup.add_child(overlay);
        } catch (error) {
            logError(error, 'Limina: cannot add the visual cue overlay');
            try {
                overlay.destroy();
            } catch (destroyError) {
                // The actor was never parented.
            }
            return;
        }

        this._visualOverlay = overlay;
        this._visualCue = {
            startedUs: GLib.get_monotonic_time(),
            durationMs: effectiveDuration,
            ring,
            x: ringX,
            y: ringY,
        };
        this._visualTimeoutId = GLib.timeout_add(
            GLib.PRIORITY_DEFAULT, VISUAL_TICK_MS, () => this._onVisualTick());
    }

    _onVisualTick() {
        const cue = this._visualCue;
        const overlay = this._visualOverlay;
        if (!cue || !overlay) {
            this._visualTimeoutId = 0;
            this._clearVisualCue();
            return GLib.SOURCE_REMOVE;
        }
        const elapsed = Math.max(0, Math.round(
            (GLib.get_monotonic_time() - cue.startedUs) / 1000));
        if (elapsed >= cue.durationMs) {
            this._visualTimeoutId = 0;
            this._clearVisualCue();
            return GLib.SOURCE_REMOVE;
        }
        const phase = elapsed / cue.durationMs;
        overlay.opacity = Math.round(cueAlpha(elapsed, cue.durationMs) * 255);
        if (cue.ring) {
            const radius = ringRadius(phase);
            cue.ring.set_position(
                Math.round(cue.x - radius), Math.round(cue.y - radius));
            cue.ring.set_size(radius * 2, radius * 2);
        }
        return GLib.SOURCE_CONTINUE;
    }

    _clearVisualCue() {
        if (this._visualTimeoutId !== 0) {
            try {
                GLib.source_remove(this._visualTimeoutId);
            } catch (error) {
                // The source already ran.
            }
            this._visualTimeoutId = 0;
        }
        if (this._visualOverlay) {
            try {
                this._visualOverlay.destroy();
            } catch (error) {
                logError(error, 'Limina: cannot destroy the visual cue overlay');
            }
            this._visualOverlay = null;
        }
        this._visualCue = null;
    }

    _restoreCursor() {
        this._applyCursor(false);
    }

    _applyCursor(hidden) {
        if (this._cursorHidden === hidden)
            return;

        // A root-cursor change alone does not hide the pointer over client
        // windows. Prefer Mutter's cursor tracker: newer releases expose
        // set_pointer_visible(), older ones expose inhibit/uninhibit.
        let tracker = null;
        try {
            tracker = global.backend?.get_cursor_tracker?.() ?? null;
        } catch (error) {
            tracker = null;
        }
        if (tracker) {
            try {
                if (typeof tracker.set_pointer_visible === 'function') {
                    tracker.set_pointer_visible(!hidden);
                    this._cursorHidden = hidden;
                    return;
                }
                if (typeof tracker.inhibit_cursor_visibility === 'function' &&
                    typeof tracker.uninhibit_cursor_visibility === 'function') {
                    if (hidden)
                        tracker.inhibit_cursor_visibility();
                    else
                        tracker.uninhibit_cursor_visibility();
                    this._cursorHidden = hidden;
                    return;
                }
            } catch (error) {
                logError(error, 'Limina: cursor tracker operation failed');
            }
        }

        // Last-resort root cursor; harmless where the tracker APIs exist.
        let cursor = null;
        if (hidden) {
            // Mutter has named the invisible cursor differently across
            // releases: INVISIBLE and BLANK in some, NONE in newer
            // Meta.Cursor enums.
            for (const name of ['INVISIBLE', 'BLANK', 'NONE']) {
                try {
                    const value = Meta.Cursor[name];
                    if (value !== undefined && value !== null) {
                        cursor = value;
                        break;
                    }
                } catch (error) {
                    // Enum member absent on this Mutter; try the next name.
                }
            }
        } else {
            try {
                cursor = Meta.Cursor.DEFAULT;
            } catch (error) {
                return;
            }
        }
        if (cursor === undefined || cursor === null)
            return;

        try {
            if (typeof global.display.set_cursor === 'function') {
                global.display.set_cursor(cursor);
                this._cursorHidden = hidden;
            }
        } catch (error) {
            logError(error, 'Limina: cannot change the cursor');
        }
    }
}

function cueAlpha(elapsedMs, durationMs) {
    if (durationMs <= 0 || elapsedMs >= durationMs)
        return 0;
    const t = elapsedMs / durationMs;
    const fadeIn = Math.min(t / 0.12, 1);
    const fadeOut = Math.pow(1 - t, 1.6);
    return Math.max(0, Math.min(1, fadeIn * fadeOut));
}

function ringRadius(phase) {
    const clamped = Math.max(0, Math.min(1, phase));
    return Math.round(VISUAL_RING_RADIUS * (0.55 + 0.65 * clamped));
}

function setWidget(widget, rect) {
    if (!widget || !rect) {
        if (widget)
            widget.visible = false;
        return;
    }
    widget.visible = true;
    widget.set_position(Math.round(rect.x), Math.round(rect.y));
    widget.set_size(Math.max(1, Math.round(rect.width)), Math.max(1, Math.round(rect.height)));
}

function rangeExtent(side, width, height) {
    return side === 'left' || side === 'right' ? height : width;
}

function edgeBandRange(side, width, height, start, end, thickness) {
    if (start >= end || end > 1000)
        return null;
    const extent = rangeExtent(side, width, height);
    const begin = Math.round(start * extent / 1000);
    const length = Math.max(1, Math.round((end - start) * extent / 1000));
    const size = Math.min(thickness, width, height);
    switch (side) {
    case 'left':
        return {x: 0, y: begin, width: size, height: length};
    case 'right':
        return {x: width - size, y: begin, width: size, height: length};
    case 'top':
        return {x: begin, y: 0, width: length, height: size};
    case 'bottom':
        return {x: begin, y: height - size, width: length, height: size};
    default:
        return null;
    }
}

function rangeBand(side, width, height, start, end, thickness) {
    const rect = edgeBandRange(side, width, height, start, end, thickness);
    if (!rect)
        return null;
    const extent = rangeExtent(side, width, height);
    return {
        rect,
        alongStart: Math.round(start * extent / 1000),
        alongEnd: Math.round(end * extent / 1000),
    };
}

function laserBand(side, width, height, cursor, thickness) {
    if (cursor < 0 || cursor > 1000)
        return null;
    const size = Math.min(thickness, width, height);
    const length = Math.min(34, side === 'left' || side === 'right' ? width : height);
    switch (side) {
    case 'left':
        return {x: 0, y: Math.round(cursor * height / 1000), width: length, height: size};
    case 'right':
        return {x: width - length, y: Math.round(cursor * height / 1000), width: length, height: size};
    case 'top':
        return {x: Math.round(cursor * width / 1000), y: 0, width: size, height: length};
    case 'bottom':
        return {x: Math.round(cursor * width / 1000), y: height - length, width: size, height: length};
    default:
        return null;
    }
}

function edgeBand(side, width, height) {
    if (width < 1 || height < 1)
        return null;
    const thickness = Math.min(VISUAL_EDGE_THICKNESS, width, height);
    switch (side) {
    case 'left':
        return {x: 0, y: 0, width: thickness, height};
    case 'right':
        return {x: width - thickness, y: 0, width: thickness, height};
    case 'top':
        return {x: 0, y: 0, width, height: thickness};
    case 'bottom':
        return {x: 0, y: height - thickness, width, height: thickness};
    default:
        return null;
    }
}
