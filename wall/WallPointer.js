import TerminalScroller, { WheelStreamGate } from './terminalScroll.js';
import { edgeCursor, resizeFromDrag, lassoTouches, unionRect } from './wallLayout.js';
import { snapStep, snapMove, snapResize, snapTo } from './wallSnap.js';
import { invertsSnap, zoomsWheel, IS_MAC, blockSelects } from './chord.js';
import WallMouse from './WallMouse.js';

/** Pointer travel (CSS px) before a press becomes a drag instead of a click. */
const DRAG_SLOP_PX = 4;
/** A lasso takes a new point once the pointer is this far (CSS px) from its last one. */
const LASSO_STEP_PX = 3;
/** Smallest terminal a border drag can make. */
const MIN_SIZE = { minCols: 20, minRows: 5 };
/** A wheel event in lines (deltaMode 1) moves this many CSS px. */
const LINE_PX = 16;
/** A zoom wheel's delta (zoomsWheel) under this (CSS px) is a trackpad pinch, followed directly; at or over it, a mouse notch. */
const PINCH_MAX_DELTA = 50;
/** What the first, second and third of a run of presses selects (a fourth starts again). */
const CLICK_MODES = /** @type {const} */ (['cell', 'word', 'line']);

/**
 * WallPointer — every pointer gesture on the wall, as one state machine.
 *
 *   press on …                   click (no travel)             drag
 *   empty canvas (or middle)     drop focus + the selection    pan
 *   ⇧ + empty canvas             —                             lasso: what it touches joins the selection
 *   ⇧ + a terminal               add it to / take it out of    lasso (from there)
 *                                the selection
 *   a terminal's border          —                             resize (cells; left/top keep the far edge)
 *   a title bar                  focus                         move the terminal (a tiled member: drops
 *                                                              into the nearest tile, the group re-tiles)
 *   a map label                  focus + frame                 move the terminal
 *   a terminal's body            focus; clear its text         select text: a stream of cells (the press
 *                                selection                     focuses it, the same drag selects)
 *     … twice / three times      select a word / a line        whole words / whole lines
 *   ⇧ + a terminal's body        (⇧-click, above)              select text (a lasso starts off the body)
 *   Ctrl+Alt (⌘⌥ on macOS) +     focus                         select a block of columns (chord.js
 *     a terminal's body                                        blockSelects)
 *   ⌥ + anywhere on a terminal   focus                         move  (drawing-canvas move)
 *   middle on a terminal's body  paste the wall's selection    pan
 *                                clipboard into it
 *   a group's header             select the group's members    move the whole group
 *   a split's divider (the gap   —                             move the cut: both sides re-wrap
 *     between panes, or a pane's
 *     inner border)
 *   a split pane's outer border  focus                         resize the whole split (every pane re-wraps)
 *   a split pane's title bar     focus                         rearrange: dropped on another pane it trades
 *                                                              places with it, near that pane's edge it
 *                                                              docks beside it (also while its group is
 *                                                              fullscreen)
 *   ⌥ + a split pane             focus                         move the whole split
 *
 * Moves, resizes and group drags snap to the drafting grid while the `snap` knob is on (wallSnap.js
 * has the rule: a moved body's top-left lands on a crossing, a dragged edge on or just inside a
 * line); Ctrl (⌃) held while dragging inverts it, read as the drag goes — pressing or letting go of
 * it mid-drag re-places what's held. A tiled member's spot is its tile's: its drag and resize
 * don't snap (the group's header drag does, by the group's corner).
 *
 * First of all, a press on the FOCUSED terminal's body whose program reports the mouse is the
 * program's (WallMouse: presses, releases and drags for it, and any-event hover; Shift, and Alt on the
 * left button, keep the wall's), and so is a double-click there: there ⇧-drag selects text (Ghostty's
 * rule). Text selection (TerminalGrid: terminalSelection.js) follows the terminals' conventions —
 * Ghostty's, kitty's, WezTerm's: presses within `clickRepeatMs` and a few px of the last count up to a
 * triple click; a finished selection is copied as `copyOnSelect` says (TerminalWall.selectionMade).
 * A selection drag reads the pointer through WallCamera.toWorldInto and TerminalGrid.cellAt into
 * scratch, so a move allocates nothing of its own.
 *
 * A right-click (or, on macOS, a Ctrl+click — which is why ⌃ inverts snapping only once a drag is
 * under way there) is the menu's (WallMenu), never a gesture.
 *
 * A group's backdrop is canvas (it pans and lassoes). A title bar's hide / close buttons and the
 * selection's group button are DOM over the canvas and never reach here.
 *
 * Wheel, a canvas's convention: a plain wheel or two-finger swipe PANS, both axes, the content
 * moving as a scrolled page's would — except over the FOCUSED terminal, where it drives that
 * terminal's scrollback (`terminal.scroll`, with the pointer's cell: an alternate-screen program
 * gets the wheel itself, at that cell). With a zoom modifier (chord.js zoomsWheel, the `zoomKeys` knob) it
 * ZOOMS the canvas about the pointer, over a terminal or not: a small delta (a trackpad pinch, which
 * the browser sends as Ctrl+wheel) zooms directly with the fingers, a mouse notch glides in eased
 * steps (WallCamera.wheelZoomAt). The browser never page-zooms or scrolls.
 * Double-click a terminal's title bar: focus + frame (on its body a double-click is a word); a group's
 * header: frame the group; empty canvas: fit all.
 * Hover lights the border and sets the cursor (⌥ shows move).
 * A pointercancel or a lost pointer capture ends the gesture where it stands (no click), and so
 * does the gesture's terminal (or group) going away; either way the capture is given back.
 *
 * A member dragged within its group shows where it would land (`drop`, drawn by SelectionOverlay): a
 * split pane the rect it would take (marked refused where the panes wouldn't fit), a tiled member the
 * tile it would take.
 */
