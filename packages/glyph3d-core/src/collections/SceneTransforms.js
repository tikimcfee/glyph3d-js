/**
 * SceneTransforms — the scene's world matrices recomputed where something moved, not across the
 * whole tree every frame.
 *
 * three's `scene.updateMatrixWorld()` composes every node's matrix and multiplies it into its
 * world matrix every frame, moved or not, and the cost is the visit itself: thousands of
 * heap-scattered objects touched per frame for a tree that, at rest, has nothing to recompute.
 * Here a WRITE marks instead:
 *
 *   - position / scale — a tracked node's vectors are TrackedVector3s, whose x, y, z setters mark;
 *     a write of an unchanged value is not a change
 *   - quaternion / rotation — three's own change hooks (the ones that keep the two in sync); a
 *     write that leaves the quaternion as it was is not a change either
 *   - joining a parent
 *
 * A mark flags the node and every ancestor up to the first one already flagged. The walk — this
 * scene's `updateMatrixWorld`, which three's renderer calls once per render — enters only flagged
 * subtrees, recomputes what was marked (and everything under it, as three would), and clears the
 * flags. At rest it visits the root and stops. Every node in the scene is tracked: the scene's
 * tree is instrumented once, and each node instruments what joins it.
 *
 * A node is tracked as it joins the scene: its position and scale vectors are swapped for tracked
 * ones holding the same values. The vectors it had are frozen, so a write through a reference
 * taken before it joined throws instead of moving nothing. (Converting the vectors in place would
 * keep such references live, but drops them — and the nodes — into V8's slow dictionary mode.)
 *
 * Three shapes are handed to three's own `updateMatrixWorld(true)` every walk, as three's walk
 * treated every node: a node whose class overrides it (a camera keeps its inverse there), a node
 * with `matrixAutoUpdate` off (its `.matrix` is written by hand), and a node with a `pivot`. Each
 * is judged as it joins.
 *
 * What the walk doesn't see, on a node already in the scene: `matrixAutoUpdate` switched off (or
 * `matrixWorldAutoUpdate` back on), a pivot set, `matrixWorldNeedsUpdate = true` (three's own
 * updateMatrix raises it every compose, so it can't mark), `Object3D.copy` onto the node (it copies
 * the world matrix too), and quaternion writes that skip three's hook (`setFromEuler(e, false)`,
 * `_x` …). Set those before the node joins, or write the pose. `verifyTransforms(scene)` recomputes
 * every world matrix from scratch and names the nodes that disagree (`scene.transforms`).
 *
 * A TrackedVector3 reports Vector3 as its constructor (r3f's applyProps copies into a vector only
 * when the constructors match; three's clone paths then make plain vectors), but its components
 * are accessors: a spread, Object.keys or structuredClone of one sees no x, y, z — JSON does.
 *
 * Pick passes and anything else that turns `scene.matrixWorldAutoUpdate` off skip the walk, as
 * they skip three's.
 *
 * The same marks answer "is this object in the scene, and shown?" without walking its ancestors
 * every frame: `rootOf(obj)` / `isShown(obj)` walk once and keep the answer until the SHOW
 * GENERATION moves — any node's `visible` flipping, or any tracked node gaining or losing a child.
 * To see `visible` flip, this module makes `Object3D.prototype.visible` an accessor when it loads
 * (three's constructor sets it through the setter, so every object keeps one shape); an object
 * made before that carries its own `visible` and is converted as it joins the scene.
 */

import * as THREE from 'three';

const DIRTY = Symbol('transformDirty');     // this node's pose changed: recompose, rebuild its subtree's world
const SUB = Symbol('transformSub');         // something below changed: the walk enters
const TRACKED = Symbol('transformTracked');
const ALWAYS = Symbol('transformAlways');   // the walk hands this node to three every time
const OWNER = Symbol('transformOwner');     // on a tracked vector / quaternion / euler: its node
const PREV = Symbol('transformPrev');       // on a tracked quaternion / euler: three's sync hook
const X = Symbol('x'), Y = Symbol('y'), Z = Symbol('z');
const QX = Symbol('qx'), QY = Symbol('qy'), QZ = Symbol('qz'), QW = Symbol('qw');   // on a node: the quaternion it last reported

const BASE_UPDATE_MATRIX_WORLD = THREE.Object3D.prototype.updateMatrixWorld;

