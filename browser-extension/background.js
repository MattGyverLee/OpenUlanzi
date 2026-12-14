// Connects to OpenUlanzi on this computer. When a deck key opens a website, OpenUlanzi asks
// whether a tab already shows it; if one does, this brings that tab and its window to the front.
const ADDRESS = 'ws://127.0.0.1:47823'; // src/browser.rs has the same port
// Messages keep the service worker awake; it stops after 30 seconds without any.
const KEEPALIVE_MS = 20000;

let socket = null;

function connect() {
  if (socket && socket.readyState <= WebSocket.OPEN) return;
  const link = new WebSocket(ADDRESS);
  socket = link;
  link.onmessage = async (event) => {
    const ask = JSON.parse(event.data);
    if (!ask.focus) return;
    const tab = await find(ask.focus).catch(() => null);
    if (tab) await chrome.tabs.update(tab.id, { active: true });
    // Windows rarely lets a browser in the background take the foreground, so OpenUlanzi raises
    // the window itself, finding it by the title the tab gives it. Answering before the window
    // comes back also keeps a slow restore from a minimized state within OpenUlanzi's wait.
    if (link.readyState === WebSocket.OPEN) link.send(JSON.stringify({ id: ask.id, found: !!tab, title: tab?.title ?? '' }));
    if (tab) await chrome.windows.update(tab.windowId, { focused: true });
  };
  link.onclose = () => { if (socket === link) socket = null; };
}

/** The same page whatever the scheme, `www.`, trailing slash or `#part`. The host is already lower case. */
function normalize(address) {
  try {
    const url = new URL(address);
    const host = url.host.replace(/^www\./, '');
    return { host, rest: `${url.pathname.replace(/\/+$/, '')}${url.search}`, written: `${url.pathname}${url.search}` };
  } catch {
    return null;
  }
}

/**
 * Whether an address ending in `*` covers this page: the same site, with anything after what comes
 * before the star. Without the star, only the same page does.
 */
function matcher(address) {
  const wildcard = address.endsWith('*');
  const want = normalize(wildcard ? address.slice(0, -1) : address);
  if (!want) return null;
  return (page) => {
    const got = normalize(page);
    // The star goes where it was written, so `repo/*` takes `repo` and `repo/issues` but not `repo2`.
    return !!got && got.host === want.host && (wildcard ? `${got.rest}/`.startsWith(want.written) : got.rest === want.rest);
  };
}

/** The tab showing this address, or the one used last of several, or null. */
async function find(address) {
  const matches = matcher(address.trim());
  if (!matches) return null;
  // Private windows stay private: never looked at, even if the browser lets the extension in.
  const tabs = (await chrome.tabs.query({})).filter((tab) => !tab.incognito && matches(tab.url || tab.pendingUrl || ''));
  return tabs.reduce((a, b) => (!a || (b.lastAccessed ?? 0) > (a.lastAccessed ?? 0) ? b : a), null);
}

setInterval(() => {
  if (socket?.readyState === WebSocket.OPEN) socket.send('{"keepalive":true}');
}, KEEPALIVE_MS);

// OpenUlanzi may start after the browser, or restart; the alarm wakes the worker to try again.
chrome.alarms.create('reconnect', { periodInMinutes: 0.5 });
chrome.alarms.onAlarm.addListener(connect);
chrome.runtime.onStartup.addListener(connect);
chrome.runtime.onInstalled.addListener(connect);
connect();