export default class WallPointer {
    /**
     * @param {import('./TerminalWall.js').default} wall
     * @param {import('./WallCamera.js').default} camera
     */
    constructor(wall, camera) {
        this.wall = wall;
        this.camera = camera;
        this.canvas = camera.canvas;
        this._drag = null;
        this._last = null;   // last pointer position, to re-evaluate the cursor when ⌥ changes
        /** The pointer for a program that hears the mouse. */
        this.mouse = new WallMouse(wall, camera);
        /** Proportional sub-line accumulator + discrete wheel-notch momentum stepper. */
        this._scroller = new TerminalScroller((id, lines, at) => {
            this.wall.router.execute(['terminal.scroll', id, String(lines), String(at.x), String(at.y)]);
        });
        /** Latches continuous wheel gestures and quenches leftover OS momentum across mode switches. */
        this._wheelGate = new WheelStreamGate();
        /** The last press on a terminal's body — its terminal, time and place, and how many it ends (a double / triple click). */
        this._clicks = { id: null, t: -Infinity, x: 0, y: 0, n: 0 };
        /** Scratch for a selection drag's pointer: its world point and its cell. */
        this._world = { x: 0, y: 0 };
        this._cell = { x: 0, y: 0, col: 0, row: 0 };
        this._h = {
            wheel: (e) => this._onWheel(e),
            down: (e) => this._onDown(e),
            move: (e) => this._onMove(e),
            up: (e) => this._onUp(e),
            cancel: (e) => this._onCancel(e),
            dbl: (e) => this._onDouble(e),
            key: (e) => {
                if ((e.key === 'Alt' || e.key === 'Shift') && !this._drag && this._last) this._hover({ ...this._last, altKey: e.altKey, shiftKey: e.shiftKey });
                this._snapKey(e);
            },
        };
    }

    install() {
        const c = this.canvas, h = this._h;
        c.addEventListener('wheel', h.wheel, { passive: false });
        c.addEventListener('pointerdown', h.down);
        c.addEventListener('dblclick', h.dbl);
        window.addEventListener('pointermove', h.move);
        window.addEventListener('pointerup', h.up);
        window.addEventListener('pointercancel', h.cancel);
        c.addEventListener('lostpointercapture', h.cancel);
        window.addEventListener('keydown', h.key);
        window.addEventListener('keyup', h.key);
    }

    uninstall() {
        const c = this.canvas, h = this._h;
        c.removeEventListener('wheel', h.wheel);
        c.removeEventListener('pointerdown', h.down);
        c.removeEventListener('dblclick', h.dbl);
        window.removeEventListener('pointermove', h.move);
        window.removeEventListener('pointerup', h.up);
        window.removeEventListener('pointercancel', h.cancel);
        c.removeEventListener('lostpointercapture', h.cancel);
        window.removeEventListener('keydown', h.key);
        window.removeEventListener('keyup', h.key);
        this._scroller.reset();
        this._wheelGate.reset();
        this.wall.selectionOverlay?.setLasso(null);
    }

    /** Advance any in-flight wheel-notch scroll momentum by `dt` seconds. */
    step(dt) {
        const id = this._scroller.activeId;
        if (id && !this.wall.isShown(id)) { this._scroller.reset(); return; }
        this._scroller.step(dt);
    }

    /** Wheel-notch lines are still gliding into a terminal: frames must keep coming. */
    get gliding() { return this._scroller.gliding; }

    /** Cancel any buffered terminal scroll momentum (e.g. when focus moves or a key is typed). */
    cancelScroll() { this._scroller.reset(); }

    /** Cancel synthetic scroll momentum AND absorb any active OS inertial wheel tail across a mode/frame jump. */
    quenchWheel(now) {
        this._scroller.reset();
        this._wheelGate.quench(now);
    }