// `visible` as a prototype accessor. Its value lives under a string key, not a symbol: read from
// sites that see many classes (three's projectObject), a symbol-keyed getter costs ~4× a plain
// property, a string-keyed one ~2×. A hot reload re-running this module keeps the same key.
const VISIBLE = '_visibleFlag';
const REACH_GEN = Symbol('reachGeneration'), REACH_ROOT = Symbol('reachRoot'), REACH_SHOWN = Symbol('reachShown');
const ON_CHANGE = Symbol('transformOnChange');   // on a tracked root: who hears that it changed
let _showGeneration = 0;
/** Who hears the show generation move (each SceneTransforms' onChange). @type {Set<() => void>} */
const _showListeners = new Set();
function bumpShow() {
    _showGeneration++;
    for (const fn of _showListeners) fn();
}
Object.defineProperty(THREE.Object3D.prototype, 'visible', {
    get() { return this[VISIBLE]; },
    set(v) {
        const was = this[VISIBLE];
        this[VISIBLE] = v;
        if (was !== v && was !== undefined) bumpShow();
    },
    enumerable: true,
    configurable: true,
});

/** Moves whenever any object's `visible` flips or any tracked node gains or loses a child. */
export function showGeneration() { return _showGeneration; }

/** @param {any} obj - an Object3D carrying the reach marks */
function reach(obj) {
    if (obj[REACH_GEN] === _showGeneration) return obj;
    let shown = true, o = obj;
    for (; o.parent !== null; o = o.parent) if (!o.visible) shown = false;
    obj[REACH_GEN] = _showGeneration;
    obj[REACH_ROOT] = o;
    obj[REACH_SHOWN] = shown && o.visible;
    return obj;
}

/**
 * The root `obj` hangs under (the scene, when it's in one) — walked once per show generation.
 * @param {THREE.Object3D} obj
 * @returns {THREE.Object3D}
 */
export function rootOf(obj) { return reach(obj)[REACH_ROOT]; }

/**
 * Whether `obj`, every ancestor and its root are visible — walked once per show generation.
 * @param {THREE.Object3D} obj
 */
export function isShown(obj) { return reach(obj)[REACH_SHOWN]; }

/**
 * Whether a SceneTransforms tracks this scene — the structure marks `rootOf` / `isShown` rely on.
 * @param {THREE.Object3D} scene
 */
export function isTracked(scene) { return /** @type {any} */ (scene)[TRACKED] === true; }

/** @param {any} o - a tracked node */
function mark(o) {
    if (o[DIRTY]) return;            // its ancestors are flagged already
    o[DIRTY] = true;
    if (o.parent === null) o[ON_CHANGE]?.();
    else flagUp(o.parent);
}

/** Flags `p` and its ancestors up to the first one flagged; reaching the root (once a walk) tells
 *  its onChange — unless the flag is the walk's own bookkeeping, not a change.
 *  @param {any} p - a tracked node, or null past the root  @param {boolean} [notify] */
function flagUp(p, notify = true) {
    for (; p !== null && !p[SUB]; p = p.parent) {
        p[SUB] = true;
        if (notify && p.parent === null) p[ON_CHANGE]?.();
    }
}

/** A node's position or scale: a Vector3 whose component writes mark the node (its OWNER,
 *  set once it's swapped in). */
export class TrackedVector3 extends THREE.Vector3 {
    /** Vector3's own signature (three makes vectors as `new v.constructor(x, y, z)`). */
    constructor(x = 0, y = 0, z = 0) {
        super(x, y, z);              // through the setters, before there's an owner to mark
        // (declared again for the type checker; the setters already stored them)
        /** @type {number} */ this[X] = x;
        /** @type {number} */ this[Y] = y;
        /** @type {number} */ this[Z] = z;
        /** @type {THREE.Object3D|undefined} */
        this[OWNER] = undefined;
    }

    /**
     * A copy is a plain vector: it belongs to no node.
     * @returns {any} a THREE.Vector3 (three types clone() as returning `this`)
     */
    clone() { return new THREE.Vector3(this[X], this[Y], this[Z]); }

    // three declares x / y / z as fields; here they are accessors
    // @ts-expect-error
    get x() { return this[X]; }
    /** @param {number} v */
    set x(v) { if (!Object.is(this[X], v)) { this[X] = v; if (this[OWNER] !== undefined) mark(this[OWNER]); } }
    // @ts-expect-error
    get y() { return this[Y]; }
    /** @param {number} v */
    set y(v) { if (!Object.is(this[Y], v)) { this[Y] = v; if (this[OWNER] !== undefined) mark(this[OWNER]); } }
    // @ts-expect-error
    get z() { return this[Z]; }
    /** @param {number} v */
    set z(v) { if (!Object.is(this[Z], v)) { this[Z] = v; if (this[OWNER] !== undefined) mark(this[OWNER]); } }

