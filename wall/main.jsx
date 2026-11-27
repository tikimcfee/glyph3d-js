import { useEffect, useRef, useState, useSyncExternalStore } from 'react';
import { createRoot } from 'react-dom/client';
import { useFrame, useThree } from '@react-three/fiber';
import { useGlyphEngine, GlyphCanvas, useGridRegistry } from '@glyph3d/r3f';
import { fontChain } from '@glyph3d/core/fonts/families.js';
import { consumeRelayTokenFromLocation } from '@glyph3d/core/services/orchestration/WebSocketBridge.js';
import TerminalWall from './TerminalWall.js';
import Palette from './Palette.jsx';
import Sidebar from './Sidebar.jsx';
import StatusWindow, { TermdChip, TermdNotice } from './StatusWindow.jsx';
import SettingsPanel from './SettingsPanel.jsx';
import HelpPanel from './HelpPanel.jsx';
import ContextMenu from './ContextMenu.jsx';
import AgentViewOverlay from './AgentViewOverlay.jsx';
import { dockLayout } from './dockLayout.js';
import { isChord, chordLabel } from './chord.js';

// The font chain (fonts/families.js): the families a terminal can draw in (the `fontFamily` knob),
// each with its four faces, then the fallbacks.
const FONT_CHAIN = fontChain();

// ?relay=PORT — where the Go relay is (it forks the terminals). Defaults to the dev relay's 8080,
// which the IDE dials too — and a relay takes ONE display, so the second to connect is refused
// (the chip says so). Run the wall beside the IDE on its own relay (serve --port N --termd-ns …).
// Scrub `#token=` from `location.hash` on tick 0 before async WASM/font boot runs.
const RELAY_PORT = Number(new URLSearchParams(location.search).get('relay')) || 8080;
consumeRelayTokenFromLocation(RELAY_PORT, location.hostname);

/** The longest step (s) a frame advances the wall's animations by. */
const MAX_FRAME_DT = 1 / 30;

/** In-canvas bridge: builds the TerminalWall once and hands it up to the DOM chrome. */
function Wall({ atlas, onReady }) {
  const { scene, camera, gl, invalidate, setFrameloop } = useThree();
  const { registry } = useGridRegistry();
  const ref = useRef(null);
  if (!ref.current) ref.current = new TerminalWall({ scene, camera, gl, atlas, registry, relayPort: RELAY_PORT, requestFrame: () => invalidate() });
  useEffect(() => {
    const wall = ref.current;
    wall.start();
    window.__wall = wall;   // devtools / test handle
    // The repo's harness handle (tools/itest/driver.mjs, tools/frame-profile.mjs read
    // __glyphClient.{ctx.renderer, ctx.camera, ctx.scene, router}) — same shape as the IDE's.
    const client = { ctx: wall.ctx, router: wall.router };
    window.__glyphClient = client;
    onReady(wall);
    // The `renderLoop` knob: draw on demand (the canvas's default) or every display frame.
    // (setFrameloop restarts r3f's clock: only when the knob actually moved.)
    let loop = 'demand';
    const applyLoop = () => {
      const want = wall.config.renderLoop === 'always' ? 'always' : 'demand';
      if (want !== loop) setFrameloop((loop = want));
    };
    applyLoop();
    const offLoop = wall.onChange(applyLoop);
    return () => {
      offLoop();
      wall.stop();
      if (window.__wall === wall) delete window.__wall;
      if (window.__glyphClient === client) delete window.__glyphClient;
    };
  }, []);
  // On demand, the frame after an idle spell carries the whole idle time as its dt: cap it, so an ease
  // that starts then moves one frame's worth instead of landing at once.
  useFrame((state, dt) => ref.current.tick(Math.min(dt, MAX_FRAME_DT), state.size));
  return null;
}

/** Re-render on any wall change; returns the wall's current snapshot. */
function useWallState(wall) {
  const cache = useRef(null);
  return useSyncExternalStore(
    (cb) => (wall ? wall.onChange(() => { cache.current = null; cb(); }) : () => {}),
    () => {
      if (!wall) return null;
      if (!cache.current) cache.current = wall.snapshot();
      return cache.current;
    },
  );
}