    /** A gesture is in hand (the hover buttons wait). */
    get busy() { return !!this._drag; }

    /** Where the member being dragged within its group would land, world units, and whether it can; null when none is. */
    get drop() {
        const d = this._drag?.drop;
        return d ? { rect: d.rect, ok: d.fits ?? true } : null;
    }

    /** A lasso is being drawn. */
    get lassoing() { return this._drag?.kind === 'lasso'; }

    /** A map label was pressed: a click frames its terminal, a drag moves it. */
    pressLabel(id, e) {
        if (e.button !== 0) return;
        this._start(e, { kind: 'press', id, clickFrames: true });
    }

    // ── gestures ──────────────────────────────────────────────────────────────

    _start(e, gesture) {
        const p = this.camera.toWorld(e.clientX, e.clientY);
        const grid = gesture.id ? this.wall.terminal(gesture.id) : null;
        this._drag = {
            pointerId: e.pointerId, captured: false,
            startX: e.clientX, startY: e.clientY, startWorld: p,
            camStart: { x: this.camera.camera.position.x, y: this.camera.camera.position.y },
            startPos: grid ? { x: grid.position.x, y: grid.position.y } : null,
            moved: false,
            ...gesture,
        };
    }

    _onDown(e) {
        if (this._drag?.kind === 'program') return;   // another button joining the program's gesture comes as a move
        const fs = this.wall.fullscreen;
        const fsActive = !!(fs?.active ?? fs?.id);
        const at = this.wall.hit(this.camera.toWorld(e.clientX, e.clientY));
        if (this.mouse.down(e, at)) {
            e.preventDefault();   // the program's: no middle-click autoscroll, no back/forward navigation
            if (!fsActive) this.camera.target = null;
            this._start(e, { kind: 'program' });
            this.canvas.setPointerCapture(e.pointerId);
            this._drag.captured = true;
            return;
        }
        if (e.button !== 0 && e.button !== 1) return;
        if (IS_MAC && e.ctrlKey && e.button === 0) return;   // macOS: Ctrl+click is the secondary click (the menu's)
        if (fsActive) {
            // Single-pane fullscreen: bezel clicks keep focus on `fsId`, no move/resize/pan.
            if (fs?.mode !== 'group') {
                const fsId = fs.id;
                if (this.wall.focusedId !== fsId) this.wall.focus(fsId);
                if (!at || at.id !== fsId) return;
                if (e.button === 1) this._start(e, { kind: 'fsPaste', id: fsId });
                else if (e.shiftKey) this._start(e, { kind: 'text', id: fsId, block: false, mode: 'cell', selecting: false, ...this._anchor(fsId, e) });
                else if (e.altKey && !blockSelects(e)) return;
                else this._startText(e, fsId, blockSelects(e));
                this.canvas.setPointerCapture(e.pointerId);
                this._drag.captured = true;
                return;
            }
            // Group fullscreen: bezel clicks never blur or pan; split dividers drag; freeform panes move & resize.
            if (!at) return;
            if (e.button === 1) {
                if (at.id && at.part === 'body') {
                    this._start(e, { kind: 'fsPaste', id: at.id });
                    this.canvas.setPointerCapture(e.pointerId);
                    this._drag.captured = true;
                }
                return;
            }
            if (at.part === 'divider') {
                this._start(e, { kind: 'divider', group: at.group, path: at.divider.path, axis: at.divider.axis });
                this.canvas.setPointerCapture(e.pointerId);
                this._drag.captured = true;
                return;
            }
            if (!at.id) return;
            const freeform = fs.groupLayout === 'freeform';
            if (freeform && at.part === 'edge') {
                const grid = this.wall.terminal(at.id);
                this._start(e, {
                    kind: 'resize', id: at.id, edges: at.edges, stride: grid.cellStride,
                    start: { cols: grid.cols, rows: grid.rows }, last: { cols: grid.cols, rows: grid.rows },
                });
                this.wall.focus(at.id);
            } else if (freeform && (at.part === 'title' || (e.altKey && !blockSelects(e)))) {
                this._start(e, { kind: 'press', id: at.id });
            } else if (at.part === 'title' && fs.groupLayout === 'split') {
                this._start(e, { kind: 'pane', id: at.id });
            } else if (at.part === 'title') {
                if (this.wall.focusedId !== at.id) this.wall.focus(at.id);
                return;
            } else if (e.shiftKey) {
                if (this.wall.focusedId !== at.id) this.wall.focus(at.id);
                this._start(e, { kind: 'text', id: at.id, block: false, mode: 'cell', selecting: false, ...this._anchor(at.id, e) });
            } else if (e.altKey && !blockSelects(e)) {
                if (this.wall.focusedId !== at.id) this.wall.focus(at.id);
                return;
            } else {
                this._startText(e, at.id, blockSelects(e));
            }
            this.canvas.setPointerCapture(e.pointerId);
            this._drag.captured = true;
            return;
        }
        this.camera.target = null;
        const hit = e.button === 0 ? at : null;
        if (e.button === 0 && e.shiftKey) {
            if (hit?.id) this._start(e, { kind: 'shift', id: hit.id, ...(hit.part === 'body' ? this._anchor(hit.id, e) : null) });
            else this._start(e, { kind: 'lasso', points: [{ x: e.clientX, y: e.clientY }] });
        } else if (!hit) this._start(e, { kind: 'pan', pasteInto: e.button === 1 && at?.part === 'body' ? at.id : null });
        else if (hit.part === 'divider') this._start(e, { kind: 'divider', group: hit.group, path: hit.divider.path, axis: hit.divider.axis });
        else if (hit.group) this._start(e, { kind: 'group', group: hit.group, groupDrag: this.wall.groups.dragStart(hit.group) });
        else if (hit.part === 'body' && (!e.altKey || blockSelects(e))) this._startText(e, hit.id, blockSelects(e));
        else if (hit.part === 'title' && !e.altKey && this.wall.groups.splits(hit.id)) this._start(e, { kind: 'pane', id: hit.id });
        else if (e.altKey && this.wall.groups.splits(hit.id)) {
            // ⌥ on a pane moves its whole split; a click (no travel) just gives it the keys.
            const gid = this.wall.groups.groupOf(hit.id);
            this._start(e, { kind: 'group', group: gid, groupDrag: this.wall.groups.dragStart(gid), pane: hit.id });
        } else if (e.altKey || hit.part === 'title') this._start(e, { kind: 'press', id: hit.id });
        else if (hit.part === 'edge' && this.wall.groups.splits(hit.id)) {
            const s = this.wall.groups.splitEdge(hit.id, hit.edges);
            if (s.divider) this._start(e, { kind: 'divider', group: s.gid, path: s.divider.path, axis: s.divider.axis });
            else this._start(e, { kind: 'splitResize', group: s.gid, edges: s.outer, startRect: this.wall.groups.splitRect(s.gid) });
            this.wall.focus(hit.id);
        } else if (hit.part === 'edge') {
            const grid = this.wall.terminal(hit.id);
            this._start(e, {
                kind: 'resize', id: hit.id, edges: hit.edges, stride: grid.cellStride,
                start: { cols: grid.cols, rows: grid.rows }, last: { cols: grid.cols, rows: grid.rows },
            });
            this.wall.focus(hit.id);
        }
        this.canvas.setPointerCapture(e.pointerId);
        this._drag.captured = true;
    }