    /** The components live under symbols; serialize as a plain vector does. */
    toJSON() { return { x: this[X], y: this[Y], z: this[Z] }; }
}
// a tracked vector passes for a Vector3 wherever constructors are compared (r3f's applyProps)
TrackedVector3.prototype.constructor = THREE.Vector3;

// three calls a quaternion's / euler's change hook as a method, on every write. Its own sync
// runs first, so either way the quaternion — what the matrix composes — holds the result.
/** @this {any} a tracked quaternion or euler */
function onRotate() {
    this[PREV]();
    const o = this[OWNER], q = o.quaternion;
    if (q._x !== o[QX] || q._y !== o[QY] || q._z !== o[QZ] || q._w !== o[QW]) {
        o[QX] = q._x; o[QY] = q._y; o[QZ] = q._z; o[QW] = q._w;
        mark(o);
    }
}

/** @param {any} r - a node's quaternion or rotation  @param {any} o - the node */
function trackRotation(r, o) {
    r[OWNER] = o;
    r[PREV] = r._onChangeCallback;
    r._onChange(onRotate);
}

/** @param {any} o  @param {'position'|'scale'} key */
function swapVector(o, key) {
    const old = o[key], v = new TrackedVector3(old.x, old.y, old.z);
    v[OWNER] = o;
    Object.defineProperty(o, key, { value: v, enumerable: true, configurable: true });
    Object.freeze(old);
}

/** @param {any} e - three's childadded event */
function onChildAdded(e) {
    const child = e.child;
    track(child);
    child[DIRTY] = true;             // a new parent: its world, and its subtree's, are new
    flagUp(child.parent);
    bumpShow();
}

function onChildRemoved() { bumpShow(); }

/** Instrument a node and its subtree (once per node).  @param {any} o */
function track(o) {
    if (!o[TRACKED]) {
        o[TRACKED] = true;
        o[DIRTY] = true;
        o[SUB] = true;
        o[ALWAYS] = !o.matrixAutoUpdate || o.pivot !== null || o.updateMatrixWorld !== BASE_UPDATE_MATRIX_WORLD;
        const q = o.quaternion;
        o[QX] = q._x; o[QY] = q._y; o[QZ] = q._z; o[QW] = q._w;
        swapVector(o, 'position');
        swapVector(o, 'scale');
        trackRotation(q, o);
        trackRotation(o.rotation, o);
        if (Object.prototype.hasOwnProperty.call(o, 'visible')) {
            // made before this module loaded: its own `visible` would hide flips from the accessor
            const v = o.visible;
            delete o.visible;
            o.visible = v;
        }
        o.addEventListener('childadded', onChildAdded);
        o.addEventListener('childremoved', onChildRemoved);
    }
    const ch = o.children;
    for (let i = 0; i < ch.length; i++) track(ch[i]);
}

export default class SceneTransforms {
    /**
     * @param {THREE.Scene} scene - the scene whose world matrices this keeps; it takes over the
     *   scene's `updateMatrixWorld`
     * @param {() => void} [onChange] - hears that the scene changed since its last walk: a node
     *   moved or joined (once per walk), or any object's shown state moved (a render-on-demand app's
     *   frame request)
     */
    constructor(scene, onChange = null) {
        if (!scene?.isScene) throw new Error('SceneTransforms: needs a THREE.Scene (it takes over scene.updateMatrixWorld)');
        if (Object.prototype.hasOwnProperty.call(scene, 'updateMatrixWorld')) {
            throw new Error('SceneTransforms: this scene\'s updateMatrixWorld is already taken over — dispose the other one first');
        }
        this.scene = scene;
        /** Last walk: nodes visited, nodes whose world matrix it recomputed, nodes handed to three. */
        this.stats = { visited: 0, recomputed: 0, three: 0 };
        track(scene);
        /** @type {any} */ (scene)[ALWAYS] = false;   // the root is the walk's own
        scene.updateMatrixWorld = (force) => this.update(force);
        this._onChange = onChange;
        if (onChange) {
            /** @type {any} */ (scene)[ON_CHANGE] = onChange;
            _showListeners.add(onChange);
        }
    }

    /**
     * Recompute the world matrices that changed since the last walk.
     * @param {boolean} [force] - recompute every node, as three's walk does
     */
    update(force = false) {
        const s = { visited: 0, recomputed: 0, three: 0 };
        if (this._tally) s.origins = this._tally;   // every walk while a tally is open adds to it
        walk(this.scene, force, s, null);
        this.stats = s;
        return s;
    }

