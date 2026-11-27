import SceneTransforms from './SceneTransforms.js';
import GlyphFarLod from './GlyphFarLod.js';
import PanelBatch from './PanelBatch.js';
import GlyphBatch from './GlyphBatch.js';
import FlatRenderRoot from './FlatRenderRoot.js';
import TerminalScreenQueue from './TerminalScreenQueue.js';

/**
 * SceneSystems — the renderer's per-scene systems, installed in the order they depend on and torn
 * down in reverse. Every application that renders glyph fields installs this one set (the IDE's
 * CommandProvider and the wall's TerminalWall each hold one), so the order lives in one place:
 *
 *   transforms   world matrices recomputed only where something moved; the batches and the flat
 *                root read its marks ("in this scene, and shown?"), so it goes first and leaves last
 *   flatRoot     the view renders a flat list of the drawables it sees, not the scene tree: three's
 *                walk visits what draws, not every container. The seam is the renderer — every
 *                render of this scene goes through it (the app's frame, a screenshot); a camera off
 *                layer 0 (a pick pass) gets the scene itself. `flatRoot.enabled` toggles it.
 *   farLod       a field too small to read draws one backdrop quad instead of its glyphs
 *   panelBatch   flat panels, box fills and outlines draw as instances (scene.onBeforeRender)
 *   glyphBatch   labels draw from one arena field; its onBeforeRender hook chains after the panel
 *                batch's, so it unhooks first
 *   uploads      the glyph atlas's texture bytes (TextureUploads): flushed at the same seam, before
 *                every top-level render — what landed since the last frame (as rectangles; a grown
 *                texture's old rows as a GPU copy) is on the GPU in the frame that draws it. A render
 *                nested inside another (an onAfterRender hook's) never flushes: mid-pass, a copy
 *                would unbind the pass's framebuffer and textures
 *   screens      terminals whose output was parsed since the last frame apply their screens (only
 *                what changed) — first in update(), so this frame's render draws them and far-LOD
 *                decides on what they now hold. update() runs once a frame and never for a pick
 *                pass or a screenshot, which render the scene outside it
 *
 * Run `update(camera, viewportHeightPx)` once a frame before the render (terminal screens, then
 * far-LOD's decision); the batches refresh themselves from the scene's onBeforeRender.
 *
 * Render on demand: `requestFrame` is called whenever these systems learn the scene changed — a
 * terminal screen queued, atlas texture work queued, a node moved or joined, anything's shown state
 * moved. An app that draws only when asked (the wall) passes its frame request here; what changes
 * outside them (the camera, uniforms, its own chrome) the app asks for itself.
 */
export default class SceneSystems {
    /**
     * @param {import('three').Scene} scene
     * @param {Object} atlas - the GlyphAtlas the label arena renders from (its `_textureUploads`
     *   is flushed at the renderer seam)
     * @param {import('three').WebGLRenderer} renderer - the renderer this scene draws through (the
     *   flat root's seam: its render() is wrapped until dispose)
     * @param {{ requestFrame?: () => void }} [opts] - requestFrame: asks the app for a frame (see above)
     */
    constructor(scene, atlas, renderer, { requestFrame = null } = {}) {
        if (!scene?.isScene) throw new Error(`[SceneSystems] needs a THREE.Scene, got ${scene?.type ?? scene}`);
        if (!atlas) throw new Error('[SceneSystems] needs the glyph atlas (the label batch renders from it)');
        if (typeof renderer?.render !== 'function') throw new Error('[SceneSystems] needs the renderer (the flat root wraps its render())');
        if (typeof atlas._textureUploads?.flush !== 'function') throw new Error('[SceneSystems] needs the atlas\'s TextureUploads (bootGlyphEngine makes it) — its glyph textures upload at this seam');
        this.transforms = new SceneTransforms(scene, requestFrame);
        this.flatRoot = new FlatRenderRoot(scene);
        const flatRoot = this.flatRoot;
        this._renderer = renderer;
        this._baseRender = renderer.render;
        const baseRender = this._baseRender;
        const uploads = atlas._textureUploads;
        let depth = 0;
        renderer.render = function (s, c) {
            if (depth === 0) uploads.flush(this);
            depth++;
            try { return baseRender.call(this, s === scene ? flatRoot.target(c) : s, c); } finally { depth--; }
        };
        this.farLod = new GlyphFarLod(scene);
        this.panelBatch = new PanelBatch(scene);
        this.glyphBatch = new GlyphBatch(scene, atlas);
        this.screens = new TerminalScreenQueue(scene, requestFrame ?? undefined);
        this._offUploads = requestFrame ? uploads.onQueued(requestFrame) : null;
    }

    /**
     * Per frame, before the render.
     * @param {import('three').Camera} camera - the view camera
     * @param {number} viewportHeightPx - the canvas's CSS height
     */
    update(camera, viewportHeightPx) {
        this.screens.flush();
        this.farLod.update(camera, viewportHeightPx);
    }

    /** Reverse order: hands the renderer's render(), scene.onBeforeRender and scene.updateMatrixWorld back to three. */
    dispose() {
        this._offUploads?.();
        this.screens.dispose();
        this.glyphBatch.dispose();
        this.panelBatch.dispose();
        this.farLod.dispose();
        this._renderer.render = this._baseRender;
        this.transforms.dispose();
    }
}