    /**
     * A press on a terminal's body: focus it, and count it against the last press (a double or triple
     * click). A single press clears the terminal's text selection (its drag starts a new one, once it
     * travels); a double or triple press selects the word or line under it at once.
     * @param {PointerEvent} e @param {string} id @param {boolean} block
     */
    _startText(e, id, block) {
        const wall = this.wall;
        if (wall.focusedId !== id) wall.focus(id);
        const c = this._clicks, t = e.timeStamp ?? 0;
        const again = c.id === id && t - c.t <= wall.config.clickRepeatMs && Math.hypot(e.clientX - c.x, e.clientY - c.y) <= DRAG_SLOP_PX;
        c.n = again ? (c.n % CLICK_MODES.length) + 1 : 1;
        c.id = id; c.t = t; c.x = e.clientX; c.y = e.clientY;
        const mode = CLICK_MODES[c.n - 1];
        this._start(e, { kind: 'text', id, block: block && mode === 'cell', mode, selecting: mode !== 'cell', ...this._anchor(id, e) });
        const grid = wall.terminal(id);
        if (mode === 'cell') grid.clearSelection();
        else grid.selectStart(this._drag.ax, this._drag.ay, { mode });
    }

    /**
     * The press's point in terminal `id`'s cells (a selection's anchor), measuring the canvas for the
     * drag's moves.
     * @param {string} id @param {{ clientX: number, clientY: number }} e
     */
    _anchor(id, e) {
        this.camera.measure();
        const at = this._cellOf(this.wall.terminal(id), e);
        return { ax: at.x, ay: at.y };
    }

    /**
     * The pointer over a terminal, in its cells (cellAt: fractional, clamped to the grid), into scratch.
     * @param {import('@glyph3d/core/collections/TerminalGrid.js').default} grid @param {{ clientX: number, clientY: number }} e
     */
    _cellOf(grid, e) {
        const w = this.camera.toWorldInto(e.clientX, e.clientY, this._world);
        return grid.cellAt((w.x - grid.position.x) / grid.scale.x, (w.y - grid.position.y) / grid.scale.y, this._cell);
    }

