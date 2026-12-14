// Runs an Ulanzi Studio plugin inside OpenUlanzi. It stands in for Ulanzi Studio: the plugin's
// main service and its settings page connect to it over WebSocket, as they would to Studio, and
// it translates between Studio's messages and OpenUlanzi's plugin protocol on stdin and stdout.
// See docs/plugins.md.
//
//   node bridge.mjs                    run the Studio plugin in ./studio (OpenUlanzi starts this)
//   node bridge.mjs adapt <dir> [id]   write <dir>/plugin.toml and studio.json for <dir>/studio
//
// No dependencies, so it runs with any recent Node.
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { EventEmitter } from 'node:events';
import { existsSync, readFileSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { dirname, extname, join, relative, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';

const RESTART_MS = 3000;
const SIZE = 196;
const EDGE = 'C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe';

const readJson = (path) => JSON.parse(readFileSync(path, 'utf8').replace(/^\uFEFF/, ''));
const log = (...parts) => process.stderr.write(`${parts.join(' ')}\n`);

/** The Studio plugin's English names, if it ships them. */
function english(studio) {
  for (const name of ['en.json', 'en_US.json']) {
    try { return readJson(join(studio, name)); } catch { /* try the next, then the manifest */ }
  }
  return {};
}

// ---------------------------------------------------------------- adapt

const toml = (value) => JSON.stringify(value); // a JSON string is a valid TOML basic string

/** Reads the Studio plugin in <dir>/studio and writes what OpenUlanzi needs next to it. */
export function adapt(dir, id) {
  const studio = join(dir, 'studio');
  const manifest = readJson(join(studio, 'manifest.json'));
  const en = english(studio);
  if (extname(manifest.CodePath ?? '') !== '.js') {
    throw new Error(`${manifest.Name} runs in a web page (${manifest.CodePath}), which OpenUlanzi can't host yet`);
  }
  const taken = new Set();
  const buttons = [];
  manifest.Actions.forEach((action, i) => {
    if (!(action.Controllers ?? ['Keypad']).includes('Keypad')) return log(`skipped ${action.Name}: it only works on knobs`);
    const base = String(action.UUID).split('.').pop().replace(/[^A-Za-z0-9_-]/g, '_') || 'action';
    let buttonId = base;
    for (let n = 2; taken.has(buttonId); n++) buttonId = `${base}_${n}`;
    taken.add(buttonId);
    const settings = action.PropertyInspectorPath ?? manifest.PropertyInspectorPath ?? '';
    buttons.push({ id: buttonId, uuid: action.UUID, name: en.Actions?.[i]?.Name ?? action.Name, settings });
  });
  if (!buttons.length) throw new Error(`${manifest.Name} only has knob actions, which OpenUlanzi can't host yet`);

  const name = en.Name ?? manifest.Name;
  const lines = [
    `# ${name} by ${manifest.Author ?? 'unknown'}, an Ulanzi Studio plugin, run by OpenUlanzi's Studio bridge.`,
    '# Made by `node bridge.mjs adapt`; the original plugin is in studio/.',
    'protocol = 1',
    `id = ${toml(id ?? `studio.${manifest.UUID}`)}`,
    `name = ${toml(name)}`,
    `command = ${toml([process.execPath, 'bridge.mjs'])}`,
  ];
  for (const b of buttons) {
    lines.push('', '[[button]]', `id = ${toml(b.id)}`, `name = ${toml(b.name)}`, 'icon = "ph:puzzle-piece-bold"');
    if (b.settings) lines.push('settings = true');
    // Placements with the same fields are one instance, so this is what keeps two apart.
    lines.push('fields = [{ key = "name", label = "Name", hint = "Buttons with different names keep separate settings." }]');
  }
  writeFileSync(join(dir, 'plugin.toml'), `${lines.join('\n')}\n`);
  const map = Object.fromEntries(buttons.map((b) => [b.id, { uuid: b.uuid, settings: b.settings }]));
  writeFileSync(join(dir, 'studio.json'), `${JSON.stringify({ buttons: map }, null, 2)}\n`);
  return buttons;
}

// ---------------------------------------------------------------- WebSocket server

function frame(opcode, payload) {
  const len = payload.length;
  let head;
  if (len < 126) {
    head = Buffer.alloc(2);
    head[1] = len;
  } else if (len < 65536) {
    head = Buffer.alloc(4);
    head[1] = 126;
    head.writeUInt16BE(len, 2);
  } else {
    head = Buffer.alloc(10);
    head[1] = 127;
    head.writeBigUInt64BE(BigInt(len), 2);
  }
  head[0] = 0x80 | opcode;
  return Buffer.concat([head, payload]);
}

/** Just enough of RFC 6455 for Studio's clients: text messages, ping and close, no extensions. */
function accept(req, socket) {
  const key = req.headers['sec-websocket-key'];
  if (!key) return socket.destroy();
  const answer = createHash('sha1').update(`${key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`).digest('base64');
  socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${answer}\r\n\r\n`);
  const peer = new EventEmitter();
  peer.send = (text) => socket.writable && socket.write(frame(0x1, Buffer.from(text)));
  let buffer = Buffer.alloc(0);
  let parts = [];
  socket.on('data', (chunk) => {
    buffer = Buffer.concat([buffer, chunk]);
    while (buffer.length >= 2) {
      const fin = buffer[0] & 0x80;
      const opcode = buffer[0] & 0x0f;
      const masked = buffer[1] & 0x80;
      let len = buffer[1] & 0x7f;
      let at = 2;
      if (len === 126) {
        if (buffer.length < 4) return;
        len = buffer.readUInt16BE(2);
        at = 4;
      } else if (len === 127) {
        if (buffer.length < 10) return;
        len = Number(buffer.readBigUInt64BE(2));
        at = 10;
      }
      const mask = masked ? buffer.subarray(at, at + 4) : null;
      if (masked) at += 4;
      if (buffer.length < at + len) return;
      const payload = Buffer.from(buffer.subarray(at, at + len));
      if (mask) for (let i = 0; i < payload.length; i++) payload[i] ^= mask[i & 3];
      buffer = buffer.subarray(at + len);
      if (opcode === 0x8) return socket.end(frame(0x8, Buffer.alloc(0)));
      if (opcode === 0x9) socket.write(frame(0xa, payload));
      if (opcode <= 0x2) {
        parts.push(payload);
        if (fin) {
          peer.emit('message', Buffer.concat(parts).toString('utf8'));
          parts = [];
        }
      }
    }
  });
  socket.on('error', () => {});
  socket.on('close', () => peer.emit('close'));
  return peer;
}

const TYPES = {
  '.html': 'text/html', '.js': 'text/javascript', '.mjs': 'text/javascript', '.css': 'text/css', '.json': 'application/json',
  '.png': 'image/png', '.jpg': 'image/jpeg', '.gif': 'image/gif', '.svg': 'image/svg+xml', '.woff2': 'font/woff2', '.ttf': 'font/ttf',
};

/** Serves the plugin's files to its settings page, and nothing outside them. */
function serveFiles(root) {
  return (req, res) => {
    const path = resolve(root, `.${decodeURIComponent(new URL(req.url, 'http://x').pathname)}`);
    const inside = !relative(root, path).startsWith('..');
    if (!inside || !existsSync(path)) return res.writeHead(404).end();
    try {
      res.writeHead(200, { 'Content-Type': TYPES[extname(path).toLowerCase()] ?? 'application/octet-stream' }).end(readFileSync(path));
    } catch {
      res.writeHead(404).end();
    }
  };
}

// ---------------------------------------------------------------- bridge

const encode = (c) => `${c.uuid}___${c.key}___${c.actionid}`;

function imageFile(studio, path) {
  const full = resolve(studio, String(path).replace(/^[/\\]+/, ''));
  if (extname(full)) return full;
  return ['.png', '@2x.png', '.jpg', '.svg', '.gif'].map((e) => full + e).find(existsSync) ?? `${full}.png`;
}

/** A data URL or bare base64 as a look: SVG as it is, anything else inside one. */
function dataLook(data, fallback = 'image/png') {
  const m = /^data:([^;,]+)(;base64)?,([\s\S]*)$/.exec(data);
  if (m && m[1] === 'image/svg+xml') {
    return { svg: m[2] ? Buffer.from(m[3], 'base64').toString('utf8') : decodeURIComponent(m[3]) };
  }
  const url = m ? data : `data:${fallback};base64,${data}`;
  return { svg: `<svg xmlns="http://www.w3.org/2000/svg" width="${SIZE}" height="${SIZE}"><image href="${url.replace(/"/g, '%22')}" width="${SIZE}" height="${SIZE}"/></svg>` };
}

