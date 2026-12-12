// Limina GNOME Shell edge bridge.
//
// The extension never captures or injects input. It places Meta.Barriers on
// the outer edges of the workspace, reports crossings to the Limina session
// bridge over D-Bus, and can hide the local cursor while a remote node
// controls this display.

import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

import {buildEdgeSegments, normalizeOutputs} from './geometry.js';

const BUS_NAME = 'org.limina.GnomeShell';
const OBJECT_PATH = '/org/limina/GnomeShell';
const INTERFACE_NAME = 'org.limina.GnomeShell.Bridge';

// Re-arm a barrier even if Mutter fails to deliver its "left" signal (for
// example when a barrier is torn down while the pointer is held on it).
const LATCH_TIMEOUT_MS = 1500;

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
    <signal name="EdgeLeave"/>
    <method name="SetCursorHidden">
      <arg name="hidden" type="b" direction="in"/>
    </method>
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