    /** A selection drag moved: once it travels, the selection runs from the press to the pointer. */
    _textMove(d, e) {
        const grid = this.wall.terminal(d.id);
        if (!grid) { this._end(); return; }   // its terminal went away mid-drag
        if (!d.selecting) {
            if (!d.moved) return;
            grid.selectStart(d.ax, d.ay, { mode: 'cell', block: d.block });
            d.selecting = true;
        }
        const at = this._cellOf(grid, e);
        grid.selectExtend(at.x, at.y);
    }

    /** End the gesture in hand: drop it and give back the pointer capture it took. */
    _end() {
        const d = this._drag;
        this._drag = null;
        if (d?.captured && this.canvas.hasPointerCapture(d.pointerId)) this.canvas.releasePointerCapture(d.pointerId);
        if (d?.kind === 'lasso') this.wall.selectionOverlay.setLasso(null);
        return d;
    }

    /**
     * The browser took the pointer away (pointercancel — a touch turned into a scroll, the window lost
     * it) or its capture went (lostpointercapture). The gesture ends where it is: no click, no lasso
     * selection, and a terminal (or group) it already moved keeps — and remembers — its new spot.
     */
    _onCancel(e) {
        const d = this._drag;
        if (!d || d.pointerId !== e.pointerId) return;
        this._end();
        if (d.kind === 'program') { this.mouse.cancel(); return; }
        if ((d.kind === 'press' || d.kind === 'resize') && d.moved && this.wall.terminal(d.id)) this._settle(d);
        if (d.kind === 'pane' && d.moved && this.wall.terminal(d.id)) this.wall.groups.relayoutOf(d.id);   // back to its own pane
        if (d.kind === 'group' && d.moved) this.wall.groups.dragEnd(d.groupDrag);
    }

    _onMove(e) {
        this._last = { clientX: e.clientX, clientY: e.clientY };   // (modifiers come from the key event that re-hovers)
        const d = this._drag;
        if (!d) { this._hover(e); return; }
        if (d.kind === 'program') { this.mouse.move(e); return; }
        if (Math.hypot(e.clientX - d.startX, e.clientY - d.startY) > DRAG_SLOP_PX) d.moved = true;
        if (d.kind === 'pan') {
            const z = this.camera.zoom;
            this.camera.moveTo(d.camStart.x - (e.clientX - d.startX) / z, d.camStart.y + (e.clientY - d.startY) / z);
            return;
        }
        if (d.kind === 'shift') {
            if (!d.moved) return;
            if (d.ax !== undefined && this.wall.terminal(d.id)) {
                // A ⇧-press on a terminal's body that travels selects its text (over a program that
                // reports the mouse too: Ghostty's Shift), focusing it.
                d.kind = 'text'; d.block = false; d.selecting = false;
                if (this.wall.focusedId !== d.id) this.wall.focus(d.id);
            } else {
                d.kind = 'lasso';   // off the body (its bar, its border): a lasso from where it started
                d.points = [{ x: d.startX, y: d.startY }];
            }
        }
        if (d.kind === 'text') { this._textMove(d, e); return; }
        if (d.kind === 'lasso') {
            const last = d.points[d.points.length - 1];
            if (Math.hypot(e.clientX - last.x, e.clientY - last.y) >= LASSO_STEP_PX) d.points.push({ x: e.clientX, y: e.clientY });
            if (d.moved) this.wall.selectionOverlay.setLasso(d.points);
            return;
        }
        const p = this.camera.toWorld(e.clientX, e.clientY);
        const dx = p.x - d.startWorld.x, dy = p.y - d.startWorld.y;
        if (d.kind === 'divider') {
            if (!d.moved) return;   // a click's wobble moves nothing
            if (!this.wall.store.group(d.group)) { this._end(); return; }   // the split went mid-drag
            this.wall.groups.dragDivider(d.group, d.path, d.axis === 'x' ? p.x : p.y);
            return;
        }
        if (d.kind === 'splitResize') {
            if (!d.moved) return;   // a click's wobble moves nothing
            if (!this.wall.store.group(d.group)) { this._end(); return; }
            this.wall.groups.resizeSplit(d.group, this._splitRectFor(d, dx, dy, e));
            return;
        }
        if (d.kind === 'group') {
            if (!this.wall.store.group(d.group)) { this._end(); return; }   // the group went mid-drag
            if (d.moved) {
                if (!d.raised) { d.raised = true; this.wall.bringGroupToFront?.(d.group); }
                const s = this._snapGroup(d, dx, dy, e);
                this.wall.groups.dragTo(d.groupDrag, s.x, s.y);
            }
            return;
        }
        const grid = this.wall.terminal(d.id);
        if (!grid) { this._end(); return; }   // its terminal went away mid-drag
        if (d.kind === 'pane') {
            if (!d.moved) return;   // a click's wobble moves nothing
            if (!this.wall.groups.splits(d.id)) { this._end(); return; }   // it left its split mid-drag
            if (!d.raised) { d.raised = true; this.wall.bringToFront?.(d.id); }
            grid.position.x = d.startPos.x + dx;
            grid.position.y = d.startPos.y + dy;
            d.drop = this.wall.groups.paneDrop(d.id, p);
        } else if (d.kind === 'press' && d.moved) {
            if (!d.raised) { d.raised = true; this.wall.bringToFront?.(d.id); }
            const s = this._snapPress(d, dx, dy, e);
            grid.position.x = d.startPos.x + dx + s.x;
            grid.position.y = d.startPos.y + dy + s.y;
            if (this.wall.groups.tiles(d.id)) d.drop = this.wall.groups.tileDrop(d.id);
        } else if (d.kind === 'resize') {
            const step = this._snapStep(d, e);
            d.startRect ??= this.wall.terminalRect(d.id);   // first move: nothing has resized yet
            if (step && !d.moved) return;   // a snapped edge jumps to its line: not for a click's wobble
            const r = step ? snapResize(d.edges, d.startRect, d.start, d.stride, dx, dy, MIN_SIZE, step)
                : resizeFromDrag(d.edges, d.start, d.stride, dx, dy, MIN_SIZE);
            if (r.cols !== d.last.cols || r.rows !== d.last.rows) {
                d.last = { cols: r.cols, rows: r.rows };
                this.wall.router.execute(['terminal.resize', d.id, String(r.cols), String(r.rows)]);
            }
            // A tiled member's spot is its tile's: the group re-tiles as it resizes.
            if (!this.wall.groups.tiles(d.id)) {
                grid.position.x = d.startPos.x + r.shiftX;
                grid.position.y = d.startPos.y + r.shiftY;
            }
        }
    }