/** An app-style window for a settings page, or the default browser without Edge. */
function openWindow(url) {
  log(`settings page: ${url}`);
  if (process.env.STUDIO_BRIDGE_NO_WINDOW) return; // for tests
  if (!existsSync(EDGE)) return openBrowser(url);
  spawn(EDGE, [`--app=${url}`, '--window-size=460,640'], { detached: true, stdio: 'ignore' }).unref();
}

/** The default browser. Not explorer.exe: given some addresses, like Spotify's sign-in, it opens Documents instead. */
function openBrowser(url) {
  spawn('rundll32.exe', ['url.dll,FileProtocolHandler', url], { detached: true, stdio: 'ignore' }).unref();
}

function run(dir) {
  const studio = join(dir, 'studio');
  const manifest = readJson(join(studio, 'manifest.json'));
  const { buttons } = readJson(join(dir, 'studio.json'));
  const pluginId = /^id\s*=\s*"([^"]+)"/m.exec(readFileSync(join(dir, 'plugin.toml'), 'utf8'))[1];
  const settingsFile = join(dir, 'settings.json');
  let saved = {};
  try { saved = readJson(settingsFile); } catch { /* first run */ }
  const save = () => writeFileSync(settingsFile, JSON.stringify(saved, null, 2));

  const views = new Map(); // by OpenUlanzi instance
  const byContext = new Map();
  const pages = new Map(); // open settings pages, by context
  let main = null; // the main service's socket once it says hello
  let port = 0;
  let slots = 0;

  const out = (message) => process.stdout.write(`${JSON.stringify(message)}\n`);
  const tell = (cmd, data) => main?.send(JSON.stringify({ cmd, ...data }));
  const ids = (v) => ({ uuid: v.context.uuid, key: v.context.key, actionid: v.context.actionid });
  // Saved under the placement's name, which outlives OpenUlanzi's instance names.
  const settingsOf = (v) => saved[v.store] ?? {};

  /** Studio's view of a placement: an action on a key, known by uuid, key and actionid. */
  function viewFor(instance, view, params) {
    let v = views.get(instance);
    if (!v) {
      const button = buttons[view];
      if (!button) return null;
      const n = slots++;
      const actionid = createHash('sha1').update(instance).digest('hex').replace(/^(.{8})(.{4})(.{4})(.{4})(.{12}).*/, '$1-$2-$3-$4-$5');
      v = { instance, view, context: { uuid: button.uuid, key: `${n % 5}_${Math.floor(n / 5)}`, actionid }, added: false, shown: false };
      v.store = `${view}|${params?.name ?? ''}`;
      views.set(instance, v);
      byContext.set(encode(v.context), v);
    }
    return v;
  }

  function introduce(v) {
    const param = settingsOf(v);
    tell('add', { ...ids(v), param });
    tell('paramfromapp', { ...ids(v), param });
    v.added = true;
  }

  function draw(v, look, label) {
    const button = { ...look, action: { plugin: { id: pluginId, action: 'press', params: { instance: v.instance } } } };
    if (label) button.label = label;
    out({ type: 'draw', instance: v.instance, button });
  }

  function drawDefault(v) {
    const action = manifest.Actions.find((a) => a.UUID === v.context.uuid);
    const image = action?.States?.[0]?.Image ?? action?.Icon ?? manifest.Icon;
    draw(v, image ? { image: imageFile(studio, image) } : {}, image ? '' : action?.Name);
  }

  function drawState(item) {
    const v = byContext.get(encode(item));
    if (!v) return;
    let look = {};
    if (item.type === 0) {
      const action = manifest.Actions.find((a) => a.UUID === item.uuid);
      const image = action?.States?.[item.state ?? 0]?.Image;
      if (image) look = { image: imageFile(studio, image) };
    } else if (item.type === 1) {
      look = dataLook(item.data ?? '');
    } else if (item.type === 2) {
      look = { image: imageFile(studio, item.path ?? '') };
    } else if (item.type === 3) {
      look = dataLook(item.gifdata ?? '', 'image/gif');
    } else if (item.type === 4) {
      look = { image: imageFile(studio, item.gifpath ?? '') };
    }
    draw(v, look, item.showtext ? item.textData : '');
  }

  /** Settings changed, by the page or the main service. Studio passes them on to the other. */
  function settingsChanged(v, settings, from, cmd) {
    saved[v.store] = settings ?? {};
    save();
    const message = JSON.stringify({ cmd, ...ids(v), param: saved[v.store], settings: saved[v.store] });
    if (from === main) pages.get(encode(v.context))?.send(message);
    else main?.send(message);
  }

  function fromClient(text, socket) {
    let data;
    try { data = JSON.parse(text); } catch { return; }
    if (data?.cmd === 'connected') {
      if (String(data.uuid).split('.').length === 4) {
        main = socket;
        log(`main service connected: ${data.uuid}`);
        for (const view of views.values()) {
          if (!view.shown) continue;
          introduce(view);
          tell('setactive', { ...ids(view), active: true });
        }
      } else {
        // A settings page, which hears about its action as Studio's would.
        const v = byContext.get(encode(data));
        if (!v) return;
        socket.context = encode(v.context);
        pages.set(socket.context, socket);
        const param = settingsOf(v);
        for (const cmd of ['add', 'paramfromapp']) socket.send(JSON.stringify({ cmd, ...ids(v), param }));
      }
      return;
    }
    // Checked after connected, which carries code 0 too. The rest with a code are replies.
    if (!data || typeof data.code !== 'undefined') return;
    const v = byContext.get(encode(data));
    switch (data.cmd) {
      case 'state':
        for (const item of data.param?.statelist ?? []) drawState(item);
        return;
      case 'setSettings':
        if (v) settingsChanged(v, data.settings, socket, 'didReceiveSettings');
        return;
      case 'paramfromplugin':
        if (v) settingsChanged(v, data.param, socket, 'paramfromplugin');
        return;
      case 'getSettings':
        if (v) socket.send(JSON.stringify({ cmd: 'didReceiveSettings', ...ids(v), settings: settingsOf(v) }));
        return;
      case 'setGlobalSettings':
        saved.__global = data.settings ?? {};
        save();
        for (const peer of [main, ...pages.values()]) {
          if (peer && peer !== socket) peer.send(JSON.stringify({ cmd: 'didReceiveGlobalSettings', uuid: data.uuid, settings: saved.__global }));
        }
        return;
      case 'getGlobalSettings':
        socket.send(JSON.stringify({ cmd: 'didReceiveGlobalSettings', uuid: data.uuid, key: data.key, actionid: data.actionid, settings: saved.__global ?? {} }));
        return;
      case 'sendToPlugin':
        if (socket !== main) main?.send(text);
        return;
      case 'sendToPropertyInspector':
        if (v) pages.get(encode(v.context))?.send(text);
        return;
      case 'openurl': {
        // `local` names a page in the plugin, which is served from here.
        const url = data.local && !/^[a-z]+:/i.test(data.url ?? '') ? `http://127.0.0.1:${port}/${String(data.url).replace(/^[/\\]+/, '')}` : data.url;
        if (/^https?:\/\//i.test(url ?? '')) openBrowser(url);
        return;
      }
      default:
        log(`not supported by OpenUlanzi: ${data.cmd} ${JSON.stringify(data).slice(0, 200)}`);
    }
  }

  function configure(v) {
    const page = buttons[v.view]?.settings;
    if (!page) return log(`${v.view} has no settings page`);
    // The main service hears about the action first, so it has settings to show.
    if (main && !v.added) introduce(v);
    const query = new URLSearchParams({ address: '127.0.0.1', port, language: 'en', uuid: v.context.uuid, key: v.context.key, actionid: v.context.actionid, mode: 'simulate' });
    openWindow(`http://127.0.0.1:${port}/${page.replace(/^[/\\]+/, '')}?${query}`);
  }

  const server = createServer(serveFiles(studio));
  server.on('upgrade', (req, socket) => {
    // The main service sends no Origin and the settings page is served from here. Anything else
    // is a web page the user happens to have open, which must not pose as the plugin.
    const origin = req.headers.origin;
    if (origin && origin !== `http://127.0.0.1:${port}`) return socket.destroy();
    const peer = accept(req, socket);
    if (!peer) return;
    peer.on('message', (text) => fromClient(text, peer));
    peer.on('close', () => {
      if (main === peer) main = null;
      if (peer.context && pages.get(peer.context) === peer) pages.delete(peer.context);
    });
  });

  let child = null;
  let stopping = false;
  function start() {
    // The preload ends the main if the bridge dies without closing it, as when it is killed.
    const preload = "data:text/javascript,process.on('disconnect',()=>process.exit())";
    child = spawn(process.execPath, ['--import', preload, manifest.CodePath, '127.0.0.1', String(port), 'en'], {
      cwd: studio,
      stdio: ['ignore', 'pipe', 'pipe', 'ipc'],
      windowsHide: true,
    });
    // stdout is OpenUlanzi's, so what the main prints goes to the log, shortened: the SDK logs
    // every icon it sends.
    for (const stream of [child.stdout, child.stderr]) {
      createInterface({ input: stream }).on('line', (line) => log(line.length > 300 ? `${line.slice(0, 300)}…` : line));
    }
    child.on('exit', (code) => {
      main = null;
      for (const v of views.values()) v.added = false;
      if (stopping) return;
      log(`main service exited (${code}), restarting`);
      setTimeout(start, RESTART_MS);
    });
  }

  server.listen(0, '127.0.0.1', () => {
    port = server.address().port;
    start();
  });

  createInterface({ input: process.stdin }).on('line', (line) => {
    let m;
    try { m = JSON.parse(line); } catch { return; }
    if (m.type === 'appear') {
      const fresh = !views.has(m.instance);
      const v = viewFor(m.instance, m.view, m.params);
      if (!v) return log(`unknown button ${m.view}`);
      // OpenUlanzi ignores presses on a button nobody has drawn, so draw before the main does.
      if (fresh) drawDefault(v);
      v.shown = true;
      if (main && !v.added) introduce(v);
      tell('setactive', { ...ids(v), active: true });
    } else if (m.type === 'disappear') {
      const v = views.get(m.instance);
      if (!v) return;
      v.shown = false;
      // Not clear: Studio sends that when a key is emptied, and plugins forget everything then.
      tell('setactive', { ...ids(v), active: false });
    } else if (m.type === 'configure') {
      const v = viewFor(m.instance, m.view, m.params);
      if (v) configure(v);
    } else if (m.type === 'run' && m.action === 'press') {
      const v = views.get(m.params?.instance);
      if (!v) return;
      const param = settingsOf(v);
      for (const cmd of ['keydown', 'run', 'keyup']) tell(cmd, { ...ids(v), param });
    }
  }).on('close', () => {
    stopping = true;
    child?.kill();
    process.exit(0);
  });
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const here = dirname(fileURLToPath(import.meta.url));
  if (process.argv[2] === 'adapt') {
    try {
      const buttons = adapt(resolve(process.argv[3] ?? here), process.argv[4]);
      log(`adapted ${buttons.length} button(s): ${buttons.map((b) => b.name).join(', ')}`);
    } catch (e) {
      log(e.message);
      process.exitCode = 1;
    }
  } else {
    run(here);
  }
}