    /** Tally every walk's recomputes over the next `ms` by the moving node that started each subtree
     *  — the "who keeps moving" probe (scene.transforms who). @param {number} [ms]
     *  @returns {Promise<Array<{origin:string, nodes:number}>>} */
    async tallyFor(ms = 500) {
        this._tally = new Map();
        await new Promise((r) => setTimeout(r, ms));
        const o = this._tally;
        this._tally = null;
        return [...o].map(([origin, nodes]) => ({ origin, nodes })).sort((a, b) => b.nodes - a.nodes);
    }

    /** Hand the scene's matrix update back to three. Tracked nodes stay tracked (a mark is harmless). */
    dispose() {
        delete /** @type {any} */ (this.scene).updateMatrixWorld;
        if (this._onChange) {
            delete /** @type {any} */ (this.scene)[ON_CHANGE];
            _showListeners.delete(this._onChange);
        }
    }
}

/**
 * three's updateMatrixWorld, entering only flagged subtrees.
 * @param {any} o  @param {boolean} force  @param {{ visited: number, recomputed: number, three: number }} s
 */
function walk(o, force, s, origin) {
    s.visited++;
    if (o[ALWAYS]) {
        s.three++;
        o.updateMatrixWorld(true);   // as three's walk always reached it: forced from above
        o[DIRTY] = false;
        o[SUB] = false;
        flagUp(o.parent, false);     // and again next walk (bookkeeping: nothing changed)
        return;
    }
    if (force || o[DIRTY]) {
        if (s.origins) {
            if (!force) origin = nameOf(o);
            s.origins.set(origin, (s.origins.get(origin) || 0) + 1);
        }
        if (o.matrixAutoUpdate) o.updateMatrix();
        if (o.matrixWorldAutoUpdate === true) {
            if (o.parent === null) o.matrixWorld.copy(o.matrix);
            else o.matrixWorld.multiplyMatrices(o.parent.matrixWorld, o.matrix);
        }
        o.matrixWorldNeedsUpdate = false;
        o[DIRTY] = false;
        force = true;
        s.recomputed++;
    }
    if (force || o[SUB]) {
        o[SUB] = false;
        const ch = o.children;
        for (let i = 0; i < ch.length; i++) walk(ch[i], force, s, origin);
    }
}

/** A readable origin: the node's name, else its nearest named ancestor's, with its type. */
function nameOf(o) {
    let n = o, hops = 0;
    while (n && !n.name && hops < 6) { n = n.parent; hops++; }
    return `${n?.name || '(unnamed)'}${hops ? ` ›${hops}` : ''} [${o.type}]`;
}

const _local = new THREE.Matrix4();

/**
 * Recompute every world matrix under `root` from its local pose, without writing any, and name
 * the nodes whose matrixWorld disagrees. Run it after a walk: a mismatch is a write the walk
 * never saw. Nodes that keep their own world matrix (`matrixWorldAutoUpdate = false`) are taken
 * as they are.
 * @param {THREE.Object3D} root
 * @returns {{ checked: number, stale: { name: string, type: string, path: string, maxErr: number }[] }}
 */
export function verifyTransforms(root) {
    /** @type {{ name: string, type: string, path: string, maxErr: number }[]} */
    const stale = [];
    let checked = 0;
    /** @param {THREE.Object3D} o  @param {THREE.Matrix4|null} parentWorld */
    const visit = (o, parentWorld) => {
        let world;
        if (o.matrixWorldAutoUpdate !== true) {
            world = o.matrixWorld;
        } else {
            if (o.matrixAutoUpdate) {
                _local.compose(o.position, o.quaternion, o.scale);
                const pivot = o.pivot, te = _local.elements;
                if (pivot) {
                    const px = pivot.x, py = pivot.y, pz = pivot.z;
                    te[12] += px - te[0] * px - te[4] * py - te[8] * pz;
                    te[13] += py - te[1] * px - te[5] * py - te[9] * pz;
                    te[14] += pz - te[2] * px - te[6] * py - te[10] * pz;
                }
            } else {
                _local.copy(o.matrix);
            }
            world = parentWorld ? new THREE.Matrix4().multiplyMatrices(parentWorld, _local) : _local.clone();
            checked++;
            let maxErr = 0;
            const a = world.elements, b = o.matrixWorld.elements;
            for (let i = 0; i < 16; i++) maxErr = Math.max(maxErr, Math.abs(a[i] - b[i]));
            if (maxErr > 0) {
                const path = [];
                for (let p = /** @type {THREE.Object3D|null} */ (o); p; p = p.parent) path.push(p.name || p.type);
                stale.push({ name: o.name, type: o.type, path: path.reverse().join(' > '), maxErr });
            }
        }
        for (const c of o.children) visit(c, world);
    };
    visit(root, root.parent ? root.parent.matrixWorld : null);
    return { checked, stale };
}