    _onUp(e) {
        const d = this._drag;
        if (!d || d.pointerId !== e.pointerId) return;
        this._end();
        if (d.kind === 'program') { this.mouse.up(e); return; }
        if (d.kind === 'fsPaste') {
            if (!d.moved && this.wall.terminal(d.id) && this.wall.selectionClipboard) this.wall.run(['wall.paste', d.id, 'selection']);
            return;
        }
        if (d.kind === 'pan') {
            if (d.moved) return;
            if (d.pasteInto) { if (this.wall.terminal(d.pasteInto) && this.wall.selectionClipboard) this.wall.run(['wall.paste', d.pasteInto, 'selection']); return; }
            this.wall.focus(null); this.wall.run(['wall.select', 'none']);
            return;
        }
        if (d.kind === 'lasso') { if (d.moved) this._lassoSelect(d.points); return; }
        if (d.kind === 'divider' || d.kind === 'splitResize') return;   // each step already re-wrapped and saved
        if (d.kind === 'group') {
            if (!this.wall.store.group(d.group)) return;
            if (d.moved) this.wall.groups.dragEnd(d.groupDrag);
            else if (d.pane) this.wall.focus(d.pane);
            else {
                this.wall.bringGroupToFront?.(d.group);
                this.wall.run(['wall.select', ...this.wall.groups.shownMembers(d.group)]);
            }
            return;
        }
        if (!this.wall.terminal(d.id)) return;   // its terminal went away
        if (d.kind === 'shift') { this.wall.run(['wall.select.toggle', d.id]); return; }
        if (d.kind === 'text') { if (d.selecting && this.wall.terminal(d.id).hasSelection) this.wall.selectionMade(d.id); return; }
        if (d.kind === 'pane') {
            if (!d.moved) { if (this.wall.focusedId !== d.id) this.wall.focus(d.id); return; }
            if (this.wall.groups.splits(d.id)) this.wall.groups.dropPane(d.id, this.camera.toWorld(e.clientX, e.clientY));
            return;
        }
        if (d.kind === 'press' && !d.moved) { this.wall.focus(d.id, { frame: !!d.clickFrames }); return; }
        if (d.kind === 'press' || d.kind === 'resize') this._settle(d);
    }

    /** A move or resize is done: a tiled member drops into its nearest tile; anything else keeps its spot. */
    _settle(d) {
        if (d.kind === 'press' && this.wall.groups.tiles(d.id)) this.wall.groups.dropMember(d.id);
        else if (this.wall.groups.tiles(d.id)) this.wall.groups.relayoutOf(d.id);
        else this.wall.rememberPosition(d.id);
    }

    /** A lasso was let go: every shown terminal whose window it touches joins the selection. */
    _lassoSelect(points) {
        const poly = points.map((p) => this.camera.toWorld(p.x, p.y));
        const touched = this.wall.canvasOrder().filter((id) => lassoTouches(poly, this.wall.windowRect(id)));
        if (touched.length) this.wall.run(['wall.select.add', ...touched]);
    }