function Chrome({ wall }) {
  const state = useWallState(wall);
  const [paletteMode, setPaletteMode] = useState(null);

  // The chord + K opens the palette (the wall's other chords live in WallKeys; chord.js decides the
  // modifier: ⌘ on macOS, Ctrl+Alt elsewhere).
  useEffect(() => {
    const onKey = (e) => {
      if (isChord(e) && e.code === 'KeyK') { e.preventDefault(); e.stopPropagation(); setPaletteMode((m) => (m ? null : 'find')); }
    };
    window.addEventListener('keydown', onKey, true);
    return () => window.removeEventListener('keydown', onKey, true);
  }, []);

  if (!wall || !state) return null;
  const relay = state.relay;
  const relayClickable = !relay.hasToken || relay.state !== 'up';
  const inset = dockLayout(state).inset;
  return (
    <>
      {!state.fullscreen && <div style={{ ...styles.topbar, right: inset.right }}>
        <button style={styles.button} onClick={() => wall.spawn()} title={`New terminal (${chordLabel(['\\'])})`}>+ terminal</button>
        <button style={styles.button} onClick={() => wall.fitAll()} title={`Fit all (${chordLabel(['0'])})`}>fit all</button>
        <button style={styles.button} onClick={() => setPaletteMode('find')} title={`Find by name (${chordLabel(['K'])})`}>find {chordLabel(['K'])}</button>
        <button style={styles.button} data-action="sidebar" onClick={() => wall.run(['wall.sidebar', 'toggle'])} title={`Every terminal and group (${chordLabel(['B'])})`}>list {chordLabel(['B'])}</button>
        <button style={styles.button} data-action="settings" onClick={() => wall.run(['wall.settings', 'toggle'])} title={`Every knob, searchable (${chordLabel([','])})`}>settings</button>
        <button style={styles.button} data-action="help" onClick={() => wall.run(['wall.help', 'toggle'])} title={`Keys, gestures and verbs (${chordLabel(['/'])})`}>?</button>
        <span
          data-relay={relay.state}
          onClick={relayClickable ? () => setPaletteMode('token') : undefined}
          title={relay.state === 'refused'
            ? `the relay on :${RELAY_PORT} takes one display; it reconnects when the other one leaves (click to set token)`
            : !relay.hasToken
              ? `click to paste relay token, or open the URL from 'glyph3d-cli --port ${RELAY_PORT} url'`
              : relay.state !== 'up'
                ? `relay :${RELAY_PORT} offline — click to paste relay token`
                : ''}
          style={{ ...styles.chip, color: relay.state === 'up' ? '#6ee7a0' : '#e5534b', ...(relayClickable ? { cursor: 'pointer' } : null) }}
        >
          {relay.state === 'up' ? '● relay' : relay.state === 'refused' ? `○ relay :${RELAY_PORT} — ${relay.reason}` : !relay.hasToken ? `○ relay :${RELAY_PORT} — token needed` : '○ relay offline'}
        </span>
        <TermdChip wall={wall} />
      </div>}
      <AgentViewOverlay wall={wall} state={state} />
      <TermdNotice wall={wall} />
      {state.notice && <div data-wall-notice style={{ ...styles.notice, left: inset.left, right: inset.right }}>{state.notice}</div>}
      <Sidebar wall={wall} state={state} />
      <StatusWindow wall={wall} state={state} />
      <SettingsPanel wall={wall} state={state} />
      <HelpPanel wall={wall} state={state} />
      {paletteMode && <Palette wall={wall} state={state} initialMode={paletteMode} onClose={() => setPaletteMode(null)} />}
      <ContextMenu wall={wall} state={state} />
    </>
  );
}

function App() {
  const { atlas, stage, error } = useGlyphEngine({ fonts: FONT_CHAIN });
  const [wall, setWall] = useState(null);
  return (
    <div style={{ position: 'absolute', inset: 0 }}>
      {error && <div style={styles.boot}>boot failed: {error.message}</div>}
      {!atlas && !error && <div style={styles.boot}>engine: {stage}</div>}
      {atlas && !error && (
        <GlyphCanvas
          atlas={atlas}
          orthographic
          frameloop="demand"
          camera={{ position: [0, 0, 500], zoom: 4, near: 0.1, far: 2000 }}
          style={{ position: 'absolute', inset: 0 }}
        >
          <Wall atlas={atlas} onReady={setWall} />
        </GlyphCanvas>
      )}
      <Chrome wall={wall} />
    </div>
  );
}

const styles = {
  boot: { position: 'absolute', top: 12, left: 12, color: '#7c8596' },
  topbar: { position: 'absolute', top: 10, right: 12, display: 'flex', gap: 6, alignItems: 'center', zIndex: 5 },
  button: {
    background: '#141821', color: '#c8ced8', border: '1px solid #2a303c', borderRadius: 5,
    padding: '4px 9px', font: 'inherit', cursor: 'pointer',
  },
  chip: { padding: '4px 6px' },
  notice: {
    position: 'absolute', top: 44, left: 12, right: 12, margin: '0 auto', width: 'fit-content', maxWidth: '80%',
    background: '#2a1a12', color: '#f0b089', border: '1px solid #5a3422', borderRadius: 5, padding: '5px 10px',
    zIndex: 6, pointerEvents: 'none',
  },
};

const container = document.getElementById('root');
const root = (container.__wallRoot ??= createRoot(container));
root.render(<App />);