    _onDouble(e) {
        if (this.wall.fullscreen?.active ?? this.wall.fullscreen?.id) return;
        if (e.shiftKey) return;   // ⇧-clicks are selection
        const hit = this.wall.hit(this.camera.toWorld(e.clientX, e.clientY));
        if (this.mouse.claims(e, hit)) return;   // the program's double-click (its two presses went to it)
        if (hit?.group) this.wall.run(['wall.group.frame', hit.group]);
        else if (hit?.part === 'title') this.wall.focus(hit.id, { frame: true });   // (on the body: a word — _startText counts the clicks)
        else if (!hit) this.wall.fitAll();
    }

    _onWheel(e) {
        e.preventDefault();
        // The deltas before deltaMode: Firefox reports lines only to a listener that reads the mode first.
        const rawX = e.deltaX, rawY = e.deltaY;
        const px = e.deltaMode === 1 ? LINE_PX : e.deltaMode === 2 ? (this.camera.view?.h ?? 600) : 1;
        const dx = rawX * px, dy = rawY * px;
        const rawZoom = zoomsWheel(e, this.wall.config.zoomKeys);
        const now = e._now ?? (typeof performance !== 'undefined' ? performance.now() : Date.now());
        const gate = this._wheelGate.accept(dx, dy, { zoom: rawZoom, ctrlKey: !!e.ctrlKey, now });
        if (!gate.ok) return;
        const zoom = gate.zoom;

        const fs = this.wall.fullscreen;
        if (fs?.active ?? fs?.id) {
            // Fullscreen disallows camera zoom and pan: plain wheels scroll the hovered fullscreen pane (else focused).
            if (zoom) return;
            let scrollId = fs.mode === 'group' ? null : fs.id;
            if (!scrollId) {
                const hit = this.wall.hit(this.camera.toWorld(e.clientX, e.clientY));
                scrollId = hit?.id ?? (this.wall.focusedId && fs.has?.(this.wall.focusedId) ? this.wall.focusedId : fs.elevatedIds?.()[0]);
            }
            if (scrollId) this._scrollTerminal(scrollId, rawY, e.deltaMode, e, now);
            return;
        }
        if (!zoom) {
            const focused = this.wall.focusedId;
            let hitFocused = null;
            if (focused && (typeof this.wall.isShown !== 'function' || this.wall.isShown(focused))) {
                const r = this.wall.terminalRect(focused);
                const p = this.camera.toWorld(e.clientX, e.clientY);
                if (p.x >= r.minX && p.x <= r.maxX && p.y >= r.minY && p.y <= r.maxY) hitFocused = focused;
            }
            const target = this._wheelGate.canvasTarget(e.clientX, e.clientY, hitFocused);
            if (target.kind === 'terminal') {
                if (this.wall.focusedId === target.id && (typeof this.wall.isShown !== 'function' || this.wall.isShown(target.id))) {
                    this._scrollTerminal(target.id, rawY, e.deltaMode, e, now);
                }
                return;
            }
            this.camera.panBy(dx, dy);
            return;
        }
        if (!dy) return;
        if (Math.abs(dy) < PINCH_MAX_DELTA) this.camera.zoomAt(e.clientX, e.clientY, Math.exp(-dy * 0.01));
        else this.camera.wheelZoomAt(e.clientX, e.clientY, dy);
    }

    _scrollTerminal(id, rawY, deltaMode, e, now) {
        if (!rawY) return;
        const grid = this.wall.terminal(id);
        const rowPx = grid?.cellStride ? grid.cellStride.y * this.camera.zoom : null;
        const at = this.mouse.cellOf(id, e);
        this._scroller.wheel(id, rawY, deltaMode, at, {
            rowPx,
            rows: grid?.rows ?? 24,
            multiplier: this.wall.config.scrollMultiplier ?? 1,
            now,
            glide: !!this.wall._running,
        });
    }

    _hover(e) {
        const hit = this.wall.hit(this.camera.toWorld(e.clientX, e.clientY));
        const fs = this.wall.fullscreen;
        if (fs?.active ?? fs?.id) {
            if (fs.mode === 'group') {
                this.wall.setHovered(hit?.id ?? null);
                this.mouse.hover(e, hit);
                const freeform = fs.groupLayout === 'freeform';
                this.canvas.style.cursor = !hit || this.mouse.claims({ button: 0, shiftKey: !!e.shiftKey, altKey: !!e.altKey }, hit) ? 'default'
                    : hit.part === 'divider' ? (hit.divider.axis === 'x' ? 'col-resize' : 'row-resize')
                    : freeform && ((e.altKey && !blockSelects(e)) || hit.part === 'title') ? 'move'
                    : freeform && hit.part === 'edge' ? edgeCursor(hit.edges)
                    : hit.part === 'title' ? 'pointer' : 'text';
                return;
            }
            this.wall.setHovered(null);
            this.mouse.hover(e, hit);
            this.canvas.style.cursor = !hit || this.mouse.claims({ button: 0, shiftKey: !!e.shiftKey, altKey: !!e.altKey }, hit) ? 'default' : 'text';
            return;
        }
        this.wall.setHovered(hit?.id ?? null);
        this.mouse.hover(e, hit);
        this.canvas.style.cursor = !hit ? (e.shiftKey ? 'crosshair' : 'grab')
            : this.mouse.claims({ button: 0, shiftKey: !!e.shiftKey, altKey: !!e.altKey }, hit) ? 'default'   // the program's pointer
            : hit.part === 'divider' ? (hit.divider.axis === 'x' ? 'col-resize' : 'row-resize')
            : hit.group ? 'move'
            : e.shiftKey ? 'copy'
            : (e.altKey && !blockSelects(e)) || hit.part === 'title' ? 'move'
            : hit.part === 'edge' ? this._edgeCursor(hit) : 'text';
    }

    /** A border's cursor: a split pane's inner edge drags its divider, its outer edge the split. */
    _edgeCursor(hit) {
        if (!this.wall.groups.splits(hit.id)) return edgeCursor(hit.edges);
        const s = this.wall.groups.splitEdge(hit.id, hit.edges);
        if (s.divider) return s.divider.axis === 'x' ? 'col-resize' : 'row-resize';
        return edgeCursor(s.outer);
    }

    /**
     * A split's rect as its outer edges are dragged (dx, dy world units from the press): the dragged
     * edges move, snapped to the grid as a terminal's border is (the snap modifier inverts it).
     */
    _splitRectFor(d, dx, dy, e) {
        const r = { ...d.startRect }, ed = d.edges;
        if (ed.left) r.minX += dx;
        if (ed.right) r.maxX += dx;
        if (ed.top) r.maxY += dy;
        if (ed.bottom) r.minY += dy;
        const step = this.wall.config.snap === invertsSnap(e) ? 0 : snapStep(this.wall.config, this.camera.zoom);
        if (step) {
            if (ed.left) r.minX = snapTo(r.minX, step);
            if (ed.right) r.maxX = snapTo(r.maxX, step);
            if (ed.top) r.maxY = snapTo(r.maxY, step);
            if (ed.bottom) r.minY = snapTo(r.minY, step);
        }
        return r;
    }

    // ── snapping ──────────────────────────────────────────────────────────────

    /**
     * The grid step this drag snaps to now, or 0 when it doesn't: the `snap` knob, inverted while the
     * snap modifier is held; never for a tiled member (its spot is its tile's).
     * @param {{ kind: string, id?: string }} d @param {{ ctrlKey: boolean }} e
     */
    _snapStep(d, e) {
        if (this.wall.config.snap === invertsSnap(e)) return 0;
        if (d.id && this.wall.groups.tiles(d.id)) return 0;
        return snapStep(this.wall.config, this.camera.zoom);
    }

    /** The extra shift that puts a moved body's top-left on the grid ({0, 0} when not snapping). */
    _snapPress(d, dx, dy, e) {
        d.startRect ??= this.wall.terminalRect(d.id);   // first move: the terminal is still where it started
        const step = this._snapStep(d, e);
        if (!step) return { x: 0, y: 0 };
        const r = d.startRect;
        return snapMove({ minX: r.minX + dx, maxX: r.maxX + dx, minY: r.minY + dy, maxY: r.maxY + dy }, step);
    }

    /** A group drag's delta, snapped so the group's top-left body corner (its shown members') lands on the grid. */
    _snapGroup(d, dx, dy, e) {
        if (d.groupCorner === undefined) {   // first move: the members are still where they started
            const u = unionRect(this.wall.groups.shownMembers(d.group).map((id) => this.wall.terminalRect(id)));
            d.groupCorner = u ? { x: u.minX, y: u.maxY } : null;
        }
        const step = this._snapStep(d, e), c = d.groupCorner;
        return step && c ? { x: snapTo(c.x + dx, step) - c.x, y: snapTo(c.y + dy, step) - c.y } : { x: dx, y: dy };
    }

    /** The snap modifier went down or up mid-drag: re-place what's held as if the pointer moved. */
    _snapKey(e) {
        const d = this._drag;
        if (e.key !== 'Control' || !d || !this._last || !(d.kind === 'press' || d.kind === 'resize' || d.kind === 'group')) return;
        this._onMove(/** @type {PointerEvent} */ ({ ...this._last, ctrlKey: e.ctrlKey }));
    }
}
